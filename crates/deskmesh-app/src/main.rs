use std::error::Error;
use std::process::ExitCode;

mod agent;
mod aspect;
mod cliptest;
mod gui;
mod kvmtest;
mod mcp;
mod netcmd;
mod nettest;
mod panel;
mod panel_helper;
mod recorder;
mod report;
mod selftest;
mod selftest_net;
mod settings;
mod single_instance;
mod spike;
mod tray;
mod updates;
mod viewers;
mod watch;
mod watchtest;

const USAGE: &str = "\
Usage: deskmesh <COMMAND>

Commands:
  (no command)           Open the DeskMesh app
  selftest [input|net]   Automatic checks with no interaction (both if omitted)
  agent on [FOLDER]      Let your other computers send prompts to Claude Code here
  agent off              Stop taking them
  agent status           Whether it's on, and how to add DeskMesh to Claude Code
  mcp                    Tools for Claude Code (added by: claude mcp add)
  -V, --version          Print version information
  -h, --help             Print this help";

/// `deskmesh agent on|off|status`.
fn agent_command(args: &[&str]) -> Result<(), Box<dyn Error>> {
    let mut settings = agent::AgentSettings::load();
    match args {
        ["on"] => settings.enabled = true,
        ["on", folder] => {
            let folder = std::path::Path::new(folder);
            if !folder.is_dir() {
                return Err(format!("{} isn't a folder", folder.display()).into());
            }
            settings.enabled = true;
            let full = folder.canonicalize()?.display().to_string();
            // Windows gives a \\?\C:\… path, which Claude Code would file
            // conversations under apart from the person's own.
            let full = match full.strip_prefix(r"\\?\") {
                Some(share) if share.starts_with(r"UNC\") => format!(r"\\{}", &share[4..]),
                Some(rest) => rest.to_string(),
                None => full,
            };
            settings.folder = Some(full);
        }
        ["off"] => settings.enabled = false,
        ["status"] => {}
        _ => return Err("use: deskmesh agent on [FOLDER] | off | status".into()),
    }
    if args.first() != Some(&"status") {
        settings.save()?;
    }
    println!(
        "Prompts from your other computers: {}",
        if settings.enabled {
            "taken"
        } else {
            "not taken"
        }
    );
    if let Some(folder) = &settings.folder {
        println!("New conversations start in: {folder}");
    }
    let assistant = agent::assistant();
    let name = assistant.name();
    let set = settings.claude.as_deref().filter(|s| !s.trim().is_empty());
    match assistant.find(set) {
        Some(program) => match agent::check_starts(&program) {
            Ok(version) => println!("{name}: {} ({version})", program.display()),
            Err(why) => println!("{name}: {} doesn't start: {why}", program.display()),
        },
        None => println!(
            "{name}: not found (set {} = \"…\" in {})",
            assistant.program_setting(),
            agent::AgentSettings::path().display()
        ),
    }
    let me = std::env::current_exe()?;
    println!(
        "\nTo give Claude Code on this computer the tools, run once:\n  claude mcp add --scope user deskmesh -- \"{}\" mcp",
        me.display()
    );
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result: Result<(), Box<dyn Error>> = match args.as_slice() {
        ["-V" | "--version"] => {
            println!(
                "deskmesh {} (protocol {}, {})",
                env!("CARGO_PKG_VERSION"),
                deskmesh_proto::PROTOCOL_VERSION,
                deskmesh_platform::os_name()
            );
            Ok(())
        }
        [] => gui::run(false),
        ["--hidden"] => gui::run(true),
        ["ui-snapshot", dir] => gui::snapshot(dir),
        ["watch-test", "net"] => watchtest::run_net(),
        ["watch-test", "windows"] => watchtest::list(),
        ["watch-test", "viewer", dir] => watchtest::run_viewer(dir),
        ["watch-test", dir] => watchtest::run(dir, None, false),
        ["watch-test", dir, "software"] => watchtest::run(dir, None, true),
        ["watch-test", dir, window] => watchtest::run(dir, Some(window), false),
        // The tray panel on a Linux desktop with Wayland, started by the app.
        ["tray-panel"] => panel_helper::run(),
        // Asked by the app in a new process each time, because a running process
        // may not see a permission that was just granted.
        ["permissions-check"] => {
            return if deskmesh_platform::permissions().all_granted() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            };
        }
        ["cursor-guard", pid] => {
            if let Ok(pid) = pid.parse() {
                deskmesh_platform::cursor_guard(pid);
            }
            Ok(())
        }
        ["-h" | "--help"] => {
            println!("{USAGE}\n\n{}\n\n{}", netcmd::USAGE, spike::USAGE);
            Ok(())
        }
        ["mcp"] => mcp::run(),
        ["agent", rest @ ..] => agent_command(rest),
        ["selftest"] => selftest::run().and(selftest_net::run()),
        ["selftest", "input"] => selftest::run(),
        ["selftest", "net"] => selftest_net::run(),
        ["spike", rest @ ..] => spike::run(rest),
        [
            command @ ("id" | "peers" | "discover" | "run" | "pair" | "forget" | "nettest"
            | "kvmtest" | "cliptest"),
            rest @ ..,
        ] => netcmd::run(command, rest),
        [other, ..] => Err(format!("unknown command: {other}\n\n{USAGE}").into()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
