//! Whether macOS is stopping this process from reaching the local network.

/// `Some(true)` if macOS blocks this process from sending to the local network,
/// `Some(false)` if it doesn't, `None` if that can't be told.
///
/// macOS can give the Local Network permission to another copy of the app. Every
/// send from this process then fails with "no route to host", and only a new
/// process works again. The probe sends one byte to the router, which is
/// harmless: nothing listens on the discard port, and nothing answers.
pub fn local_network_blocked() -> Option<bool> {
    #[cfg(target_os = "macos")]
    {
        probe()
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

#[cfg(target_os = "macos")]
fn probe() -> Option<bool> {
    let output = std::process::Command::new("/sbin/route")
        .args(["-n", "get", "default"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let gateway = parse_gateway(&String::from_utf8_lossy(&output.stdout))?;
    // Only a router on the local network is behind the permission.
    if !(gateway.is_private() || gateway.is_link_local()) {
        return None;
    }
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    match socket.send_to(&[0], (gateway, 9)) {
        Ok(_) => Some(false),
        Err(e) if e.raw_os_error() == Some(libc::EHOSTUNREACH) => Some(true),
        Err(_) => None,
    }
}

/// The IPv4 default gateway in the output of `route -n get default`.
#[cfg(target_os = "macos")]
fn parse_gateway(output: &str) -> Option<std::net::Ipv4Addr> {
    output
        .lines()
        .find_map(|line| line.trim().strip_prefix("gateway:"))
        .and_then(|rest| rest.trim().parse().ok())
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn finds_the_gateway() {
        let output = "   route to: default\ndestination: default\n       mask: default\n    gateway: 192.168.1.1\n  interface: en0\n";
        assert_eq!(
            parse_gateway(output),
            Some(std::net::Ipv4Addr::new(192, 168, 1, 1))
        );
    }

    #[test]
    fn no_gateway_line_gives_none() {
        let output = "route to: default\ndestination: default\n  interface: en0\n";
        assert_eq!(parse_gateway(output), None);
        assert_eq!(parse_gateway(""), None);
    }

    #[test]
    fn ipv6_and_garbage_give_none() {
        assert_eq!(parse_gateway("    gateway: fe80::1%en0\n"), None);
        assert_eq!(parse_gateway("    gateway: link#14\n"), None);
        assert_eq!(parse_gateway("gateway:\n"), None);
    }

    /// Only prints what this Mac says. Run it by hand.
    #[test]
    #[ignore = "uses the real network"]
    fn live_probe() {
        println!("local_network_blocked: {:?}", local_network_blocked());
    }
}
