//! Prompts for Claude Code between computers.
//!
//! Claude Code on one computer asks DeskMesh, through `deskmesh mcp`, to give
//! a prompt to Claude Code on another; the answer comes back the same way. So
//! Claude on each computer can hand work to the others and hear back, with
//! nobody copying prompts between them.
//!
//! The asking side: `deskmesh mcp` reaches the running app over a local
//! connection whose port and key are in `agent-bridge.json` in the settings
//! folder, readable only by this user. The app sends the prompt over the
//! paired, encrypted connection.
//!
//! The running side: only when its person turned it on in `agent.toml` in the
//! settings folder. It starts Claude Code with no window (`claude -p`), with
//! the folder's own permission settings: whatever nobody is there to allow is
//! refused, never waited for.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use deskmesh_net::{DeviceId, Node, NodeEvent};
use deskmesh_platform::note;
use deskmesh_proto::{AGENT_PROTOCOL, AgentOutcome, AgentSession, AgentTarget, Session};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::oneshot;

/// The longest one prompt may run before Claude is stopped.
const RUN_FOR_AT_MOST: Duration = Duration::from_secs(60 * 60);
/// How much of an answer travels; the rest is cut, saying so.
const LONGEST_ANSWER: usize = 512 * 1024;
/// How many conversations a list gives.
const SESSIONS_LISTED: usize = 30;
/// How long the asking side waits for a list of conversations.
const SESSIONS_WAIT: Duration = Duration::from_secs(15);
pub const BRIDGE_FILE: &str = "agent-bridge.json";
/// The longest prompt sent: a message bigger than the network takes would
/// drop the whole connection.
const LONGEST_PROMPT: usize = 900 * 1024;
/// How many prompts from other computers run here at once.
const RUNS_AT_ONCE: usize = 3;
/// How long an ask or a job nobody collects is kept.
const KEEP_FOR: Duration = Duration::from_secs(2 * 60 * 60);
/// How long a computer that dropped has to come back before what was asked
/// of it counts as lost. A Wi-Fi blip reconnects well within this.
const BACK_WITHIN: Duration = Duration::from_secs(90);
/// Set at quit: running prompts stop.
static QUITTING: AtomicBool = AtomicBool::new(false);
const SETTINGS_FILE: &str = "agent.toml";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `agent.toml`: whether other computers may send prompts here, and where.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AgentSettings {
    /// Let paired computers send prompts to Claude Code on this one.
    #[serde(default)]
    pub enabled: bool,
    /// Where a new conversation starts when the prompt names no folder.
    #[serde(default)]
    pub folder: Option<String>,
    /// The Claude Code program, when it isn't found by itself.
    #[serde(default)]
    pub claude: Option<String>,
}

impl AgentSettings {
    pub fn path() -> PathBuf {
        deskmesh_net::config_dir().join(SETTINGS_FILE)
    }

    /// Read fresh each time, so a change counts at once.
    pub fn load() -> Self {
        std::fs::read_to_string(Self::path())
            .ok()
            .and_then(|text| toml::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> std::io::Result<()> {
        let text = format!(
            "# Let your other computers send prompts to Claude Code on this one.\n{}",
            toml::to_string(self).map_err(std::io::Error::other)?
        );
        std::fs::create_dir_all(deskmesh_net::config_dir())?;
        std::fs::write(Self::path(), text)
    }
}

/// An ask sent from here: who to, since when, and where the reply goes.
type Waiting = (DeviceId, Instant, oneshot::Sender<Reply>);

enum Reply {
    Answer(AgentOutcome),
    Sessions(Result<Vec<AgentSession>, String>),
}

pub struct AgentHub {
    node: Node,
    next: AtomicU64,
    /// Asks sent from here, by number: who to and where the reply goes.
    waiting: Mutex<HashMap<u64, Waiting>>,
    /// Asks whose caller stopped waiting before the answer came; a later
    /// `result` picks them up.
    jobs: Mutex<HashMap<u64, (Instant, oneshot::Receiver<Reply>)>>,
    /// Conversations a prompt from another computer is running in here.
    busy: Mutex<Vec<String>>,
    running: AtomicUsize,
    /// Where `agent-bridge.json` goes.
    bridge_dir: PathBuf,
    /// Tests: settings used in place of `agent.toml`.
    #[cfg(test)]
    test_settings: Mutex<Option<AgentSettings>>,
}

/// Starts listening for `deskmesh mcp` on this computer. Call inside the
/// runtime.
pub fn start(node: Node) -> Arc<AgentHub> {
    start_in(node, deskmesh_net::config_dir())
}

/// At quit: stops prompts running here and removes the bridge file, so
/// nothing else can pose as this app on its old port.
pub fn stop_all() {
    QUITTING.store(true, Ordering::SeqCst);
    let _ = std::fs::remove_file(deskmesh_net::config_dir().join(BRIDGE_FILE));
}

fn start_in(node: Node, bridge_dir: PathBuf) -> Arc<AgentHub> {
    let hub = Arc::new(AgentHub {
        node,
        next: AtomicU64::new(seed()),
        waiting: Mutex::new(HashMap::new()),
        jobs: Mutex::new(HashMap::new()),
        busy: Mutex::new(Vec::new()),
        running: AtomicUsize::new(0),
        bridge_dir,
        #[cfg(test)]
        test_settings: Mutex::new(None),
    });
    let serving = Arc::clone(&hub);
    tokio::spawn(async move {
        if let Err(e) = serving.serve_bridge().await {
            note(format!("agent: can't listen for Claude Code here: {e}"));
        }
    });
    hub
}

/// Ask numbers start somewhere new each run, so an answer to an ask from
/// before a restart can't be taken for a new one.
/// Kept under 2^53, as Claude Code reads numbers as JavaScript does and a
/// bigger job number would come back changed.
fn seed() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() ^ (d.as_secs() as u32))
        .unwrap_or(1);
    u64::from(nanos) << 16
}

impl AgentHub {
    /// Takes the events that are about prompts, and passes on the rest.
    pub fn on_event(self: &Arc<Self>, event: NodeEvent) -> Option<NodeEvent> {
        match event {
            NodeEvent::Session {
                id,
                msg:
                    Session::AgentAsk {
                        ask,
                        prompt,
                        target,
                    },
            } => {
                let hub = Arc::clone(self);
                tokio::spawn(async move {
                    let outcome = hub.run_here(id, prompt, target).await;
                    // A computer that dropped for a moment still gets it.
                    let given_up = Instant::now() + BACK_WITHIN;
                    let answer = Session::AgentAnswer { ask, outcome };
                    while !hub.node.send(&id, answer.clone()) && Instant::now() < given_up {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                });
                None
            }
            NodeEvent::Session {
                id,
                msg: Session::AgentSessionsRequest { ask },
            } => {
                let node = self.node.clone();
                let enabled = self.settings().enabled;
                tokio::task::spawn_blocking(move || {
                    let sessions = if enabled {
                        list_sessions(SESSIONS_LISTED)
                    } else {
                        Err(NOT_ON.into())
                    };
                    node.send(&id, Session::AgentSessions { ask, sessions });
                });
                None
            }
            NodeEvent::Session {
                id,
                msg: Session::AgentAnswer { ask, outcome },
            } => {
                self.reply(id, ask, Reply::Answer(outcome));
                None
            }
            NodeEvent::Session {
                id,
                msg: Session::AgentSessions { ask, sessions },
            } => {
                self.reply(id, ask, Reply::Sessions(sessions));
                None
            }
            NodeEvent::Disconnected { id, name, reason } => {
                // Whatever was asked of it won't be answered if it stays away.
                let hub = Arc::clone(self);
                tokio::spawn(async move {
                    tokio::time::sleep(BACK_WITHIN).await;
                    if !hub.node.is_connected(&id) {
                        lock(&hub.waiting).retain(|_, (to, _, _)| *to != id);
                    }
                });
                Some(NodeEvent::Disconnected { id, name, reason })
            }
            other => Some(other),
        }
    }

    fn settings(&self) -> AgentSettings {
        #[cfg(test)]
        if let Some(settings) = lock(&self.test_settings).clone() {
            return settings;
        }
        AgentSettings::load()
    }

    fn reply(&self, from: DeviceId, ask: u64, reply: Reply) {
        let mut waiting = lock(&self.waiting);
        if waiting.get(&ask).is_some_and(|(to, _, _)| *to == from)
            && let Some((_, _, tx)) = waiting.remove(&ask)
        {
            let _ = tx.send(reply);
        }
    }

    fn send_ask(
        &self,
        to: DeviceId,
        msg: impl FnOnce(u64) -> Session,
    ) -> (u64, oneshot::Receiver<Reply>) {
        let ask = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        // Asks and jobs nobody came back for go after a while.
        lock(&self.jobs).retain(|_, (since, _)| since.elapsed() < KEEP_FOR);
        let mut waiting = lock(&self.waiting);
        waiting.retain(|_, (_, since, _)| since.elapsed() < KEEP_FOR);
        waiting.insert(ask, (to, Instant::now(), tx));
        drop(waiting);
        if !self.node.send(&to, msg(ask)) {
            lock(&self.waiting).remove(&ask);
        }
        (ask, rx)
    }

    // ------------------------------------------------------------ running

    async fn run_here(&self, from: DeviceId, prompt: String, target: AgentTarget) -> AgentOutcome {
        let refuse = |reason: &str| AgentOutcome::Refused {
            reason: reason.into(),
        };
        let settings = self.settings();
        if !settings.enabled {
            return refuse(NOT_ON);
        }
        if let AgentTarget::Continue { session } | AgentTarget::Copy { session } = &target
            && !is_session_id(session)
        {
            return refuse("That isn't a conversation id.");
        }
        let _slot = match RunSlot::take(&self.running) {
            Some(slot) => slot,
            None => {
                return refuse(
                    "This computer is already answering as many prompts as it takes at once. Try again shortly.",
                );
            }
        };
        let Some(claude) = find_claude(settings.claude.as_deref()) else {
            return refuse(
                "Claude Code isn't installed here, or DeskMesh can't find it. Put its path in agent.toml as claude = \"…\".",
            );
        };
        let session = match &target {
            AgentTarget::New { .. } => None,
            AgentTarget::Continue { session } | AgentTarget::Copy { session } => {
                Some(session.clone())
            }
        };
        if let AgentTarget::Continue { session } = &target {
            let mut busy = lock(&self.busy);
            if busy.contains(session) {
                return refuse("That conversation is already answering another prompt.");
            }
            busy.push(session.clone());
        }
        let folder = match &target {
            AgentTarget::New { folder } => folder
                .clone()
                .or(settings.folder.clone())
                .map(PathBuf::from),
            _ => session.as_deref().and_then(session_folder),
        }
        .or_else(home);
        let name = self
            .node
            .connections()
            .into_iter()
            .find(|c| c.id == from)
            .map(|c| c.device.name)
            .unwrap_or_else(|| from.short());
        note(format!(
            "agent: a prompt from {name} ({} characters) for {}",
            prompt.chars().count(),
            match &target {
                AgentTarget::New { .. } => "a new conversation",
                AgentTarget::Continue { .. } => "a conversation here",
                AgentTarget::Copy { .. } => "a copy of a conversation here",
            }
        ));
        let started = Instant::now();
        let mode = target.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            run_claude(&claude, folder.as_deref(), &prompt, &mode)
        })
        .await
        .unwrap_or_else(|e| AgentOutcome::Refused {
            reason: e.to_string(),
        });
        if let AgentTarget::Continue { session } = &target {
            lock(&self.busy).retain(|s| s != session);
        }
        note(format!(
            "agent: answered {name} after {:.0} s{}",
            started.elapsed().as_secs_f64(),
            match &outcome {
                AgentOutcome::Answered { failed: true, .. } => ", with an error",
                AgentOutcome::Refused { .. } => ", refused",
                _ => "",
            }
        ));
        outcome
    }

    // ------------------------------------------------------------ bridge

    async fn serve_bridge(self: Arc<Self>) -> std::io::Result<()> {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let port = listener.local_addr()?.port();
        let key = new_key()?;
        write_bridge_file(&self.bridge_dir, port, &key)?;
        loop {
            let (stream, _) = listener.accept().await?;
            let hub = Arc::clone(&self);
            let key = key.clone();
            tokio::spawn(async move {
                let (read, mut write) = stream.into_split();
                let mut line = String::new();
                let mut read = BufReader::new(read).take(4 * 1024 * 1024);
                if read.read_line(&mut line).await.is_err() {
                    return;
                }
                let answer = match serde_json::from_str::<Value>(&line) {
                    Ok(request) if request["key"].as_str() == Some(key.as_str()) => {
                        hub.bridge_request(&request).await
                    }
                    Ok(_) => json!({"error": "wrong key"}),
                    Err(e) => json!({"error": e.to_string()}),
                };
                let mut out = answer.to_string();
                out.push('\n');
                let _ = write.write_all(out.as_bytes()).await;
            });
        }
    }

    async fn bridge_request(&self, request: &Value) -> Value {
        let wait = Duration::from_secs(request["wait_seconds"].as_u64().unwrap_or(600).min(3600));
        let result = match request["op"].as_str() {
            Some("computers") => Ok(self.computers()),
            Some("sessions") => self.remote_sessions(request).await,
            Some("ask") => self.ask(request, wait).await,
            Some("result") => self.result(request, wait).await,
            _ => Err("unknown request".to_string()),
        };
        match result {
            Ok(v) => v,
            Err(e) => json!({ "error": e }),
        }
    }

    fn computers(&self) -> Value {
        let connected = self.node.connections();
        let list: Vec<Value> = self
            .node
            .peers()
            .into_iter()
            .map(|peer| {
                let live = connected.iter().find(|c| c.id == peer.id);
                json!({
                    "name": live.map(|c| c.device.name.clone()).unwrap_or(peer.name),
                    "os": peer.os,
                    "connected": live.is_some(),
                    "takes_prompts": live.is_some_and(|c| c.protocol >= AGENT_PROTOCOL),
                    "version": live.map(|c| c.device.app_version.clone()),
                })
            })
            .collect();
        json!({ "this_computer": self.node_name(), "computers": list })
    }

    fn node_name(&self) -> String {
        gethostname::gethostname().to_string_lossy().into_owned()
    }

    /// A connected computer by its name, or the start of it.
    fn pick(&self, request: &Value) -> Result<DeviceId, String> {
        let wanted = request["computer"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_lowercase();
        let connected = self.node.connections();
        let names = || {
            connected
                .iter()
                .map(|c| c.device.name.clone())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let exact = connected
            .iter()
            .find(|c| c.device.name.to_lowercase() == wanted);
        let starts: Vec<_> = connected
            .iter()
            .filter(|c| {
                c.device.name.to_lowercase().starts_with(&wanted)
                    || c.id.to_hex().to_lowercase().starts_with(&wanted)
            })
            .collect();
        let found = match (exact, starts.as_slice()) {
            (Some(c), _) => c,
            (None, [c]) => *c,
            (None, []) => {
                return Err(format!(
                    "No connected computer is called \"{wanted}\". Connected: {}",
                    names()
                ));
            }
            (None, _) => {
                return Err(format!(
                    "\"{wanted}\" could be more than one computer: {}",
                    names()
                ));
            }
        };
        if found.protocol < AGENT_PROTOCOL {
            return Err(format!(
                "{} has DeskMesh {}, which doesn't take prompts yet. Update it first.",
                found.device.name, found.device.app_version
            ));
        }
        Ok(found.id)
    }

    async fn remote_sessions(&self, request: &Value) -> Result<Value, String> {
        let to = self.pick(request)?;
        let (_, rx) = self.send_ask(to, |ask| Session::AgentSessionsRequest { ask });
        match tokio::time::timeout(SESSIONS_WAIT, rx).await {
            Ok(Ok(Reply::Sessions(Ok(sessions)))) => {
                Ok(json!({ "sessions": sessions.iter().map(|s| json!({
                "session": s.id,
                "folder": s.folder,
                "title": s.title,
                "changed": s.changed,
            })).collect::<Vec<_>>() }))
            }
            Ok(Ok(Reply::Sessions(Err(e)))) => Err(e),
            Ok(Ok(Reply::Answer(_))) => Err("an unexpected answer".into()),
            Ok(Err(_)) => Err(GONE.into()),
            Err(_) => Err("The other computer didn't answer.".into()),
        }
    }

    async fn ask(&self, request: &Value, wait: Duration) -> Result<Value, String> {
        let to = self.pick(request)?;
        let prompt = request["prompt"].as_str().unwrap_or("").to_string();
        if prompt.len() > LONGEST_PROMPT {
            return Err(format!(
                "The prompt is {} KB; at most {} KB goes over. Put the rest in a file on that computer and name it.",
                prompt.len() / 1024,
                LONGEST_PROMPT / 1024
            ));
        }
        if prompt.trim().is_empty() {
            return Err("The prompt is empty.".into());
        }
        let session = request["session"].as_str().map(str::to_string);
        let target = match (request["mode"].as_str().unwrap_or("new"), session) {
            ("new", _) => AgentTarget::New {
                folder: request["folder"].as_str().map(str::to_string),
            },
            ("continue", Some(session)) => AgentTarget::Continue { session },
            ("copy", Some(session)) => AgentTarget::Copy { session },
            ("continue" | "copy", None) => return Err("Say which conversation, as session.".into()),
            (other, _) => return Err(format!("mode is new, continue or copy, not {other}")),
        };
        let (ask, rx) = self.send_ask(to, |ask| Session::AgentAsk {
            ask,
            prompt,
            target,
        });
        self.wait_for(ask, rx, wait).await
    }

    async fn result(&self, request: &Value, wait: Duration) -> Result<Value, String> {
        let job = request["job"].as_u64().ok_or("Say which job.")?;
        let (_, rx) = lock(&self.jobs)
            .remove(&job)
            .ok_or("No such job: it may have been collected already.")?;
        self.wait_for(job, rx, wait).await
    }

    async fn wait_for(
        &self,
        ask: u64,
        mut rx: oneshot::Receiver<Reply>,
        wait: Duration,
    ) -> Result<Value, String> {
        match tokio::time::timeout(wait, &mut rx).await {
            Ok(Ok(Reply::Answer(AgentOutcome::Answered {
                text,
                session,
                failed,
            }))) => Ok(json!({ "answer": text, "session": session, "failed": failed })),
            Ok(Ok(Reply::Answer(AgentOutcome::Refused { reason }))) => Err(reason),
            Ok(Ok(Reply::Sessions(_))) => Err("an unexpected answer".into()),
            Ok(Err(_)) => Err(GONE.into()),
            Err(_) => {
                lock(&self.jobs).insert(ask, (Instant::now(), rx));
                Ok(json!({ "still_running": true, "job": ask }))
            }
        }
    }
}

const NOT_ON: &str = "That computer doesn't take prompts. On it, run: deskmesh agent on";
const GONE: &str = "The other computer disconnected before it answered.";

/// Holds one of the [`RUNS_AT_ONCE`] places while a prompt runs.
struct RunSlot<'a>(&'a AtomicUsize);

impl<'a> RunSlot<'a> {
    fn take(running: &'a AtomicUsize) -> Option<Self> {
        let mut now = running.load(Ordering::SeqCst);
        loop {
            if now >= RUNS_AT_ONCE {
                return None;
            }
            match running.compare_exchange_weak(now, now + 1, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => return Some(Self(running)),
                Err(actual) => now = actual,
            }
        }
    }
}

impl Drop for RunSlot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A Claude Code conversation id, as it names its files: letters, digits and
/// dashes, never starting with one, so it can't pass for an option or a path.
fn is_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 100
        && !id.starts_with('-')
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn new_key() -> std::io::Result<String> {
    let mut bytes = [0u8; 24];
    let rng = ring::rand::SystemRandom::new();
    ring::rand::SecureRandom::fill(&rng, &mut bytes)
        .map_err(|_| std::io::Error::other("no random numbers"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn write_bridge_file(dir: &Path, port: u16, key: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(BRIDGE_FILE);
    let text = json!({ "port": port, "key": key }).to_string();
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(text.as_bytes())
}

// ------------------------------------------------------------ Claude Code

fn home() -> Option<PathBuf> {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from)
}

/// Claude Code's own folder of settings and conversations.
fn claude_dir() -> Option<PathBuf> {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| home().map(|h| h.join(".claude")))
}

/// The Claude Code program: as set, on the path, where its installer puts
/// it, or inside the VS Code extension.
pub fn find_claude(set: Option<&str>) -> Option<PathBuf> {
    if let Some(set) = set {
        return Some(PathBuf::from(set));
    }
    let exe = if cfg!(windows) {
        "claude.exe"
    } else {
        "claude"
    };
    // On Windows, npm installs it as claude.cmd.
    let names: &[&str] = if cfg!(windows) {
        &[exe, "claude.cmd"]
    } else {
        &[exe]
    };
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            for name in names {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    if cfg!(windows)
        && let Some(npm) =
            std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join("npm/claude.cmd"))
        && npm.is_file()
    {
        return Some(npm);
    }
    let home = home()?;
    for candidate in [
        home.join(".local/bin").join(exe),
        home.join(".claude/local").join(exe),
    ] {
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    for editor in [".vscode", ".vscode-insiders", ".cursor"] {
        let Ok(entries) = std::fs::read_dir(home.join(editor).join("extensions")) else {
            continue;
        };
        let mut found: Vec<PathBuf> = entries
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("anthropic.claude-code-")
            })
            .map(|e| e.path().join("resources/native-binary").join(exe))
            .filter(|p| p.is_file())
            .collect();
        found.sort();
        if let Some(newest) = found.pop() {
            return Some(newest);
        }
    }
    None
}

/// Started at login, the app may have a bare path, and Claude's commands
/// need the usual places to find programs.
fn fuller_path() -> Option<std::ffi::OsString> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    if !cfg!(windows) {
        let mut more = vec![
            PathBuf::from("/opt/homebrew/bin"),
            PathBuf::from("/usr/local/bin"),
            PathBuf::from("/usr/bin"),
            PathBuf::from("/bin"),
        ];
        if let Some(home) = home() {
            more.push(home.join(".local/bin"));
            more.push(home.join(".cargo/bin"));
        }
        for dir in more {
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
    }
    std::env::join_paths(dirs).ok()
}

fn run_claude(
    claude: &Path,
    folder: Option<&Path>,
    prompt: &str,
    target: &AgentTarget,
) -> AgentOutcome {
    let mut command = Command::new(claude);
    command.args([
        "-p",
        "--output-format",
        "json",
        "--permission-prompts",
        "none",
    ]);
    match target {
        AgentTarget::New { .. } => {}
        AgentTarget::Continue { session } => {
            command.arg(format!("--resume={session}"));
        }
        AgentTarget::Copy { session } => {
            command.args([format!("--resume={session}"), "--fork-session".into()]);
        }
    }
    if let Some(folder) = folder {
        command.current_dir(folder);
    }
    if let Some(path) = fuller_path() {
        command.env("PATH", path);
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // No console window popping up on the computer running it.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            return AgentOutcome::Refused {
                reason: format!("Couldn't start Claude Code ({}): {e}", claude.display()),
            };
        }
    };
    // The prompt goes in on its own, so no length or quoting limit applies.
    if let Some(mut stdin) = child.stdin.take() {
        let prompt = prompt.to_string();
        std::thread::spawn(move || {
            let _ = stdin.write_all(prompt.as_bytes());
        });
    }
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let out = std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(s) = stdout.as_mut() {
            let _ = s.read_to_string(&mut text);
        }
        text
    });
    let err = std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(s) = stderr.as_mut() {
            let _ = s.read_to_string(&mut text);
        }
        text
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if started.elapsed() > RUN_FOR_AT_MOST || QUITTING.load(Ordering::SeqCst) => {
                stop_tree(&mut child);
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(200)),
            Err(_) => break None,
        }
    };
    let stdout = out.join().unwrap_or_default();
    let stderr = err.join().unwrap_or_default();
    if status.is_none() {
        return AgentOutcome::Refused {
            reason: if QUITTING.load(Ordering::SeqCst) {
                "DeskMesh on that computer was quit while Claude was answering.".into()
            } else {
                "Claude Code ran for an hour without finishing, so it was stopped.".into()
            },
        };
    }
    answer_from(&stdout, &stderr)
}

/// Stops Claude and whatever it started.
fn stop_tree(child: &mut std::process::Child) {
    let pid = child.id().to_string();
    #[cfg(unix)]
    {
        // It leads its own process group, started so below.
        let _ = Command::new("kill")
            .args(["-TERM", &format!("-{pid}")])
            .status();
        std::thread::sleep(Duration::from_millis(500));
        let _ = Command::new("kill")
            .args(["-KILL", &format!("-{pid}")])
            .status();
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = Command::new("taskkill")
            .args(["/T", "/F", "/PID", &pid])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(0x0800_0000)
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Claude Code's JSON result, or why there isn't one.
fn answer_from(stdout: &str, stderr: &str) -> AgentOutcome {
    let parsed = stdout
        .lines()
        .rev()
        .find_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
        .filter(|v| v.get("session_id").is_some() || v.get("result").is_some());
    let Some(result) = parsed else {
        let why = if stderr.trim().is_empty() {
            stdout
        } else {
            stderr
        };
        return AgentOutcome::Refused {
            reason: format!("Claude Code gave no answer: {}", cut(why.trim(), 2000)),
        };
    };
    AgentOutcome::Answered {
        text: cut(result["result"].as_str().unwrap_or(""), LONGEST_ANSWER),
        session: result["session_id"].as_str().unwrap_or("").to_string(),
        failed: result["is_error"].as_bool().unwrap_or(false),
    }
}

fn cut(text: &str, at_most: usize) -> String {
    if text.len() <= at_most {
        return text.to_string();
    }
    let mut end = at_most;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n[… cut: {} more bytes]", &text[..end], text.len() - end)
}

// ------------------------------------------------------------ conversations

/// The newest Claude Code conversations on this computer.
pub fn list_sessions(at_most: usize) -> Result<Vec<AgentSession>, String> {
    let projects = claude_dir().ok_or("no home folder")?.join("projects");
    let mut files: Vec<(SystemTime, PathBuf)> = Vec::new();
    let dirs = std::fs::read_dir(&projects)
        .map_err(|_| "Claude Code has no conversations here yet.".to_string())?;
    for dir in dirs.flatten() {
        let Ok(entries) = std::fs::read_dir(dir.path()) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "jsonl")
                && let Ok(changed) = entry.metadata().and_then(|m| m.modified())
            {
                files.push((changed, path));
            }
        }
    }
    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    Ok(files
        .into_iter()
        .take(at_most)
        .filter_map(|(changed, path)| {
            let id = path.file_stem()?.to_string_lossy().to_string();
            let (folder, title) = describe(&path);
            Some(AgentSession {
                id,
                folder: folder.unwrap_or_default(),
                title: title.unwrap_or_default(),
                changed: changed
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0),
            })
        })
        .collect())
}

/// The folder a conversation works in.
fn session_folder(session: &str) -> Option<PathBuf> {
    if !is_session_id(session) {
        return None;
    }
    let projects = claude_dir()?.join("projects");
    for dir in std::fs::read_dir(projects).ok()?.flatten() {
        let path = dir.path().join(format!("{session}.jsonl"));
        if path.is_file() {
            return describe(&path).0.map(PathBuf::from).filter(|p| p.is_dir());
        }
    }
    None
}

/// A conversation's folder and the start of its first real prompt, from the
/// first part of its file.
fn describe(path: &Path) -> (Option<String>, Option<String>) {
    let Ok(file) = std::fs::File::open(path) else {
        return (None, None);
    };
    let mut head = String::new();
    let _ = file.take(256 * 1024).read_to_string(&mut head);
    let (mut folder, mut title) = (None, None);
    for line in head.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if folder.is_none() {
            folder = v["cwd"].as_str().map(str::to_string);
        }
        if title.is_none() && v["type"] == "user" {
            let content = &v["message"]["content"];
            let text = content.as_str().map(str::to_string).or_else(|| {
                content.as_array().and_then(|parts| {
                    parts
                        .iter()
                        .find(|p| p["type"] == "text")
                        .and_then(|p| p["text"].as_str())
                        .map(str::to_string)
                })
            });
            if let Some(text) =
                text.filter(|t| !t.trim_start().starts_with('<') && !t.trim().is_empty())
            {
                let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
                title = Some(one_line.chars().take(100).collect());
            }
        }
        if folder.is_some() && title.is_some() {
            break;
        }
    }
    (folder, title)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two DeskMesh nodes on this computer, paired and connected, each with
    /// its prompt hub. The bridge file goes to a test folder.
    async fn two(root: &Path) -> (Arc<AgentHub>, Arc<AgentHub>, String) {
        use deskmesh_net::{NodeConfig, Peer, PeerPermissions};
        let start = |name: &str| {
            let (node, mut events) = Node::start(NodeConfig {
                dir: root.join(name),
                port: 0,
                device: deskmesh_proto::DeviceInfo {
                    name: name.into(),
                    os: "test".into(),
                    app_version: "0".into(),
                    screens: Vec::new(),
                },
                discovery: false,
            })
            .expect("node");
            let hub = start_in(node, root.join("bridge"));
            let feed = Arc::clone(&hub);
            tokio::spawn(async move {
                while let Some(event) = events.recv().await {
                    let _ = feed.on_event(event);
                }
            });
            hub
        };
        let (a, b) = (start("Asker"), start("Runner"));
        let trust = |hub: &AgentHub, other: &AgentHub| {
            let port = other.node.local_addr().expect("addr").port();
            hub.node.add_trusted(Peer {
                id: other.node.id(),
                name: "other".into(),
                os: "test".into(),
                addresses: vec![std::net::SocketAddr::from(([127, 0, 0, 1], port))],
                paired_at: 0,
                permissions: PeerPermissions::default(),
            });
        };
        trust(&a, &b);
        trust(&b, &a);
        let t = Instant::now();
        while !(a.node.is_connected(&b.node.id()) && b.node.is_connected(&a.node.id())) {
            assert!(t.elapsed() < Duration::from_secs(5), "not connected");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        (a, b, "Runner".into())
    }

    fn temp(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("deskmesh-agent-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        dir
    }

    #[tokio::test]
    async fn refused_until_turned_on() {
        let root = temp("off");
        let (a, _b, runner) = two(&root).await;
        let answer = a
            .bridge_request(
                &json!({"op": "ask", "computer": runner, "prompt": "hi", "wait_seconds": 10}),
            )
            .await;
        assert!(
            answer["error"]
                .as_str()
                .unwrap_or("")
                .contains("doesn't take prompts"),
            "{answer}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Stands in for Claude Code: answers with what came in, as JSON.
    #[cfg(unix)]
    fn fake_claude(dir: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("claude");
        std::fs::write(
            &path,
            "#!/bin/sh\nprompt=$(cat)\necho \"{\\\"type\\\":\\\"result\\\",\\\"is_error\\\":false,\\\"result\\\":\\\"got: $prompt in $(basename \"$PWD\") args $*\\\",\\\"session_id\\\":\\\"s-42\\\"}\"\n",
        )
        .expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("mode");
        path
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_prompt_goes_over_and_the_answer_comes_back() {
        let root = temp("on");
        let work = root.join("work");
        std::fs::create_dir_all(&work).expect("dir");
        let (a, b, runner) = two(&root).await;
        *lock(&b.test_settings) = Some(AgentSettings {
            enabled: true,
            folder: Some(work.display().to_string()),
            claude: Some(fake_claude(&root).display().to_string()),
        });
        let listed = a.bridge_request(&json!({"op": "computers"})).await;
        assert_eq!(listed["computers"][0]["takes_prompts"], true, "{listed}");

        let answer = a
            .bridge_request(
                &json!({"op": "ask", "computer": "run", "prompt": "hello", "wait_seconds": 20}),
            )
            .await;
        let text = answer["answer"].as_str().unwrap_or_default();
        assert!(text.contains("got: hello in work"), "{answer}");
        assert!(text.contains("--permission-prompts none"), "{answer}");
        assert_eq!(answer["session"], "s-42");

        let more = a
            .bridge_request(&json!({"op": "ask", "computer": runner, "prompt": "more", "mode": "copy", "session": "s-42"}))
            .await;
        let text = more["answer"].as_str().unwrap_or_default();
        assert!(text.contains("--resume=s-42 --fork-session"), "{more}");
        let bad = a
            .bridge_request(&json!({"op": "ask", "computer": runner, "prompt": "x", "mode": "continue", "session": "--settings={}"}))
            .await;
        assert_eq!(bad["error"], "That isn't a conversation id.", "{bad}");
        let big = a
            .bridge_request(
                &json!({"op": "ask", "computer": runner, "prompt": "x".repeat(LONGEST_PROMPT + 1)}),
            )
            .await;
        assert!(
            big["error"].as_str().unwrap_or("").contains("at most"),
            "{big}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_slow_answer_becomes_a_job() {
        let root = temp("slow");
        let (a, b, runner) = two(&root).await;
        let slow = root.join("claude");
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(&slow, "#!/bin/sh\ncat >/dev/null\nsleep 2\necho '{\"result\":\"late\",\"session_id\":\"s\"}'\n").expect("write");
            std::fs::set_permissions(&slow, std::fs::Permissions::from_mode(0o755)).expect("mode");
        }
        *lock(&b.test_settings) = Some(AgentSettings {
            enabled: true,
            folder: None,
            claude: Some(slow.display().to_string()),
        });
        let first = a
            .bridge_request(
                &json!({"op": "ask", "computer": runner, "prompt": "x", "wait_seconds": 0}),
            )
            .await;
        assert_eq!(first["still_running"], true, "{first}");
        let later = a
            .bridge_request(&json!({"op": "result", "job": first["job"], "wait_seconds": 10}))
            .await;
        assert_eq!(later["answer"], "late", "{later}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn only_plain_ids_name_a_conversation() {
        assert!(is_session_id("b81a2e2c-e4b5-4bc4-a6f4-a4964edbb9e9"));
        for bad in [
            "",
            "--dangerously-skip-permissions",
            "-x",
            "../../etc",
            "a b",
            "a/b",
            "a\\b",
        ] {
            assert!(!is_session_id(bad), "{bad}");
        }
    }

    #[test]
    fn job_numbers_survive_javascript() {
        assert!(seed() < (1u64 << 53));
    }

    #[test]
    fn reads_a_result() {
        let out = r#"{"type":"result","subtype":"success","is_error":false,"result":"Done.","session_id":"abc"}"#;
        assert_eq!(
            answer_from(out, ""),
            AgentOutcome::Answered {
                text: "Done.".into(),
                session: "abc".into(),
                failed: false
            }
        );
    }

    #[test]
    fn no_result_says_why() {
        match answer_from("", "Error: not logged in") {
            AgentOutcome::Refused { reason } => {
                assert!(reason.contains("not logged in"), "{reason}")
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn long_answers_are_cut_on_a_character() {
        let text = "é".repeat(10);
        let cut = cut(&text, 5);
        assert!(cut.starts_with("éé"), "{cut}");
        assert!(cut.contains("more bytes"));
    }

    #[test]
    fn a_conversation_is_told_by_its_first_real_prompt() {
        let dir = std::env::temp_dir().join(format!("deskmesh-agent-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("s1.jsonl");
        std::fs::write(
            &path,
            concat!(
                r#"{"type":"user","cwd":"/work/app","message":{"role":"user","content":"<command-name>/clear</command-name>"}}"#, "\n",
                r#"{"type":"user","cwd":"/work/app","message":{"role":"user","content":[{"type":"text","text":"Fix   the\nbuild"}]}}"#, "\n",
            ),
        )
        .expect("write");
        assert_eq!(
            describe(&path),
            (Some("/work/app".into()), Some("Fix the build".into()))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
