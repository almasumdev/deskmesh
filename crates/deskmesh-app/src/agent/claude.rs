//! Claude Code as the assistant that answers prompts here.

mod open;

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use deskmesh_proto::{AgentChat, AgentOutcome, AgentSession, AgentTarget};
use serde_json::Value;

use super::{Assistant, LONGEST_ANSWER, Ran, cut, home, is_session_id};

/// Claude Code, started with no window as `claude -p`.
#[derive(Default)]
pub struct Claude {
    /// Tests: Claude Code's folder of settings and conversations.
    dir: Option<PathBuf>,
}

impl Claude {
    #[cfg(test)]
    pub fn in_dir(dir: PathBuf) -> Self {
        Self { dir: Some(dir) }
    }

    /// Claude Code's own folder of settings and conversations.
    fn dir(&self) -> Option<PathBuf> {
        self.dir
            .clone()
            .or_else(|| std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from))
            .or_else(|| home().map(|h| h.join(".claude")))
    }

    /// Where a conversation's file is, if it is on this computer.
    fn session_file(&self, session: &str) -> Option<PathBuf> {
        if !is_session_id(session) {
            return None;
        }
        let projects = self.dir()?.join("projects");
        std::fs::read_dir(projects)
            .ok()?
            .flatten()
            .map(|dir| dir.path().join(format!("{session}.jsonl")))
            .find(|path| path.is_file())
    }
}

impl Assistant for Claude {
    fn name(&self) -> &'static str {
        "Claude Code"
    }

    fn program_setting(&self) -> &'static str {
        "claude"
    }

    fn find(&self, set: Option<&str>) -> Option<PathBuf> {
        find_claude(set)
    }

    fn args(&self, target: &AgentTarget) -> Vec<String> {
        let mut args: Vec<String> = [
            "-p",
            "--output-format",
            "json",
            "--permission-prompts",
            "none",
        ]
        .map(String::from)
        .to_vec();
        // `--resume=` keeps the id from ever being read as an option.
        match target {
            AgentTarget::New { .. } | AgentTarget::Open { .. } => {}
            AgentTarget::Continue { session } => args.push(format!("--resume={session}")),
            AgentTarget::Copy { session } => {
                args.push(format!("--resume={session}"));
                args.push("--fork-session".into());
            }
        }
        args
    }

    /// Claude Code before `--permission-prompts` refuses what needs allowing
    /// on its own when run with -p, so it goes without.
    fn retry_args(&self, args: &[String], ran: &Ran) -> Option<Vec<String>> {
        let at = args.iter().position(|a| a == "--permission-prompts")?;
        let unknown = !ran.success
            && ran.stderr.contains("--permission-prompts")
            && (ran.stderr.contains("unknown option") || ran.stderr.contains("Unknown option"));
        if !unknown {
            return None;
        }
        let mut older = args.to_vec();
        older.drain(at..(at + 2).min(older.len()));
        Some(older)
    }

    fn answer(&self, ran: &Ran) -> AgentOutcome {
        answer_from(&ran.stdout, &ran.stderr, ran.success)
    }

    fn sessions(&self, at_most: usize) -> Result<Vec<AgentSession>, String> {
        let projects = self.dir().ok_or("no home folder")?.join("projects");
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
                    && path
                        .file_stem()
                        .is_some_and(|s| is_session_id(&s.to_string_lossy()))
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

    fn session_folder(&self, session: &str) -> Result<PathBuf, String> {
        let Some(file) = self.session_file(session) else {
            return Err(format!(
                "There's no Claude Code conversation {session} on this computer. \
                 claude_sessions lists the ones there are."
            ));
        };
        // Claude Code keeps conversations by the folder they work in, and only
        // finds one again from that folder.
        match cwd_of(&file) {
            Some(folder) if Path::new(&folder).is_dir() => Ok(PathBuf::from(folder)),
            Some(folder) => Err(format!(
                "The folder that conversation works in, {folder}, isn't on this computer any more."
            )),
            None => Err("That conversation doesn't say which folder it works in.".into()),
        }
    }

    fn session_changed(&self, session: &str) -> Option<SystemTime> {
        self.session_file(session)?.metadata().ok()?.modified().ok()
    }

    fn open_chats(&self) -> Result<Vec<AgentChat>, String> {
        Ok(self.open().iter().map(open::OpenChat::listed).collect())
    }

    fn resolve_open(&self, chat: &str) -> Result<String, String> {
        self.resolve(chat)
    }

    fn tell_open(&self, chat: &str, prompt: &str, until: Instant) -> AgentOutcome {
        self.tell(chat, prompt, until)
    }
}

/// The folder a conversation works in, from the first line that says, however
/// far in: a first prompt with a picture can be megabytes long.
fn cwd_of(path: &Path) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    let mut lines = BufReader::new(file.take(256 * 1024 * 1024));
    let mut line = String::new();
    loop {
        line.clear();
        if lines.read_line(&mut line).ok()? == 0 {
            return None;
        }
        // Only lines that mention it are worth reading as JSON.
        if line.contains("\"cwd\"")
            && let Ok(v) = serde_json::from_str::<Value>(&line)
            && let Some(cwd) = v["cwd"].as_str()
        {
            return Some(cwd.to_string());
        }
    }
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
    if !cfg!(windows) {
        for dir in ["/opt/homebrew/bin", "/usr/local/bin"] {
            let candidate = Path::new(dir).join(exe);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    for editor in [".vscode", ".vscode-insiders", ".cursor"] {
        let Ok(entries) = std::fs::read_dir(home.join(editor).join("extensions")) else {
            continue;
        };
        // The newest version, by modification time: names sort 1.0.10 before 1.0.9.
        let newest = entries
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("anthropic.claude-code-")
            })
            .map(|e| e.path().join("resources/native-binary").join(exe))
            .filter(|p| p.is_file())
            .max_by_key(|p| p.metadata().and_then(|m| m.modified()).ok());
        if newest.is_some() {
            return newest;
        }
    }
    None
}

/// Claude Code's JSON result, or why there isn't one.
pub fn answer_from(stdout: &str, stderr: &str, success: bool) -> AgentOutcome {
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
        let why = why.trim();
        return AgentOutcome::Refused {
            reason: if why.is_empty() {
                "Claude Code stopped without an answer.".into()
            } else {
                format!("Claude Code gave no answer: {}", cut(why, 2000))
            },
        };
    };
    // It ends with an error code whenever it failed, whatever the JSON says.
    let failed = result["is_error"].as_bool().unwrap_or(false) || !success;
    let mut text = result["result"].as_str().unwrap_or("").to_string();
    // A failure with no words still says what kind it was.
    if failed
        && text.trim().is_empty()
        && let Some(kind) = result["subtype"].as_str()
    {
        text = format!("Claude Code stopped: {kind}");
    }
    AgentOutcome::Answered {
        text: cut(&text, LONGEST_ANSWER),
        session: result["session_id"].as_str().unwrap_or("").to_string(),
        failed,
    }
}

/// A conversation's folder and the start of its first real prompt, from the
/// first part of its file.
pub fn describe(path: &Path) -> (Option<String>, Option<String>) {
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

    #[test]
    fn reads_a_result() {
        let out = r#"{"type":"result","subtype":"success","is_error":false,"result":"Done.","session_id":"abc"}"#;
        assert_eq!(
            answer_from(out, "", true),
            AgentOutcome::Answered {
                text: "Done.".into(),
                session: "abc".into(),
                failed: false
            }
        );
    }

    #[test]
    fn a_wordless_failure_says_its_kind() {
        let out =
            r#"{"type":"result","subtype":"error_max_turns","is_error":true,"session_id":"abc"}"#;
        match answer_from(out, "", true) {
            AgentOutcome::Answered { text, failed, .. } => {
                assert!(failed);
                assert!(text.contains("error_max_turns"), "{text}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn no_result_says_why() {
        match answer_from("", "Error: not logged in", false) {
            AgentOutcome::Refused { reason } => {
                assert!(reason.contains("not logged in"), "{reason}")
            }
            other => panic!("{other:?}"),
        }
        match answer_from("", "", false) {
            AgentOutcome::Refused { reason } => assert!(reason.contains("without"), "{reason}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_conversation_is_told_by_its_first_real_prompt() {
        let dir = std::env::temp_dir().join(format!("deskmesh-claude-test-{}", std::process::id()));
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

    #[test]
    fn a_conversation_is_found_with_its_folder() {
        let root =
            std::env::temp_dir().join(format!("deskmesh-claude-find-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let work = root.join("work");
        let project = root.join("claude/projects/-work");
        std::fs::create_dir_all(&work).expect("dir");
        std::fs::create_dir_all(&project).expect("dir");
        let line = |cwd: &Path| {
            format!(
                "{}\n",
                serde_json::json!({"type":"user","cwd":cwd,"message":{"content":"hi"}})
            )
        };
        std::fs::write(project.join("s-1.jsonl"), line(&work)).expect("write");
        std::fs::write(project.join("s-2.jsonl"), line(&root.join("gone"))).expect("write");
        let claude = Claude::in_dir(root.join("claude"));
        assert_eq!(claude.session_folder("s-1"), Ok(work.clone()));
        let gone = claude.session_folder("s-2").unwrap_err();
        assert!(gone.contains("isn't on this computer"), "{gone}");
        let none = claude.session_folder("s-3").unwrap_err();
        assert!(none.contains("no Claude Code conversation"), "{none}");
        assert!(claude.session_folder("../s-1").is_err());
        // A first prompt bigger than what is read for a title.
        let big = serde_json::json!({"type":"user","message":{"content":"x".repeat(300 * 1024)}});
        std::fs::write(project.join("s-4.jsonl"), format!("{big}\n{}", line(&work)))
            .expect("write");
        assert_eq!(claude.session_folder("s-4"), Ok(work.clone()));
        assert!(claude.session_changed("s-4").is_some());
        let listed = claude.sessions(10).expect("list");
        assert_eq!(listed.len(), 3);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_older_claude_goes_without_permission_prompts() {
        let claude = Claude::default();
        let args = claude.args(&AgentTarget::Continue {
            session: "s-1".into(),
        });
        let ran = |stderr: &str, success| Ran {
            stdout: String::new(),
            stderr: stderr.into(),
            success,
        };
        let older = claude
            .retry_args(
                &args,
                &ran("error: unknown option '--permission-prompts'", false),
            )
            .expect("retried");
        assert!(
            !older
                .iter()
                .any(|a| a == "--permission-prompts" || a == "none")
        );
        assert!(older.contains(&"--resume=s-1".to_string()));
        assert!(
            claude
                .retry_args(&args, &ran("not logged in", false))
                .is_none()
        );
        assert!(
            claude
                .retry_args(
                    &older,
                    &ran("error: unknown option '--permission-prompts'", false)
                )
                .is_none()
        );
    }

    #[test]
    fn resuming_never_takes_the_id_for_an_option() {
        let args = Claude::default().args(&AgentTarget::Copy {
            session: "s-42".into(),
        });
        assert!(args.contains(&"--resume=s-42".to_string()));
        assert!(args.contains(&"--fork-session".to_string()));
        assert!(args.contains(&"--permission-prompts".to_string()));
    }
}
