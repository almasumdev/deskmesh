//! Opens the DeskMesh app with no console window. `deskmesh.exe` is a console
//! program, so its command-line tools can print to a terminal, and Windows
//! would flash a console if it were started directly. Shortcuts and start at
//! login use this instead.

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::process::{Command, Stdio};

fn main() {
    let Ok(this) = std::env::current_exe() else {
        return;
    };
    let mut app = Command::new(this.with_file_name(if cfg!(windows) {
        "deskmesh.exe"
    } else {
        "deskmesh"
    }));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        app.creation_flags(CREATE_NO_WINDOW);
    }
    app.args(std::env::args_os().skip(1))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let _ = app.spawn();
}
