//! `deskmesh mcp`: tools for Claude Code to reach Claude Code on your other
//! computers, over the Model Context Protocol on standard input and output.
//! Add it once with `claude mcp add --scope user deskmesh -- <path to deskmesh> mcp`.
//!
//! It asks the running DeskMesh app, which does the talking; see
//! [`crate::agent`].

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::time::Duration;

use serde_json::{Value, json};

const INSTRUCTIONS: &str = "Tools to work with Claude Code on the user's other computers, through DeskMesh. \
Use computers to see which are connected, claude_sessions to see the conversations on one, open_chats to see the \
chats open in windows on one, and ask_claude to send a prompt and get the answer back (mode open types it into an \
open chat). The other Claude has the same tools, so it can ask back. Write prompts that stand \
on their own: the other Claude sees only what you send, plus its conversation if you continue one.";

/// Versions of the protocol this server speaks; the newest first.
const PROTOCOL_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];

type Out = std::sync::Arc<std::sync::Mutex<std::io::Stdout>>;

fn send(out: &Out, value: &Value) -> std::io::Result<()> {
    let mut out = out
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    write(&mut *out, value)
}

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    let stdin = std::io::stdin();
    let stdout: Out = std::sync::Arc::new(std::sync::Mutex::new(std::io::stdout()));
    let mut calls = Vec::new();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            send(
                &stdout,
                &json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "parse error"}}),
            )?;
            continue;
        };
        // Notifications have no id and get no answer.
        let Some(id) = message.get("id").cloned() else {
            continue;
        };
        // A tool call can wait a long time, so each goes on its own: asks to
        // two computers run side by side, and pings still get answered.
        if message["method"] == "tools/call" {
            let stdout = std::sync::Arc::clone(&stdout);
            calls.retain(|c: &std::thread::JoinHandle<()>| !c.is_finished());
            calls.push(std::thread::spawn(move || {
                let answer =
                    json!({"jsonrpc": "2.0", "id": id, "result": call(&message["params"])});
                let _ = send(&stdout, &answer);
            }));
            continue;
        }
        let asked = message["params"]["protocolVersion"].as_str().unwrap_or("");
        let version = PROTOCOL_VERSIONS
            .iter()
            .find(|v| **v == asked)
            .unwrap_or(&PROTOCOL_VERSIONS[0]);
        let reply = match message["method"].as_str().unwrap_or("") {
            "initialize" => Ok(json!({
                "protocolVersion": version,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "deskmesh", "version": env!("CARGO_PKG_VERSION") },
                "instructions": INSTRUCTIONS,
            })),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tools() })),
            other => Err(json!({"code": -32601, "message": format!("no method {other}")})),
        };
        let answer = match reply {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err(error) => json!({"jsonrpc": "2.0", "id": id, "error": error}),
        };
        send(&stdout, &answer)?;
    }
    // Input ended: answers still on their way go out before leaving.
    for call in calls {
        let _ = call.join();
    }
    Ok(())
}

fn write(out: &mut impl Write, value: &Value) -> std::io::Result<()> {
    let mut text = value.to_string();
    text.push('\n');
    out.write_all(text.as_bytes())?;
    out.flush()
}

fn tools() -> Value {
    json!([
        {
            "name": "computers",
            "description": "List the user's computers paired in DeskMesh: name, system, whether connected now, and whether it takes prompts for Claude Code.",
            "inputSchema": { "type": "object", "properties": {} },
        },
        {
            "name": "claude_sessions",
            "description": "List the newest Claude Code conversations on another computer: id, folder, the start of the first prompt and when it last changed (minutes_ago). Use an id with ask_claude to continue one or work in a copy of it; one changed in the last few minutes may be open in a window, so use copy for it.",
            "inputSchema": {
                "type": "object",
                "properties": { "computer": { "type": "string", "description": "Its name, or the start of it." } },
                "required": ["computer"],
            },
        },
        {
            "name": "open_chats",
            "description": "List the Claude Code chats open in windows on another computer now: name, session id, folder and whether busy. Use a name with ask_claude mode open to type a prompt into that chat live; it shows there as a message from another Claude, and its answer comes back. Needs Claude Code 2.1.224 or newer there.",
            "inputSchema": {
                "type": "object",
                "properties": { "computer": { "type": "string", "description": "Its name, or the start of it." } },
                "required": ["computer"],
            },
        },
        {
            "name": "ask_claude",
            "description": "Send a prompt to Claude Code on another of the user's computers and wait for its answer. It runs there with that folder's own permission settings; anything needing approval is refused, as nobody is there to allow it. mode new starts a conversation (in folder, which must exist there, or the one set on that computer); continue carries on a conversation by session id, in its own folder (one not open in a window); copy works in a copy of a conversation with all its history and leaves the original alone, safe for one open in a window; open types the prompt into a chat open in a window there (session = its name or id, from open_chats), where its person sees it, with that chat's own permission settings, and returns that chat's answer. The answer includes session, to continue the same conversation next time. If it takes longer than wait_seconds, you get a job number for ask_result.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "computer": { "type": "string", "description": "Its name, or the start of it." },
                    "prompt": { "type": "string" },
                    "mode": { "type": "string", "enum": ["new", "continue", "copy", "open"], "default": "new" },
                    "session": { "type": "string", "description": "The conversation, for continue or copy; for open, the open chat's name or id." },
                    "folder": { "type": "string", "description": "For new: the folder on that computer to work in." },
                    "wait_seconds": { "type": "integer", "default": 600, "maximum": 3600 },
                },
                "required": ["computer", "prompt"],
            },
        },
        {
            "name": "ask_result",
            "description": "Wait for the answer to an ask_claude that was still running, by its job number.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "job": { "type": "integer" },
                    "wait_seconds": { "type": "integer", "default": 600, "maximum": 3600 },
                },
                "required": ["job"],
            },
        },
    ])
}

fn call(params: &Value) -> Value {
    let args = &params["arguments"];
    let op = match params["name"].as_str().unwrap_or("") {
        "computers" => "computers",
        "claude_sessions" => "sessions",
        "open_chats" => "chats",
        "ask_claude" => "ask",
        "ask_result" => "result",
        other => return text(format!("No tool called {other}."), true),
    };
    let mut request = if args.is_object() {
        args.clone()
    } else {
        json!({})
    };
    request["op"] = json!(op);
    match ask_app(request) {
        Ok(answer) if answer.get("error").is_some() => text(
            answer["error"].as_str().unwrap_or("failed").to_string(),
            true,
        ),
        Ok(answer) => {
            let failed = answer["failed"].as_bool().unwrap_or(false);
            text(
                serde_json::to_string_pretty(&answer).unwrap_or_default(),
                failed,
            )
        }
        Err(e) => text(e, true),
    }
}

fn text(text: String, is_error: bool) -> Value {
    json!({ "content": [{ "type": "text", "text": text }], "isError": is_error })
}

/// One request to the running app.
fn ask_app(mut request: Value) -> Result<Value, String> {
    let path = deskmesh_net::config_dir().join(crate::agent::BRIDGE_FILE);
    let not_running = "DeskMesh isn't running on this computer. Start it and try again.";
    let bridge: Value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .ok_or(not_running)?;
    let port = bridge["port"].as_u64().ok_or(not_running)? as u16;
    request["key"] = bridge["key"].clone();
    let mut stream =
        TcpStream::connect(("127.0.0.1", port)).map_err(|_| not_running.to_string())?;
    let wait = request["wait_seconds"].as_u64().unwrap_or(600).min(3600);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(wait + 30)));
    let mut line = request.to_string();
    line.push('\n');
    stream
        .write_all(line.as_bytes())
        .map_err(|e| e.to_string())?;
    let mut answer = String::new();
    BufReader::new(stream)
        .read_line(&mut answer)
        .map_err(|e| format!("DeskMesh didn't answer: {e}"))?;
    serde_json::from_str(&answer).map_err(|e| format!("DeskMesh answered oddly: {e}"))
}
