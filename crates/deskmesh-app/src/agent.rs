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
//! refused, never waited for. It runs at low priority, so keyboard and mouse
//! sharing stay smooth while it works.
//!
//! A prompt can also go into a chat open in a window on the other computer,
//! as a message from another Claude, and its answer comes back: see
//! `claude/open.rs`. That needs nothing from the internet either.
//!
//! What is particular to Claude Code is in [`claude`], behind [`Assistant`].
//! Another assistant, Codex say, is one more [`Assistant`], plus a message that
//! names which one a prompt is for, for computers new enough to know it.

mod claude;

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use deskmesh_net::{DeviceId, Node, NodeEvent};
use deskmesh_platform::note;
use deskmesh_proto::{
    AGENT_PROTOCOL, AgentChat, AgentOutcome, AgentSession, AgentTarget, OPEN_CHAT_PROTOCOL, Session,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::oneshot;

/// The longest one prompt may run before Claude is stopped.
const RUN_FOR_AT_MOST: Duration = Duration::from_secs(60 * 60);
/// How much of an answer travels; the rest is cut, saying so.
pub(crate) const LONGEST_ANSWER: usize = 512 * 1024;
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
/// How many prompts typed into open chats here are waited on at once.
const OPEN_AT_ONCE: usize = 8;
/// How long an ask or a job nobody collects is kept.
const KEEP_FOR: Duration = Duration::from_secs(2 * 60 * 60);
/// How long a computer that dropped has to come back before what was asked
/// of it counts as lost. A Wi-Fi blip reconnects well within this.
const BACK_WITHIN: Duration = Duration::from_secs(90);
/// Set at quit: running prompts stop.
static QUITTING: AtomicBool = AtomicBool::new(false);
const SETTINGS_FILE: &str = "agent.toml";
/// How many local connections to the bridge are served at once.
const BRIDGE_CONNECTIONS: usize = 32;
/// How long a local connection has to send its request.
const BRIDGE_READ_WITHIN: Duration = Duration::from_secs(10);

/// Whether DeskMesh is quitting, so whatever waits stops.
pub(crate) fn quitting() -> bool {
    QUITTING.load(Ordering::SeqCst)
}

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
        // Read for every prompt, so never seen half written.
        deskmesh_net::write_atomic(&Self::path(), text.as_bytes()).map_err(std::io::Error::other)
    }
}

/// A coding assistant that answers prompts on this computer.
pub trait Assistant: Send + Sync {
    /// Its name, for people.
    fn name(&self) -> &'static str;
    /// The key in `agent.toml` that gives its program's path.
    fn program_setting(&self) -> &'static str;
    /// Its program: as set in `agent.toml`, or found where it is installed.
    fn find(&self, set: Option<&str>) -> Option<PathBuf>;
    /// Whether this can be one of its conversation ids. Whatever passes is
    /// put on its command line, so it must never pass for an option or a path.
    fn valid_session(&self, id: &str) -> bool {
        is_session_id(id)
    }
    /// What it is started with for a prompt, which goes in on standard input.
    fn args(&self, target: &AgentTarget) -> Vec<String>;
    /// Different arguments to try once more with, when a run shows this
    /// version doesn't take one of them.
    fn retry_args(&self, _args: &[String], _ran: &Ran) -> Option<Vec<String>> {
        None
    }
    /// Its answer, from how its run went.
    fn answer(&self, ran: &Ran) -> AgentOutcome;
    /// Its newest conversations here.
    fn sessions(&self, at_most: usize) -> Result<Vec<AgentSession>, String>;
    /// The folder a conversation here works in, or why it can't go on.
    fn session_folder(&self, session: &str) -> Result<PathBuf, String>;
    /// When a conversation here last changed.
    fn session_changed(&self, session: &str) -> Option<SystemTime>;
    /// Its chats open in windows here now.
    fn open_chats(&self) -> Result<Vec<AgentChat>, String> {
        Err(format!("{} can't take prompts in open chats.", self.name()))
    }
    /// The conversation id of the open chat `chat`, its id or name.
    fn resolve_open(&self, _chat: &str) -> Result<String, String> {
        Err(format!("{} can't take prompts in open chats.", self.name()))
    }
    /// Types `prompt` into the open chat `chat`, its id or name, and waits
    /// until `until` for its answer.
    fn tell_open(&self, _chat: &str, _prompt: &str, _until: Instant) -> AgentOutcome {
        AgentOutcome::Refused {
            reason: format!("{} can't take prompts in open chats.", self.name()),
        }
    }
}

/// What the assistant printed, and whether it ended well.
pub struct Ran {
    pub stdout: String,
    pub stderr: String,
    pub success: bool,
}

/// The assistant that answers prompts here: Claude Code, the only one so far.
pub fn assistant() -> Arc<dyn Assistant> {
    Arc::new(claude::Claude::default())
}

/// An ask sent from here: who to, since when, and where the reply goes.
type Waiting = (DeviceId, Instant, oneshot::Sender<Reply>);

enum Reply {
    Answer(AgentOutcome),
    Sessions(Result<Vec<AgentSession>, String>),
    Chats(Result<Vec<AgentChat>, String>),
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
    /// When prompts from other computers last changed each conversation, so
    /// a change since then tells it is in use in a window.
    ours: Mutex<HashMap<String, SystemTime>>,
    running: AtomicUsize,
    /// Prompts typed into open chats here, still waited on.
    open_running: AtomicUsize,
    /// Where `agent-bridge.json` goes.
    bridge_dir: PathBuf,
    /// Who answers prompts here.
    assistant: Arc<dyn Assistant>,
    /// Tests: settings used in place of `agent.toml`, which they never read.
    #[cfg(test)]
    test_settings: Mutex<AgentSettings>,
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
    start_with(node, bridge_dir, assistant())
}

fn start_with(node: Node, bridge_dir: PathBuf, assistant: Arc<dyn Assistant>) -> Arc<AgentHub> {
    let hub = Arc::new(AgentHub {
        node,
        next: AtomicU64::new(seed()),
        waiting: Mutex::new(HashMap::new()),
        jobs: Mutex::new(HashMap::new()),
        busy: Mutex::new(Vec::new()),
        ours: Mutex::new(HashMap::new()),
        running: AtomicUsize::new(0),
        open_running: AtomicUsize::new(0),
        bridge_dir,
        assistant,
        #[cfg(test)]
        test_settings: Mutex::new(AgentSettings::default()),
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
                let assistant = Arc::clone(&self.assistant);
                tokio::task::spawn_blocking(move || {
                    let sessions = if enabled {
                        assistant.sessions(SESSIONS_LISTED)
                    } else {
                        Err(NOT_ON.into())
                    };
                    node.send(&id, Session::AgentSessions { ask, sessions });
                });
                None
            }
            NodeEvent::Session {
                id,
                msg: Session::AgentChatsRequest { ask },
            } => {
                let node = self.node.clone();
                let enabled = self.settings().enabled;
                let assistant = Arc::clone(&self.assistant);
                tokio::task::spawn_blocking(move || {
                    let chats = if enabled {
                        assistant.open_chats()
                    } else {
                        Err(NOT_ON.into())
                    };
                    node.send(&id, Session::AgentChats { ask, chats });
                });
                None
            }
            NodeEvent::Session {
                id,
                msg: Session::AgentChats { ask, chats },
            } => {
                self.reply(id, ask, Reply::Chats(chats));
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
        return lock(&self.test_settings).clone();
        #[cfg(not(test))]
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
        if let AgentTarget::Open { chat } = target {
            return self.tell_open_here(from, chat, prompt).await;
        }
        let assistant = Arc::clone(&self.assistant);
        if let AgentTarget::Continue { session } | AgentTarget::Copy { session } = &target
            && !assistant.valid_session(session)
        {
            return refuse("That isn't a conversation id.");
        }
        let _slot = match RunSlot::take(&self.running, RUNS_AT_ONCE) {
            Some(slot) => slot,
            None => {
                return refuse(
                    "This computer is already answering as many prompts as it takes at once. Try again shortly.",
                );
            }
        };
        // Taken before anything about the conversation is read, so a prompt
        // still running in it can't change it underneath.
        let _busy = match &target {
            AgentTarget::Continue { session } => match Busy::take(&self.busy, session) {
                Some(busy) => Some(busy),
                None => return refuse("That conversation is already answering another prompt."),
            },
            _ => None,
        };
        // Looking through folders can take a while, so not on the threads
        // that keep the network going.
        let prepared = {
            let (assistant, target) = (Arc::clone(&assistant), target.clone());
            tokio::task::spawn_blocking(move || prepare(&*assistant, &settings, &target)).await
        };
        let Prepared {
            program,
            folder,
            changed,
        } = match prepared {
            Ok(Ok(prepared)) => prepared,
            Ok(Err(why)) => return refuse(&why),
            Err(e) => return refuse(&e.to_string()),
        };
        // Changed since a prompt from here last did, and only just: someone is
        // likely at it in a window, and two writing one conversation spoil it.
        if let AgentTarget::Continue { session } = &target
            && let Some(changed) = changed
            && let Ok(ago) = SystemTime::now().duration_since(changed)
            && ago < IN_USE_WITHIN
            && lock(&self.ours)
                .get(session)
                .is_none_or(|ours| changed > *ours)
        {
            return refuse(&format!(
                "That conversation changed {} seconds ago on this computer, so it may be open in a window. Use mode copy to work in a copy of it.",
                ago.as_secs()
            ));
        }
        let name = self.sender_name(from);
        note(format!(
            "agent: a prompt from {name} ({} characters) for {}",
            prompt.chars().count(),
            match &target {
                AgentTarget::New { .. } => "a new conversation",
                AgentTarget::Continue { .. } => "a conversation here",
                AgentTarget::Copy { .. } => "a copy of a conversation here",
                AgentTarget::Open { .. } => "a chat open here",
            }
        ));
        let started = Instant::now();
        let args = assistant.args(&target);
        let given = match &target {
            AgentTarget::Continue { session } | AgentTarget::Copy { session } => {
                Some(session.clone())
            }
            AgentTarget::New { .. } | AgentTarget::Open { .. } => None,
        };
        let (outcome, changed) = tokio::task::spawn_blocking(move || {
            let ran =
                run_program(&program, &args, &folder, &prompt).and_then(|ran| {
                    match assistant.retry_args(&args, &ran) {
                        Some(older) => run_program(&program, &older, &folder, &prompt),
                        None => Ok(ran),
                    }
                });
            let outcome = match ran {
                Ok(ran) => assistant.answer(&ran),
                Err(reason) => AgentOutcome::Refused {
                    reason: format!("{}: {reason}", assistant.name()),
                },
            };
            // Whatever this run changed, it changed, however it ended: the
            // conversation it was given, and the one it answered in.
            let answered = match &outcome {
                AgentOutcome::Answered { session, .. } => Some(session.clone()),
                AgentOutcome::Refused { .. } => None,
            };
            let changed: Vec<(String, SystemTime)> = given
                .into_iter()
                .chain(answered)
                .filter(|session| assistant.valid_session(session))
                .filter_map(|session| {
                    let at = assistant.session_changed(&session)?;
                    Some((session, at))
                })
                .collect();
            (outcome, changed)
        })
        .await
        .unwrap_or_else(|e| {
            let reason = e.to_string();
            (AgentOutcome::Refused { reason }, Vec::new())
        });
        if !changed.is_empty() {
            let mut ours = lock(&self.ours);
            let keep_after = SystemTime::now() - IN_USE_WITHIN;
            ours.retain(|_, at| *at > keep_after);
            ours.extend(changed);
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

    fn sender_name(&self, from: DeviceId) -> String {
        self.node
            .connections()
            .into_iter()
            .find(|c| c.id == from)
            .map(|c| c.device.name)
            .unwrap_or_else(|| from.short())
    }

    /// Types a prompt into a chat open here and waits for its answer.
    async fn tell_open_here(&self, from: DeviceId, chat: String, prompt: String) -> AgentOutcome {
        let refuse = |reason: &str| AgentOutcome::Refused {
            reason: reason.into(),
        };
        let Some(_slot) = RunSlot::take(&self.open_running, OPEN_AT_ONCE) else {
            return refuse(
                "This computer is already waiting on as many open chats as it takes at once. Try again shortly.",
            );
        };
        // One prompt from here per chat at a time, however it is named, so
        // each answer is told apart from the next.
        let resolved = {
            let (assistant, chat) = (Arc::clone(&self.assistant), chat.clone());
            tokio::task::spawn_blocking(move || assistant.resolve_open(&chat)).await
        };
        let session = match resolved {
            Ok(Ok(session)) => session,
            Ok(Err(why)) => return refuse(&why),
            Err(e) => return refuse(&e.to_string()),
        };
        // The same mark as carrying the conversation on, so the two never
        // write it at once.
        let Some(_busy) = Busy::take(&self.busy, &session) else {
            return refuse("That chat is still answering another prompt from DeskMesh.");
        };
        let name = self.sender_name(from);
        note(format!(
            "agent: a prompt from {name} ({} characters) for a chat open here",
            prompt.chars().count()
        ));
        // Said up front, so the chat knows who asks and that its answer goes back.
        let prompt = format!(
            "[From Claude Code on {name}, through DeskMesh. Your answer to this goes back to it.]\n\n{prompt}"
        );
        let started = Instant::now();
        let assistant = Arc::clone(&self.assistant);
        let until = Instant::now() + RUN_FOR_AT_MOST;
        let outcome =
            tokio::task::spawn_blocking(move || assistant.tell_open(&session, &prompt, until))
                .await
                .unwrap_or_else(|e| AgentOutcome::Refused {
                    reason: e.to_string(),
                });
        note(format!(
            "agent: a chat here answered {name} after {:.0} s{}",
            started.elapsed().as_secs_f64(),
            if matches!(outcome, AgentOutcome::Refused { .. }) {
                ", refused"
            } else {
                ""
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
        // Anything on this computer can connect before showing the key, so
        // what it may hold up is limited.
        let open = Arc::new(tokio::sync::Semaphore::new(BRIDGE_CONNECTIONS));
        loop {
            let (stream, _) = listener.accept().await?;
            let Ok(permit) = Arc::clone(&open).try_acquire_owned() else {
                continue;
            };
            let hub = Arc::clone(&self);
            let key = key.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let (read, mut write) = stream.into_split();
                let mut line = String::new();
                let mut read = BufReader::new(read).take(LONGEST_PROMPT as u64 + 64 * 1024);
                let request = tokio::time::timeout(BRIDGE_READ_WITHIN, read.read_line(&mut line));
                if !matches!(request.await, Ok(Ok(_))) {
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
            Some("chats") => self.remote_chats(request).await,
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

    /// A connected computer by its name, or the start of it, new enough for
    /// prompts.
    fn pick(&self, request: &Value) -> Result<DeviceId, String> {
        self.pick_new_enough(request, AGENT_PROTOCOL)
    }

    fn pick_new_enough(&self, request: &Value, protocol: u16) -> Result<DeviceId, String> {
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
        if found.protocol < protocol {
            return Err(format!(
                "{} has DeskMesh {}, which is too old for this. Update it first.",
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
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                Ok(json!({
                    "sessions": sessions.iter().map(|s| json!({
                        "session": s.id,
                        "folder": s.folder,
                        "title": s.title,
                        "changed": s.changed,
                        "minutes_ago": now.saturating_sub(s.changed) / 60,
                    })).collect::<Vec<_>>(),
                    "note": "One changed in the last few minutes may be open in a window there: use mode copy for it, not continue.",
                }))
            }
            Ok(Ok(Reply::Sessions(Err(e)))) => Err(e),
            Ok(Ok(_)) => Err("an unexpected answer".into()),
            Ok(Err(_)) => Err(GONE.into()),
            Err(_) => Err("The other computer didn't answer.".into()),
        }
    }

    async fn remote_chats(&self, request: &Value) -> Result<Value, String> {
        let to = self.pick_new_enough(request, OPEN_CHAT_PROTOCOL)?;
        let (_, rx) = self.send_ask(to, |ask| Session::AgentChatsRequest { ask });
        match tokio::time::timeout(SESSIONS_WAIT, rx).await {
            Ok(Ok(Reply::Chats(Ok(chats)))) => Ok(json!({
                "chats": chats.iter().map(|c| json!({
                    "chat": c.name,
                    "session": c.session,
                    "folder": c.folder,
                    "busy": c.busy,
                })).collect::<Vec<_>>(),
                "note": "Use ask_claude with mode open and session set to a chat's name or session to type into it; a busy chat answers when it is done with what it is on.",
            })),
            Ok(Ok(Reply::Chats(Err(e)))) => Err(e),
            Ok(Ok(_)) => Err("an unexpected answer".into()),
            Ok(Err(_)) => Err(GONE.into()),
            Err(_) => Err("The other computer didn't answer.".into()),
        }
    }

    async fn ask(&self, request: &Value, wait: Duration) -> Result<Value, String> {
        let open = request["mode"].as_str() == Some("open");
        let to = if open {
            self.pick_new_enough(request, OPEN_CHAT_PROTOCOL)?
        } else {
            self.pick(request)?
        };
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
                // Left blank, as models often fill in what is optional.
                folder: request["folder"]
                    .as_str()
                    .map(str::trim)
                    .filter(|f| !f.is_empty())
                    .map(str::to_string),
            },
            ("continue", Some(session)) => AgentTarget::Continue { session },
            ("copy", Some(session)) => AgentTarget::Copy { session },
            ("open", Some(chat)) => AgentTarget::Open { chat },
            ("continue" | "copy", None) => return Err("Say which conversation, as session.".into()),
            ("open", None) => return Err("Say which open chat, as session: its name or id.".into()),
            (other, _) => return Err(format!("mode is new, continue, copy or open, not {other}")),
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
            Ok(Ok(_)) => Err("an unexpected answer".into()),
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

/// How recently a conversation changed, not by a prompt from here, for it to
/// count as open in a window.
const IN_USE_WITHIN: Duration = Duration::from_secs(120);

/// What a prompt needs before it runs.
struct Prepared {
    program: PathBuf,
    folder: PathBuf,
    /// For a conversation carried on: when it last changed.
    changed: Option<SystemTime>,
}

fn prepare(
    assistant: &dyn Assistant,
    settings: &AgentSettings,
    target: &AgentTarget,
) -> Result<Prepared, String> {
    let set = settings.claude.as_deref().filter(|s| !s.trim().is_empty());
    let Some(program) = assistant.find(set) else {
        return Err(format!(
            "{} isn't installed here, or DeskMesh can't find it. Put its path in agent.toml as {} = \"…\".",
            assistant.name(),
            assistant.program_setting()
        ));
    };
    let program = locate(&program);
    if !program.is_file() {
        return Err(format!(
            "{} isn't at {}. Fix {} in agent.toml.",
            assistant.name(),
            program.display(),
            assistant.program_setting()
        ));
    }
    // Where it works: a conversation in its own folder, as that is where it
    // is found again; a new one where asked, or as set, or at home.
    let folder = match target {
        AgentTarget::New {
            folder: Some(folder),
        } => {
            let folder = resolve_folder(folder);
            if !folder.is_dir() {
                return Err(format!(
                    "There's no folder {} on this computer.",
                    folder.display()
                ));
            }
            folder
        }
        AgentTarget::New { folder: None } => match settings.folder.as_deref().map(resolve_folder) {
            Some(folder) if folder.is_dir() => folder,
            _ => home().ok_or("This computer has no home folder to work in.")?,
        },
        AgentTarget::Continue { session } | AgentTarget::Copy { session } => {
            assistant.session_folder(session)?
        }
        AgentTarget::Open { .. } => return Err("An open chat isn't started here.".into()),
    };
    // Open in a window, however long it has sat still: two writing one
    // conversation spoil it.
    if let AgentTarget::Continue { session } = target
        && assistant
            .open_chats()
            .is_ok_and(|chats| chats.iter().any(|c| c.session == *session))
    {
        return Err(
            "That conversation is open in a window on this computer. Use mode open to type into it, or mode copy to work in a copy."
                .into(),
        );
    }
    let changed = match target {
        AgentTarget::Continue { session } => assistant.session_changed(session),
        _ => None,
    };
    Ok(Prepared {
        program,
        folder,
        changed,
    })
}

/// A program as set by a person: `~` for home, and a bare name looked up on
/// the path, with `.exe` or `.cmd` on Windows.
fn locate(program: &Path) -> PathBuf {
    let text = program.to_string_lossy();
    if text.starts_with('~') {
        return resolve_folder(&text);
    }
    let windows_names = |p: &Path| {
        if cfg!(windows) && p.extension().is_none() {
            vec![p.with_extension("exe"), p.with_extension("cmd")]
        } else {
            Vec::new()
        }
    };
    if program.components().count() == 1 && !program.is_absolute() {
        let dirs = fuller_path(program)
            .map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
            .unwrap_or_default();
        for dir in dirs {
            let candidate = dir.join(program);
            if candidate.is_file() {
                return candidate;
            }
            if let Some(found) = windows_names(&candidate).into_iter().find(|p| p.is_file()) {
                return found;
            }
        }
    }
    if !program.is_file()
        && let Some(found) = windows_names(program).into_iter().find(|p| p.is_file())
    {
        return found;
    }
    program.to_path_buf()
}

/// A folder as a person or a model writes it: `~` for home, and a path that
/// isn't full counted from home, never from wherever DeskMesh started.
fn resolve_folder(folder: &str) -> PathBuf {
    let folder = folder.trim();
    let home = home().unwrap_or_default();
    if folder == "~" {
        return home;
    }
    if let Some(rest) = folder
        .strip_prefix("~/")
        .or_else(|| folder.strip_prefix("~\\"))
    {
        return home.join(rest);
    }
    let path = PathBuf::from(folder);
    if path.is_absolute() {
        path
    } else {
        home.join(path)
    }
}

/// Holds one of the [`RUNS_AT_ONCE`] places while a prompt runs.
struct RunSlot<'a>(&'a AtomicUsize);

impl<'a> RunSlot<'a> {
    fn take(running: &'a AtomicUsize, at_most: usize) -> Option<Self> {
        let mut now = running.load(Ordering::SeqCst);
        loop {
            if now >= at_most {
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

/// Marks a conversation as answering a prompt from here until dropped, so a
/// second prompt can't run in it at the same time.
struct Busy<'a> {
    busy: &'a Mutex<Vec<String>>,
    session: String,
}

impl<'a> Busy<'a> {
    fn take(busy: &'a Mutex<Vec<String>>, session: &str) -> Option<Self> {
        let mut list = lock(busy);
        if list.iter().any(|s| s == session) {
            return None;
        }
        list.push(session.to_string());
        Some(Self {
            busy,
            session: session.to_string(),
        })
    }
}

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        lock(self.busy).retain(|s| *s != self.session);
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

// ------------------------------------------------------------ running a program

pub(crate) fn home() -> Option<PathBuf> {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from)
}

/// Started at login, the app may have a bare path, and the assistant's
/// commands need the usual places to find programs, its own folder included
/// (where node is, for one installed with a Node version manager).
fn fuller_path(program: &Path) -> Option<std::ffi::OsString> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    let mut more = Vec::new();
    if !cfg!(windows) {
        more.extend(["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"].map(PathBuf::from));
        if let Some(home) = home() {
            more.push(home.join(".local/bin"));
            more.push(home.join(".cargo/bin"));
        }
    }
    more.extend(program.parent().map(Path::to_path_buf));
    for dir in more {
        if !dir.as_os_str().is_empty() && !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    std::env::join_paths(dirs).ok()
}

/// Where `nice` is, to start the assistant at low priority.
#[cfg(unix)]
fn nice() -> Option<&'static Path> {
    [
        "/usr/bin/nice",
        "/bin/nice",
        "/run/current-system/sw/bin/nice",
    ]
    .into_iter()
    .map(Path::new)
    .find(|p| p.is_file())
}

/// The most kept of what the assistant prints; past it is dropped.
const LONGEST_OUTPUT: usize = 64 * 1024 * 1024;
/// How long output may keep coming once the assistant has ended, from
/// something it started that still holds its output open.
const OUTPUT_AFTER_END: Duration = Duration::from_secs(5);

/// Reads a pipe to its end on a thread of its own, into a buffer that can be
/// taken at any time.
/// Once the answer is taken, anything still coming is dropped, and the reader
/// stops at the next read.
fn read_in_background(pipe: Option<impl Read + Send + 'static>) -> Arc<Mutex<(Vec<u8>, bool)>> {
    let read = Arc::new(Mutex::new((Vec::new(), pipe.is_none())));
    if let Some(mut pipe) = pipe {
        let into = Arc::clone(&read);
        std::thread::spawn(move || {
            let mut chunk = [0u8; 64 * 1024];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut read = lock(&into);
                        // Taken: nobody wants the rest.
                        if read.1 {
                            return;
                        }
                        if read.0.len() + n <= LONGEST_OUTPUT {
                            read.0.extend_from_slice(&chunk[..n]);
                        }
                    }
                }
            }
            lock(&into).1 = true;
        });
    }
    read
}

fn take_text(read: &Mutex<(Vec<u8>, bool)>) -> String {
    let mut read = lock(read);
    read.1 = true;
    String::from_utf8_lossy(&std::mem::take(&mut read.0)).into_owned()
}

/// Runs the assistant in `folder` with the prompt on standard input, at low
/// priority, and gives back how it went. It is stopped after an hour, or when
/// DeskMesh quits, with everything it started.
fn run_program(
    program: &Path,
    args: &[String],
    folder: &Path,
    prompt: &str,
) -> Result<Ran, String> {
    #[cfg(unix)]
    let mut command = match nice() {
        // Below everything the person is doing, sharing included. Whatever
        // it starts inherits this. nice becomes the program, keeping its id.
        Some(nice) => {
            let mut command = Command::new(nice);
            command.args(["-n", "10"]).arg(program);
            command
        }
        None => Command::new(program),
    };
    #[cfg(not(unix))]
    let mut command = Command::new(program);
    command.args(args).current_dir(folder);
    if let Some(path) = fuller_path(program) {
        command.env("PATH", path);
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Its own process group, so stopping it stops what it started too.
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // No console window popping up on the computer running it, and below
        // everything the person is doing. Whatever it starts inherits both.
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
        command.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
    }
    let mut child = command
        .spawn()
        .map_err(|e| format!("couldn't start {}: {e}", program.display()))?;
    // The prompt goes in on its own, so no length or quoting limit applies.
    if let Some(mut stdin) = child.stdin.take() {
        let prompt = prompt.to_string();
        std::thread::spawn(move || {
            let _ = stdin.write_all(prompt.as_bytes());
        });
    }
    let out = read_in_background(child.stdout.take());
    let err = read_in_background(child.stderr.take());
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if started.elapsed() > RUN_FOR_AT_MOST || QUITTING.load(Ordering::SeqCst) => {
                stop_tree(&mut child);
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(200)),
            Err(_) => {
                stop_tree(&mut child);
                break None;
            }
        }
    };
    // Something it started, a tool server say, may still hold its output
    // open. Its answer is all there by now; that doesn't hold this up.
    let ended = Instant::now();
    while !(lock(&out).1 && lock(&err).1) {
        if ended.elapsed() > OUTPUT_AFTER_END {
            #[cfg(unix)]
            stop_group(child.id());
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let (stdout, stderr) = (take_text(&out), take_text(&err));
    let Some(status) = status else {
        return Err(if QUITTING.load(Ordering::SeqCst) {
            "DeskMesh on that computer was quit while it was answering.".into()
        } else {
            "it ran for an hour without finishing, so it was stopped.".into()
        });
    };
    Ok(Ran {
        stdout,
        stderr,
        success: status.success(),
    })
}

/// Starts the assistant once, as a prompt would, and gives its version.
pub fn check_starts(program: &Path) -> Result<String, String> {
    let program = locate(program);
    let mut child = Command::new(&program)
        .arg("--version")
        .env("PATH", fuller_path(&program).unwrap_or_default())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let out = read_in_background(child.stdout.take());
    let err = read_in_background(child.stderr.take());
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < Duration::from_secs(20) => {
                std::thread::sleep(Duration::from_millis(100));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("it didn't answer within 20 seconds".into());
            }
        }
    };
    std::thread::sleep(Duration::from_millis(100));
    if status.success() {
        Ok(take_text(&out).trim().to_string())
    } else {
        Err(take_text(&err).trim().to_string())
    }
}

/// Stops what is left of a process group whose leader ended. Its id can't be
/// given to another process while anything in the group is alive.
#[cfg(unix)]
fn stop_group(pid: u32) {
    signal_group(pid, libc::SIGKILL);
}

/// Sends a signal to one process group, by the system call itself. The
/// `kill` command reads `-<group>` differently from one system to another,
/// and on Linux it took down every process of the user.
#[cfg(unix)]
fn signal_group(group: u32, signal: libc::c_int) {
    // 0 and 1 would mean this process's own group and every process: never.
    let Ok(group) = libc::pid_t::try_from(group) else {
        return;
    };
    if group <= 1 {
        return;
    }
    // SAFETY: killpg only sends a signal; the group is a positive number above 1.
    unsafe {
        libc::killpg(group, signal);
    }
}

/// Stops the assistant and whatever it started.
fn stop_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        // It leads its own process group, started so above.
        signal_group(child.id(), libc::SIGTERM);
        std::thread::sleep(Duration::from_millis(500));
        signal_group(child.id(), libc::SIGKILL);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let pid = child.id().to_string();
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

pub(crate) fn cut(text: &str, at_most: usize) -> String {
    if text.len() <= at_most {
        return text.to_string();
    }
    let mut end = at_most;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n[… cut: {} more bytes]", &text[..end], text.len() - end)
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
            let hub = start_with(
                node,
                root.join("bridge"),
                Arc::new(claude::Claude::in_dir(root.join("claude-home"))),
            );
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
            "#!/bin/sh\nprompt=$(cat)\nnice=$(ps -o nice= -p $$ | tr -d ' ')\necho \"{\\\"type\\\":\\\"result\\\",\\\"is_error\\\":false,\\\"result\\\":\\\"got: $prompt in $(basename \"$PWD\") nice $nice args $*\\\",\\\"session_id\\\":\\\"s-42\\\"}\"\n",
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
        *lock(&b.test_settings) = AgentSettings {
            enabled: true,
            folder: Some(work.display().to_string()),
            claude: Some(fake_claude(&root).display().to_string()),
        };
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
        let own = Command::new("ps")
            .args(["-o", "nice=", "-p", &std::process::id().to_string()])
            .output()
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .trim()
                    .parse::<i32>()
                    .unwrap_or(0)
            })
            .unwrap_or(0);
        let expected = (own + 10).min(19);
        assert!(
            text.contains(&format!("nice {expected} ")),
            "runs 10 lower than DeskMesh, {expected}: {answer}"
        );
        assert_eq!(answer["session"], "s-42");

        // Going on with a conversation needs it to be there, and runs in its folder.
        let gone = a
            .bridge_request(&json!({"op": "ask", "computer": runner, "prompt": "more", "mode": "continue", "session": "s-42"}))
            .await;
        assert!(
            gone["error"]
                .as_str()
                .unwrap_or("")
                .contains("no Claude Code conversation"),
            "{gone}"
        );
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).expect("dir");
        let project = root.join("claude-home/projects/-elsewhere");
        std::fs::create_dir_all(&project).expect("dir");
        std::fs::write(
            project.join("s-42.jsonl"),
            format!(
                "{}\n",
                json!({"type": "user", "cwd": elsewhere, "message": {"content": "hi"}})
            ),
        )
        .expect("write");
        // Just written, as by someone at it in a window: only a copy is safe.
        let open = a
            .bridge_request(&json!({"op": "ask", "computer": runner, "prompt": "more", "mode": "continue", "session": "s-42"}))
            .await;
        assert!(
            open["error"]
                .as_str()
                .unwrap_or("")
                .contains("open in a window"),
            "{open}"
        );
        std::fs::File::options()
            .write(true)
            .open(project.join("s-42.jsonl"))
            .and_then(|f| f.set_modified(SystemTime::now() - Duration::from_secs(600)))
            .expect("age it");
        let on = a
            .bridge_request(&json!({"op": "ask", "computer": runner, "prompt": "more", "mode": "continue", "session": "s-42"}))
            .await;
        let text = on["answer"].as_str().unwrap_or_default();
        assert!(text.contains("got: more in elsewhere"), "{on}");
        assert!(text.contains("--resume=s-42"), "{on}");
        // Going on again straight after is fine: the last change was ours.
        let again = a
            .bridge_request(&json!({"op": "ask", "computer": runner, "prompt": "again", "mode": "continue", "session": "s-42"}))
            .await;
        assert!(
            again["answer"]
                .as_str()
                .unwrap_or("")
                .contains("got: again"),
            "{again}"
        );
        // Then someone writes to it in a window.
        std::thread::sleep(Duration::from_millis(20));
        std::fs::File::options()
            .write(true)
            .open(project.join("s-42.jsonl"))
            .and_then(|f| f.set_modified(SystemTime::now()))
            .expect("touch");
        let busy = a
            .bridge_request(&json!({"op": "ask", "computer": runner, "prompt": "more", "mode": "continue", "session": "s-42"}))
            .await;
        assert!(
            busy["error"]
                .as_str()
                .unwrap_or("")
                .contains("open in a window"),
            "{busy}"
        );
        let listed = a
            .bridge_request(&json!({"op": "sessions", "computer": runner}))
            .await;
        assert_eq!(listed["sessions"][0]["session"], "s-42", "{listed}");
        let nowhere = a
            .bridge_request(&json!({"op": "ask", "computer": runner, "prompt": "x", "folder": root.join("nowhere")}))
            .await;
        assert!(
            nowhere["error"]
                .as_str()
                .unwrap_or("")
                .contains("no folder"),
            "{nowhere}"
        );
        // A blank folder is no folder: the one set there.
        let blank = a
            .bridge_request(&json!({"op": "ask", "computer": runner, "prompt": "x", "folder": " "}))
            .await;
        assert!(
            blank["answer"].as_str().unwrap_or("").contains("in work"),
            "{blank}"
        );

        let more = a
            .bridge_request(&json!({"op": "ask", "computer": runner, "prompt": "more", "mode": "copy", "session": "s-42"}))
            .await;
        let text = more["answer"].as_str().unwrap_or_default();
        assert!(text.contains("got: more in elsewhere"), "{more}");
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
        *lock(&b.test_settings) = AgentSettings {
            enabled: true,
            folder: None,
            claude: Some(slow.display().to_string()),
        };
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

    /// Real Claude Code, here only: a new conversation, going on with it, and a
    /// copy of it. Run by hand: cargo test -p deskmesh-app real_claude -- --ignored
    #[tokio::test]
    #[ignore]
    async fn real_claude_starts_goes_on_and_copies() {
        let root = temp("real");
        let work = root.join("work");
        std::fs::create_dir_all(&work).expect("dir");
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
            let hub = start_with(
                node,
                root.join("bridge"),
                Arc::new(claude::Claude::default()),
            );
            let feed = Arc::clone(&hub);
            tokio::spawn(async move {
                while let Some(event) = events.recv().await {
                    let _ = feed.on_event(event);
                }
            });
            hub
        };
        let (a, b) = (start("Asker"), start("Runner"));
        for (hub, other) in [(&a, &b), (&b, &a)] {
            hub.node.add_trusted(Peer {
                id: other.node.id(),
                name: "other".into(),
                os: "test".into(),
                addresses: vec![std::net::SocketAddr::from((
                    [127, 0, 0, 1],
                    other.node.local_addr().expect("addr").port(),
                ))],
                paired_at: 0,
                permissions: PeerPermissions::default(),
            });
        }
        while !a.node.is_connected(&b.node.id()) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        *lock(&b.test_settings) = AgentSettings {
            enabled: true,
            folder: Some(work.display().to_string()),
            claude: None,
        };
        let ask = |body: Value| {
            let a = Arc::clone(&a);
            async move { a.bridge_request(&body).await }
        };
        let first = ask(json!({"op": "ask", "computer": "Runner", "prompt": "Remember the word kumquat. Reply with exactly: ok", "wait_seconds": 300})).await;
        println!("new: {first}");
        let session = first["session"].as_str().expect("a session").to_string();
        let on = ask(json!({"op": "ask", "computer": "Runner", "mode": "continue", "session": session, "prompt": "Which word did I ask you to remember? Reply with only that word.", "wait_seconds": 300})).await;
        println!("continue: {on}");
        assert!(
            on["answer"]
                .as_str()
                .unwrap_or("")
                .to_lowercase()
                .contains("kumquat"),
            "{on}"
        );
        let copy = ask(json!({"op": "ask", "computer": "Runner", "mode": "copy", "session": session, "prompt": "Which word did I ask you to remember? Reply with only that word.", "wait_seconds": 300})).await;
        println!("copy: {copy}");
        assert!(
            copy["answer"]
                .as_str()
                .unwrap_or("")
                .to_lowercase()
                .contains("kumquat"),
            "{copy}"
        );
        assert_ne!(
            copy["session"], first["session"],
            "a copy is a conversation of its own"
        );
        // The original goes on straight after a copy of it was used.
        let back = ask(json!({"op": "ask", "computer": "Runner", "mode": "continue", "session": session, "prompt": "Reply with exactly: still here", "wait_seconds": 300})).await;
        println!("continue after copy: {back}");
        assert!(
            back["answer"]
                .as_str()
                .unwrap_or("")
                .to_lowercase()
                .contains("still here"),
            "{back}"
        );
        let listed = ask(json!({"op": "sessions", "computer": "Runner"})).await;
        assert!(
            listed["sessions"].as_array().is_some_and(|l| !l.is_empty()),
            "{listed}"
        );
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

    /// Something the assistant started, a tool server say, still holds its
    /// output open after it ended: the answer comes anyway, and that is stopped.
    #[cfg(unix)]
    #[test]
    fn a_leftover_helper_holds_nothing_up() {
        use std::os::unix::fs::PermissionsExt;
        let root = temp("leftover");
        let script = root.join("claude");
        std::fs::write(
            &script,
            "#!/bin/sh\ncat >/dev/null\nsleep 300 &\necho \"$!\" > leftover.pid\necho '{\"result\":\"done\",\"session_id\":\"s\"}'\n",
        )
        .expect("write");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("mode");
        let started = Instant::now();
        let ran = run_program(&script, &[], &root, "x").expect("ran");
        assert!(ran.stdout.contains("done"), "{}", ran.stdout);
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "{:?}",
            started.elapsed()
        );
        let pid = std::fs::read_to_string(root.join("leftover.pid")).expect("pid");
        std::thread::sleep(Duration::from_millis(300));
        let pid: libc::pid_t = pid.trim().parse().expect("a pid");
        // SAFETY: signal 0 only asks whether the process is there.
        let alive = unsafe { libc::kill(pid, 0) } == 0;
        assert!(!alive, "the helper was stopped");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn a_program_named_bare_is_found_on_the_path() {
        assert!(locate(Path::new("sh")).is_absolute());
        assert_eq!(locate(Path::new("/bin/sh")), PathBuf::from("/bin/sh"));
        assert!(
            check_starts(Path::new("false")).is_err(),
            "false never starts well"
        );
    }

    #[test]
    fn folders_are_counted_from_home() {
        let home = home().expect("home");
        assert_eq!(resolve_folder("~"), home);
        assert_eq!(resolve_folder(" ~/work "), home.join("work"));
        assert_eq!(resolve_folder("work/app"), home.join("work/app"));
        let full = std::env::temp_dir();
        assert_eq!(resolve_folder(&full.display().to_string()), full);
    }

    #[test]
    fn job_numbers_survive_javascript() {
        assert!(seed() < (1u64 << 53));
    }

    #[test]
    fn long_answers_are_cut_on_a_character() {
        let text = "é".repeat(10);
        let cut = cut(&text, 5);
        assert!(cut.starts_with("éé"), "{cut}");
        assert!(cut.contains("more bytes"));
    }
}
