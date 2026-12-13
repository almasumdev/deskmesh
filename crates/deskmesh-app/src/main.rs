use std::error::Error;
use std::process::ExitCode;

mod aspect;
mod cliptest;
mod gui;
mod kvmtest;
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
  -V, --version          Print version information
  -h, --help             Print this help";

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
