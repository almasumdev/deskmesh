//! Typing into Claude Code chats open in windows here, the way one Claude
//! Code chat messages another on the same computer.
//!
//! Claude Code lists each open chat in `sessions/<pid>.json` in its folder:
//! its name, conversation, folder and the local socket (a named pipe on
//! Windows) its inbox listens on. A message is one JSON line there, after a
//! line with the inbox's key from the file beside the entry (Windows needs
//! it; elsewhere it is taken when given). The chat shows it as a message from
//! another Claude and answers it like a prompt; the answer is read from the
//! chat's own transcript. Nothing goes through the internet.

use std::cmp::Reverse;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use deskmesh_proto::{AgentChat, AgentOutcome};
use serde_json::{Value, json};

use super::Claude;
use crate::agent::{LONGEST_ANSWER, cut, is_session_id, quitting};

/// How long a chat's transcript stays still after its answer before the
/// answer counts as whole.
const QUIET_FOR: Duration = Duration::from_secs(3);
/// How often the transcript is looked at while waiting.
const LOOK_EVERY: Duration = Duration::from_millis(500);
/// How much of a transcript is read in one look.
const READ_AT_MOST: u64 = 16 * 1024 * 1024;
/// How long an idle chat has to show the prompt arrived before it counts as
/// not taken: refused, or held for its person to allow.
const TAKEN_WITHIN: Duration = Duration::from_secs(120);

/// A chat open here now.
#[derive(Debug)]
pub(super) struct OpenChat {
    pid: u32,
    session: String,
    name: String,
    folder: String,
    busy: bool,
    socket: PathBuf,
    /// The file with its inbox's key.
    key: Option<PathBuf>,
    /// When its state last changed, for the newest first.
    updated: u64,
}

impl OpenChat {
    pub(super) fn listed(&self) -> AgentChat {
        AgentChat {
            session: self.session.clone(),
            name: self.name.clone(),
            folder: self.folder.clone(),
            busy: self.busy,
        }
    }
}

impl Claude {
    /// The chats open here now, newest first.
    pub(super) fn open(&self) -> Vec<OpenChat> {
        let Some(sessions) = self.dir().map(|d| d.join("sessions")) else {
            return Vec::new();
        };
        let Ok(entries) = std::fs::read_dir(&sessions) else {
            return Vec::new();
        };
        let mut found: Vec<OpenChat> = entries
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                if path.extension().is_none_or(|e| e != "json") {
                    return None;
                }
                let pid: u32 = path.file_stem()?.to_str()?.parse().ok()?;
                // Entries are small; a big one isn't one.
                let mut text = String::new();
                std::fs::File::open(&path)
                    .ok()?
                    .take(1024 * 1024)
                    .read_to_string(&mut text)
                    .ok()?;
                let entry: Value = serde_json::from_str(&text).ok()?;
                let chat = read_entry(pid, &entry, &sessions)?;
                // Entries of chats that ended can stay behind.
                alive(pid).then_some(chat)
            })
            .collect();
        found.sort_by_key(|c| Reverse(c.updated));
        found
    }

    /// The conversation id of the open chat `wanted`, its id or name.
    pub(super) fn resolve(&self, wanted: &str) -> Result<String, String> {
        pick(&self.open(), wanted).map(|c| c.session.clone())
    }

    /// Whether the chat with process `pid` says it is answering something.
    fn busy_now(&self, pid: u32) -> bool {
        self.dir()
            .and_then(|d| {
                std::fs::read_to_string(d.join("sessions").join(format!("{pid}.json"))).ok()
            })
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .is_some_and(|entry| entry["status"].as_str() == Some("busy"))
    }

    /// Types `prompt` into the open chat `wanted`, its id or name, and waits
    /// until `until` for its answer.
    pub(super) fn tell(&self, wanted: &str, prompt: &str, until: Instant) -> AgentOutcome {
        let refuse = |reason: String| AgentOutcome::Refused { reason };
        let chats = self.open();
        let chat = match pick(&chats, wanted) {
            Ok(chat) => chat,
            Err(why) => return refuse(why),
        };
        // Where its transcript ends now: the answer comes after.
        let transcript = self.session_file(&chat.session);
        let from = transcript
            .as_ref()
            .and_then(|f| f.metadata().ok())
            .map_or(0, |m| m.len());
        if let Err(e) = deliver_within(chat, prompt, DELIVER_WITHIN) {
            return refuse(format!(
                "Couldn't reach the chat \"{}\": {e}. It may have just closed.",
                chat.name
            ));
        }
        let mut reading = Transcript {
            file: transcript,
            at: from,
            partial: Vec::new(),
        };
        let mut answer = Answer::new(prompt);
        let sent = Instant::now();
        let mut last_change = Instant::now();
        loop {
            if quitting() {
                return refuse("DeskMesh is quitting.".into());
            }
            if reading.file.is_none() {
                // A chat that has had no prompt yet has no transcript yet.
                reading.file = self.session_file(&chat.session);
            }
            let lines = reading.new_lines();
            if !lines.is_empty() {
                last_change = Instant::now();
            }
            for line in lines {
                answer.take(&line);
            }
            // Done, and either more has begun after it or all went quiet.
            if answer.done && (answer.after || last_change.elapsed() >= QUIET_FOR) {
                return AgentOutcome::Answered {
                    text: cut(&answer.text.join("\n\n"), LONGEST_ANSWER),
                    session: chat.session.clone(),
                    failed: false,
                };
            }
            if !alive(chat.pid) {
                return refuse(format!(
                    "The chat \"{}\" was closed before it answered.",
                    chat.name
                ));
            }
            // A busy chat takes it when it is done with what it is on.
            if !answer.seen && sent.elapsed() >= TAKEN_WITHIN && !self.busy_now(chat.pid) {
                return refuse(format!(
                    "The chat \"{}\" didn't take the prompt. It may be waiting for its person to allow messages from other Claude chats, or refuse them.",
                    chat.name
                ));
            }
            if Instant::now() >= until {
                return refuse(format!(
                    "The chat \"{}\" didn't answer in time. It may be waiting for its person to allow something.",
                    chat.name
                ));
            }
            std::thread::sleep(LOOK_EVERY);
        }
    }
}

/// An open chat from its entry, if it takes messages.
fn read_entry(pid: u32, entry: &Value, sessions: &Path) -> Option<OpenChat> {
    if entry["pid"].as_u64().is_some_and(|p| p != u64::from(pid)) {
        return None;
    }
    // Background helpers are listed too; only chats in windows take prompts.
    if entry["kind"].as_str().is_some_and(|k| k != "interactive") {
        return None;
    }
    let session = entry["sessionId"].as_str().filter(|s| is_session_id(s))?;
    let socket = entry["messagingSocketPath"]
        .as_str()
        .filter(|s| !s.trim().is_empty())?;
    let folder = entry["cwd"].as_str().unwrap_or_default().to_string();
    let name = entry["name"]
        .as_str()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_string)
        .or_else(|| {
            Path::new(&folder)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| session.to_string());
    let starts = format!("{pid}.");
    // An ended chat's key can stay behind under a reused number: the newest.
    let key = std::fs::read_dir(sessions).ok().and_then(|entries| {
        entries
            .flatten()
            .filter(|e| {
                let p = e.path();
                p.extension().is_some_and(|e| e == "key")
                    && p.file_name()
                        .is_some_and(|n| n.to_string_lossy().starts_with(&starts))
            })
            .max_by_key(|e| e.metadata().and_then(|m| m.modified()).ok())
            .map(|e| e.path())
    });
    Some(OpenChat {
        pid,
        session: session.to_string(),
        name,
        folder,
        busy: entry["status"].as_str() == Some("busy"),
        socket: PathBuf::from(socket),
        key,
        updated: entry["statusUpdatedAt"]
            .as_u64()
            .or_else(|| entry["startedAt"].as_u64())
            .unwrap_or(0),
    })
}

/// The chat called `wanted`: its id, its name, or the start of either.
fn pick<'a>(chats: &'a [OpenChat], wanted: &str) -> Result<&'a OpenChat, String> {
    if chats.is_empty() {
        return Err(
            "No Claude Code chat is open on this computer, or its Claude Code is older than 2.1.224 and needs updating."
                .into(),
        );
    }
    let wanted = wanted.trim().to_lowercase();
    let names = || {
        chats
            .iter()
            .map(|c| format!("\"{}\"", c.name))
            .collect::<Vec<_>>()
            .join(", ")
    };
    if wanted.is_empty() {
        return Err(format!("Say which chat. Open here: {}", names()));
    }
    let with_ids = || {
        chats
            .iter()
            .map(|c| format!("\"{}\" ({})", c.name, c.session))
            .collect::<Vec<_>>()
            .join(", ")
    };
    if let Some(chat) = chats.iter().find(|c| c.session == wanted) {
        return Ok(chat);
    }
    let named: Vec<&OpenChat> = chats
        .iter()
        .filter(|c| c.name.to_lowercase() == wanted)
        .collect();
    match named.as_slice() {
        [chat] => return Ok(chat),
        [] => {}
        _ => {
            return Err(format!(
                "More than one open chat is called \"{wanted}\"; say which by its id: {}",
                with_ids()
            ));
        }
    }
    let starts: Vec<&OpenChat> = chats
        .iter()
        .filter(|c| c.name.to_lowercase().starts_with(&wanted) || c.session.starts_with(&wanted))
        .collect();
    match starts.as_slice() {
        [chat] => Ok(chat),
        [] => Err(format!(
            "No chat called \"{wanted}\" is open here. Open here: {}",
            names()
        )),
        _ => Err(format!(
            "\"{wanted}\" could be more than one chat: {}",
            with_ids()
        )),
    }
}

/// How long a chat has to take a prompt into its inbox.
const DELIVER_WITHIN: Duration = Duration::from_secs(20);

/// [`deliver`], given up on after `within`: a chat that is open but not
/// reading its inbox must not hold this, or DeskMesh quitting, up for ever.
fn deliver_within(chat: &OpenChat, prompt: &str, within: Duration) -> std::io::Result<()> {
    let (socket, key, prompt) = (chat.socket.clone(), chat.key.clone(), prompt.to_string());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(deliver(&socket, key.as_deref(), &prompt));
    });
    rx.recv_timeout(within).unwrap_or_else(|_| {
        Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "it didn't take the prompt",
        ))
    })
}

/// Puts the prompt in the chat's inbox.
fn deliver(socket: &Path, key: Option<&Path>, prompt: &str) -> std::io::Result<()> {
    let mut lines = String::new();
    // The key is passed on to the chat it belongs to, and nowhere else.
    if let Some(token) = key
        .and_then(|k| std::fs::read_to_string(k).ok())
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
    {
        lines.push_str(&json!({ "type": "auth", "token": token }).to_string());
        lines.push('\n');
    }
    let message = json!({ "type": "user", "message": { "role": "user", "content": prompt } });
    lines.push_str(&message.to_string());
    lines.push('\n');
    send(socket, lines.as_bytes())
}

#[cfg(unix)]
fn send(socket: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut stream = std::os::unix::net::UnixStream::connect(socket)?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    stream.write_all(bytes)?;
    stream.flush()?;
    // A moment for the chat to read it before the connection ends.
    std::thread::sleep(Duration::from_millis(500));
    Ok(())
}

#[cfg(windows)]
fn send(socket: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut pipe = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(socket)?;
    pipe.write_all(bytes)?;
    pipe.flush()?;
    std::thread::sleep(Duration::from_millis(500));
    Ok(())
}

#[cfg(unix)]
fn alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid <= 1 {
        return false;
    }
    // SAFETY: signal 0 sends nothing; it only asks whether the process is there.
    let there = unsafe { libc::kill(pid, 0) } == 0;
    there || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(windows)]
fn alive(pid: u32) -> bool {
    use windows::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    // SAFETY: the handle is used only while open, and closed here.
    unsafe {
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let mut code = 0u32;
        let read = GetExitCodeProcess(process, &mut code).is_ok();
        let _ = CloseHandle(process);
        read && code == STILL_ACTIVE.0 as u32
    }
}

/// A transcript read as it grows.
struct Transcript {
    file: Option<PathBuf>,
    at: u64,
    /// The start of a line not yet written in full.
    partial: Vec<u8>,
}

impl Transcript {
    fn new_lines(&mut self) -> Vec<Value> {
        let Some(path) = &self.file else {
            return Vec::new();
        };
        let Ok(mut file) = std::fs::File::open(path) else {
            return Vec::new();
        };
        if file.seek(SeekFrom::Start(self.at)).is_err() {
            return Vec::new();
        }
        let mut bytes = Vec::new();
        if file.take(READ_AT_MOST).read_to_end(&mut bytes).is_err() {
            return Vec::new();
        }
        self.at += bytes.len() as u64;
        self.partial.extend_from_slice(&bytes);
        let Some(end) = self.partial.iter().rposition(|b| *b == b'\n') else {
            return Vec::new();
        };
        let whole: Vec<u8> = self.partial.drain(..=end).collect();
        whole
            .split(|b| *b == b'\n')
            .filter_map(|line| serde_json::from_slice(line).ok())
            .collect()
    }
}

/// The chat's answer, from its transcript lines after the prompt went in.
struct Answer {
    /// The start of the prompt, to know it by.
    prompt: String,
    seen: bool,
    text: Vec<String>,
    done: bool,
    /// Something began after the answer was done: it is whole.
    after: bool,
    /// The message the text so far is from; one message can take several lines.
    message: Option<String>,
}

impl Answer {
    fn new(prompt: &str) -> Self {
        Self {
            prompt: prompt.trim().chars().take(200).collect(),
            seen: false,
            text: Vec::new(),
            done: false,
            after: false,
            message: None,
        }
    }

    fn take(&mut self, line: &Value) {
        let message = &line["message"];
        if self.after {
            return;
        }
        match line["type"].as_str() {
            Some("user") if !self.seen => {
                self.seen = text_of(&message["content"]).contains(&self.prompt);
            }
            // A busy chat lists it as queued and takes it after its turn.
            Some("attachment") if !self.seen => {
                let queued = &line["attachment"];
                self.seen = queued["type"] == "queued_command"
                    && text_of(&queued["prompt"]).contains(&self.prompt);
            }
            Some("user") if self.done => self.after = true,
            // A tool's result: what it says next counts.
            Some("user") if is_tool_result(&message["content"]) => {
                self.text.clear();
                self.done = false;
            }
            Some("assistant") if self.done && message["id"].as_str() != self.message.as_deref() => {
                self.after = true;
            }
            Some("assistant") if self.seen => {
                self.message = message["id"].as_str().map(str::to_string);
                let blocks = message["content"].as_array().cloned().unwrap_or_default();
                if blocks.iter().any(|b| b["type"] == "tool_use") {
                    self.text.clear();
                    self.done = false;
                    return;
                }
                self.text.extend(
                    blocks
                        .iter()
                        .filter(|b| b["type"] == "text")
                        .filter_map(|b| b["text"].as_str())
                        .map(str::trim)
                        .filter(|t| !t.is_empty())
                        .map(str::to_string),
                );
                self.done = message["stop_reason"] == "end_turn" && !self.text.is_empty();
            }
            _ => {}
        }
    }
}

fn is_tool_result(content: &Value) -> bool {
    content
        .as_array()
        .is_some_and(|blocks| blocks.iter().any(|b| b["type"] == "tool_result"))
}

/// The words of a message, given as text or as blocks.
fn text_of(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::BufRead;

    fn temp(name: &str) -> PathBuf {
        // Short: a socket path can't be long.
        let dir = std::env::temp_dir().join(format!("dm-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    const ID: &str = "11111111-2222-3333-4444-555555555555";

    /// A pretend open chat: listed, with an inbox that answers each message
    /// in its transcript the way Claude Code does.
    fn pretend_chat(root: &Path, name: &str) -> std::thread::JoinHandle<Vec<String>> {
        let sessions = root.join("sessions");
        let project = root.join("projects").join("-work");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        let socket = root.join("in.sock");
        let pid = std::process::id();
        let entry = json!({
            "pid": pid, "sessionId": ID, "cwd": "/work", "kind": "interactive",
            "name": name, "status": "idle", "messagingSocketPath": socket,
        });
        std::fs::write(sessions.join(format!("{pid}.json")), entry.to_string()).unwrap();
        std::fs::write(sessions.join(format!("{pid}.abc.key")), "secret\n").unwrap();
        // Ended chats stay listed; this one's process is gone.
        let mut ended = std::process::Command::new("true").spawn().unwrap();
        ended.wait().unwrap();
        let gone_pid = ended.id();
        let gone = json!({
            "pid": gone_pid, "sessionId": ID, "kind": "interactive", "name": "gone",
            "messagingSocketPath": root.join("gone.sock"),
        });
        std::fs::write(sessions.join(format!("{gone_pid}.json")), gone.to_string()).unwrap();
        let transcript = project.join(format!("{ID}.jsonl"));
        std::fs::write(
            &transcript,
            "{\"type\":\"user\",\"message\":{\"content\":\"old\"}}\n",
        )
        .unwrap();
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let lines: Vec<String> = std::io::BufReader::new(stream)
                .lines()
                .map_while(Result::ok)
                .collect();
            let message: Value = serde_json::from_str(lines.last().unwrap()).unwrap();
            let prompt = message["message"]["content"].as_str().unwrap().to_string();
            let mut out = std::fs::OpenOptions::new()
                .append(true)
                .open(&transcript)
                .unwrap();
            let wrapped =
                format!("Another Claude session sent a message:\n{prompt}\n\nThis came from…");
            let write = |out: &mut std::fs::File, v: Value| {
                writeln!(out, "{v}").unwrap();
            };
            write(
                &mut out,
                json!({"type": "user", "message": {"role": "user", "content": wrapped}}),
            );
            write(
                &mut out,
                json!({"type": "assistant", "message": {"stop_reason": "tool_use",
                "content": [{"type": "text", "text": "Looking."}, {"type": "tool_use", "name": "Read"}]}}),
            );
            write(
                &mut out,
                json!({"type": "user", "message": {"content": [{"type": "tool_result"}]}}),
            );
            write(
                &mut out,
                json!({"type": "assistant", "message": {"stop_reason": "end_turn",
                "content": [{"type": "thinking", "thinking": ""}]}}),
            );
            // Half a line first, as a file being written can be read.
            out.write_all(b"{\"type\":\"assistant\",\"message\":{\"stop_reason\":\"end_turn\",")
                .unwrap();
            out.flush().unwrap();
            std::thread::sleep(Duration::from_millis(700));
            out.write_all(b"\"content\":[{\"type\":\"text\",\"text\":\"kiwi\"}]}}\n")
                .unwrap();
            lines
        })
    }

    #[test]
    fn a_prompt_is_typed_into_an_open_chat_and_its_answer_read() {
        let root = temp("open");
        let inbox = pretend_chat(&root, "DeskMesh ROOT");
        let claude = Claude::in_dir(root.clone());

        let open = claude.open();
        assert_eq!(open.len(), 1, "the ended chat isn't listed");
        assert_eq!(open[0].listed().name, "DeskMesh ROOT");

        let until = Instant::now() + Duration::from_secs(30);
        match claude.tell("deskmesh", "Say kiwi.", until) {
            AgentOutcome::Answered {
                text,
                session,
                failed,
            } => {
                assert_eq!(text, "kiwi", "only what it said after its last tool");
                assert_eq!(session, ID);
                assert!(!failed);
            }
            other => panic!("{other:?}"),
        }
        let lines = inbox.join().unwrap();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], r#"{"token":"secret","type":"auth"}"#);
        let _ = std::fs::remove_dir_all(&root);
    }

    fn lines(text: &str) -> Vec<Value> {
        text.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[test]
    fn an_answer_is_read_from_a_busy_chat_and_kept_whole() {
        let mut answer = Answer::new("Say kiwi.");
        for line in lines(concat!(
            r#"{"type":"assistant","message":{"id":"a","stop_reason":"end_turn","content":[{"type":"text","text":"their own work"}]}}"#,
            "\n",
            r#"{"type":"attachment","attachment":{"type":"queued_command","prompt":"Another Claude session sent a message:\nSay kiwi.\n\nThis came"}}"#,
            "\n",
            r#"{"type":"assistant","message":{"id":"b","stop_reason":"tool_use","content":[{"type":"tool_use","name":"Read"}]}}"#,
            "\n",
            r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"x"}]}}"#,
            "\n",
            r#"{"type":"assistant","message":{"id":"c","stop_reason":"end_turn","content":[{"type":"thinking","thinking":""}]}}"#,
            "\n",
            r#"{"type":"assistant","message":{"id":"c","stop_reason":"end_turn","content":[{"type":"text","text":"kiwi"}]}}"#,
            "\n",
            r#"{"type":"assistant","message":{"id":"c","stop_reason":"end_turn","content":[{"type":"text","text":"and lime"}]}}"#,
            "\n",
            r#"{"type":"user","message":{"content":"the person's next prompt"}}"#,
            "\n",
            r#"{"type":"assistant","message":{"id":"d","stop_reason":"end_turn","content":[{"type":"text","text":"not ours"}]}}"#,
            "\n",
        )) {
            answer.take(&line);
        }
        assert!(answer.seen && answer.done && answer.after);
        assert_eq!(answer.text, ["kiwi", "and lime"]);
    }

    #[test]
    fn a_chat_is_named_clearly_or_refused() {
        let root = temp("pick");
        let claude = Claude::in_dir(root.clone());
        match claude.tell("x", "hi", Instant::now()) {
            AgentOutcome::Refused { reason } => {
                assert!(reason.contains("No Claude Code chat is open"))
            }
            other => panic!("{other:?}"),
        }
        let chat = |name: &str, session: &str| OpenChat {
            pid: 1,
            session: session.into(),
            name: name.into(),
            folder: String::new(),
            busy: false,
            socket: PathBuf::new(),
            key: None,
            updated: 0,
        };
        let chats = [
            chat("DeskMesh ROOT", ID),
            chat("DeskMesh Linux", "abcdef00-0000-0000-0000-000000000000"),
        ];
        assert_eq!(pick(&chats, "deskmesh root").unwrap().session, ID);
        assert_eq!(pick(&chats, ID).unwrap().name, "DeskMesh ROOT");
        assert_eq!(pick(&chats, "abcdef").unwrap().name, "DeskMesh Linux");
        assert!(
            pick(&chats, "deskmesh")
                .unwrap_err()
                .contains("more than one")
        );
        assert!(
            pick(&chats, "nope")
                .unwrap_err()
                .contains("\"DeskMesh Linux\"")
        );
        let twins = [
            chat("desk_mesh", ID),
            chat("desk_mesh", "abcdef00-0000-0000-0000-000000000000"),
        ];
        assert!(pick(&twins, "desk_mesh").unwrap_err().contains("by its id"));
        assert_eq!(pick(&twins, ID).unwrap().session, ID);
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// With a real chat open: `DESKMESH_TEST_CHAT=<its id or name> cargo test
/// real_open_chat -- --ignored`.
#[cfg(test)]
mod real {
    use super::*;

    #[test]
    #[ignore = "needs a real Claude Code chat open"]
    fn real_open_chat_answers() {
        let chat = std::env::var("DESKMESH_TEST_CHAT").expect("DESKMESH_TEST_CHAT");
        let claude = Claude::default();
        assert!(
            claude
                .open()
                .iter()
                .any(|c| c.session == chat || c.name == chat)
        );
        let until = Instant::now() + Duration::from_secs(120);
        match claude.tell(
            &chat,
            "DeskMesh open-chat test. Reply with only the word: mango",
            until,
        ) {
            AgentOutcome::Answered { text, .. } => assert!(text.contains("mango"), "{text}"),
            other => panic!("{other:?}"),
        }
    }
}
