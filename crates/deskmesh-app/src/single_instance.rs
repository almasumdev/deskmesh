//! Keeps the app to one copy. Opening it again asks the copy already running
//! to show its window. The two talk over a local connection, whose port is kept
//! in a file in the config folder.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

const REQUEST: &[u8] = b"deskmesh show\n";
/// Tells a running copy apart from some other program that later got the port
/// named in a file left behind by a crash.
const REPLY: &[u8] = b"deskmesh shown\n";
const WAIT: Duration = Duration::from_millis(500);

fn port_file() -> PathBuf {
    deskmesh_net::config_dir().join("instance-port")
}

/// Asks a copy already running to show its window. False if there is none.
pub fn show_running_copy() -> bool {
    show_running_copy_at(&port_file())
}

/// Waits for later copies to ask, and calls `on_show` each time.
pub fn listen(on_show: impl Fn() + Send + 'static) -> std::io::Result<()> {
    listen_at(&port_file(), on_show)
}

/// Stops later copies from finding this one. Needed before this one starts its
/// own replacement, which would otherwise ask this one to show its window and
/// exit, leaving nothing running once this one has quit.
pub fn stop_answering() {
    let _ = std::fs::remove_file(port_file());
}

fn show_running_copy_at(file: &Path) -> bool {
    let Some(port) = std::fs::read_to_string(file)
        .ok()
        .and_then(|text| text.trim().parse::<u16>().ok())
    else {
        return false;
    };
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let Ok(mut stream) = TcpStream::connect_timeout(&address, WAIT) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(WAIT));
    let _ = stream.set_write_timeout(Some(WAIT));
    if stream.write_all(REQUEST).is_err() {
        return false;
    }
    let mut reply = [0; REPLY.len()];
    stream.read_exact(&mut reply).is_ok() && reply == REPLY
}

fn listen_at(file: &Path, on_show: impl Fn() + Send + 'static) -> std::io::Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    if let Some(folder) = file.parent() {
        std::fs::create_dir_all(folder)?;
    }
    std::fs::write(file, listener.local_addr()?.port().to_string())?;
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let _ = stream.set_read_timeout(Some(WAIT));
            let _ = stream.set_write_timeout(Some(WAIT));
            let mut request = [0; REQUEST.len()];
            if stream.read_exact(&mut request).is_ok() && request == REQUEST {
                let _ = stream.write_all(REPLY);
                on_show();
            }
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    fn temp_file(name: &str) -> PathBuf {
        let folder =
            std::env::temp_dir().join(format!("deskmesh-instance-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        folder.join("instance-port")
    }

    #[test]
    fn a_second_copy_reaches_the_first() {
        let file = temp_file("reach");
        let (shown, was_shown) = mpsc::channel();
        listen_at(&file, move || {
            let _ = shown.send(());
        })
        .unwrap();
        assert!(show_running_copy_at(&file));
        was_shown.recv_timeout(Duration::from_secs(2)).unwrap();
    }

    #[test]
    fn a_copy_about_to_restart_is_not_found() {
        let file = temp_file("restart");
        listen_at(&file, || {}).unwrap();
        assert!(show_running_copy_at(&file));
        std::fs::remove_file(&file).unwrap();
        assert!(!show_running_copy_at(&file));
    }

    #[test]
    fn no_file_means_no_running_copy() {
        assert!(!show_running_copy_at(&temp_file("none")));
    }

    #[test]
    fn a_file_left_by_a_crash_is_not_a_running_copy() {
        let file = temp_file("stale");
        let port = {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            listener.local_addr().unwrap().port()
        };
        std::fs::write(&file, port.to_string()).unwrap();
        assert!(!show_running_copy_at(&file));
    }

    #[test]
    fn another_program_on_that_port_is_not_a_running_copy() {
        let file = temp_file("other");
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        std::fs::write(&file, listener.local_addr().unwrap().port().to_string()).unwrap();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut request = [0; REQUEST.len()];
                let _ = stream.read_exact(&mut request);
                let _ = stream.write_all(b"something else!");
            }
        });
        assert!(!show_running_copy_at(&file));
    }
}
