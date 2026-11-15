//! `deskmesh selftest net`: pairing, connecting and reconnecting between
//! DeskMesh nodes on this computer, with no user interaction.

use std::net::SocketAddr;
use std::path::Path;
use std::time::{Duration, Instant};

use deskmesh_net::{NetError, Node, NodeConfig, Peer, PeerPermissions};
use deskmesh_proto::DeviceInfo;
#[cfg(unix)]
use deskmesh_proto::{Edge, Session};

use crate::recorder::{Rec, Recorder, ms};
use crate::report::Report;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const SECS: fn(u64) -> Duration = Duration::from_secs;

pub fn run() -> Result<()> {
    tokio::runtime::Runtime::new()?.block_on(run_async())
}

async fn run_async() -> Result<()> {
    println!(
        "DeskMesh network self-test on this computer (about 40 seconds, no interaction needed)."
    );
    let root = std::env::temp_dir().join(format!("deskmesh-selftest-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let mut report = Report::default();
    if let Err(e) = steps(&root, &mut report).await {
        report.check("test ran to the end", false, e.to_string());
    }
    if let Err(e) = forgetting(&root, &mut report).await {
        report.check("forgetting test ran to the end", false, e.to_string());
    }
    let _ = std::fs::remove_dir_all(&root);
    report.finish()
}

/// Forgetting a computer on one side ends the pairing on both.
async fn forgetting(root: &Path, report: &mut Report) -> Result<()> {
    let a = start(root, "forget-a")?;
    let b = start(root, "forget-b")?;
    let (a_id, b_id) = (a.node.id(), b.node.id());
    let t0 = Instant::now();
    a.node.pair(b.addr).await?;
    let connected = a
        .rec
        .wait(t0, SECS(5), |r| *r == Rec::Connected(b_id))
        .await;
    report.check(
        "connected, ready to forget",
        connected.is_some(),
        ms(connected),
    );
    a.node.forget(&b_id);
    let t = Instant::now();
    while t.elapsed() < SECS(3) && b.node.is_paired(&a_id) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    report.check(
        "forgetting on one computer removes it on the other",
        !b.node.is_paired(&a_id),
        format!("after {:?}", t.elapsed()),
    );
    a.node.finish().await;
    b.node.finish().await;
    Ok(())
}

struct TestNode {
    node: Node,
    rec: Recorder,
    addr: SocketAddr,
}

fn start(root: &Path, name: &str) -> Result<TestNode> {
    let (node, events) = Node::start(NodeConfig {
        dir: root.join(name),
        port: 0,
        device: DeviceInfo {
            name: format!("Test {name}"),
            os: deskmesh_platform::os_name().to_string(),
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            screens: Vec::new(),
        },
        discovery: false,
    })?;
    let addr = SocketAddr::from(([127, 0, 0, 1], node.local_addr()?.port()));
    Ok(TestNode {
        rec: Recorder::attach(events),
        node,
        addr,
    })
}

async fn steps(root: &Path, report: &mut Report) -> Result<()> {
    let a = start(root, "a")?;
    let b = start(root, "b")?;
    let (a_id, b_id) = (a.node.id(), b.node.id());

    // Pairing.
    let t0 = Instant::now();
    let paired = a.node.pair(b.addr).await;
    report.check(
        "pairing succeeds",
        paired.is_ok(),
        format!("{:?}", paired.as_ref().map(|p| &p.name)),
    );
    let (codes_a, codes_b) = (a.rec.codes(), b.rec.codes());
    report.check(
        "both devices show the same code",
        codes_a.len() == 1 && codes_a == codes_b,
        format!("A {codes_a:?}, B {codes_b:?}"),
    );
    // Each device saves on its own, so the other may be a moment behind.
    let t = Instant::now();
    while t.elapsed() < SECS(2) && !(a.node.is_paired(&b_id) && b.node.is_paired(&a_id)) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    report.check(
        "both devices saved the pairing",
        a.node.is_paired(&b_id) && b.node.is_paired(&a_id),
        "",
    );

    // Connecting after pairing.
    let on_a = a
        .rec
        .wait(t0, SECS(5), |r| *r == Rec::Connected(b_id))
        .await;
    let on_b = b
        .rec
        .wait(t0, SECS(5), |r| *r == Rec::Connected(a_id))
        .await;
    report.check(
        "connects after pairing",
        on_a.is_some() && on_b.is_some(),
        format!("A after {}, B after {}", ms(on_a), ms(on_b)),
    );

    // Reconnecting after a dropped connection.
    let mut times = Vec::new();
    for _ in 0..3 {
        let t = Instant::now();
        a.node.drop_connection(&b_id);
        let _ = a
            .rec
            .wait(t, SECS(5), |r| *r == Rec::Disconnected(b_id))
            .await;
        times.push(a.rec.wait(t, SECS(5), |r| *r == Rec::Connected(b_id)).await);
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    let all_fast = times.iter().all(|t| t.is_some_and(|d| d < SECS(3)));
    let shown: Vec<String> = times.iter().map(|t| ms(*t)).collect();
    report.check(
        "reconnects after a dropped connection (3 times, under 3 s)",
        all_fast,
        shown.join(", "),
    );
    if let Some(c) = a.node.connections().into_iter().find(|c| c.id == b_id) {
        report.info(
            "round trip on this computer",
            format!("{} µs", c.rtt.as_micros()),
        );
    }

    // A device that never paired is refused.
    let c = start(root, "c")?;
    c.node.add_trusted(Peer {
        id: b_id,
        name: "Test b".into(),
        os: String::new(),
        addresses: vec![b.addr],
        paired_at: 0,
        permissions: PeerPermissions::default(),
    });
    let refused = c.node.connect_now(b_id).await;
    // It may hear this first from its own retry in the background, which also
    // ends the pairing on its side, leaving this attempt nothing to try.
    let t = Instant::now();
    while t.elapsed() < SECS(3) && c.node.is_paired(&b_id) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    report.check(
        "a device that never paired is refused, and stops trying",
        refused.is_err() && !c.node.is_paired(&b_id),
        format!("{refused:?}"),
    );
    report.check(
        "the refused device is not connected",
        !b.node.is_connected(&c.node.id()),
        "",
    );
    c.node.shutdown();

    // Declined pairing is not saved.
    let d = start(root, "d")?;
    b.rec.set_accept(false);
    let declined = d.node.pair(b.addr).await;
    b.rec.set_accept(true);
    report.check(
        "pairing fails when the other side says the codes differ",
        matches!(declined, Err(NetError::PairingDeclined { by_peer: true })),
        format!("{declined:?}"),
    );
    report.check(
        "a declined pairing is not saved",
        !b.node.is_paired(&d.node.id()) && !d.node.is_paired(&b_id),
        "",
    );
    d.node.shutdown();

    // Forgetting disconnects for good.
    a.node.forget(&b_id);
    tokio::time::sleep(SECS(2)).await;
    report.check(
        "forgetting a device disconnects it and it stays disconnected",
        !a.node.is_connected(&b_id) && !b.node.is_connected(&a_id),
        "",
    );
    a.node.shutdown();
    b.node.shutdown();

    // The device ID survives a restart.
    let a2 = start(root, "a")?;
    report.check("device ID survives a restart", a2.node.id() == a_id, "");
    a2.node.shutdown();

    silent_loss(root, report).await
}

/// Pauses another DeskMesh process so it stops answering, like a network
/// cable being pulled, and checks how fast that is noticed and recovered.
#[cfg(unix)]
async fn silent_loss(root: &Path, report: &mut Report) -> Result<()> {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};

    struct KillOnDrop(std::process::Child);
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let mut child = KillOnDrop(
        Command::new(std::env::current_exe()?)
            .args(["run", "--port", "0", "--no-discovery", "--test-auto-accept"])
            .env("DESKMESH_CONFIG_DIR", root.join("child"))
            .env("DESKMESH_NAME", "Test child")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?,
    );
    let stdout = child
        .0
        .stdout
        .take()
        .ok_or("no output from the test process")?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout)
            .lines()
            .map_while(std::io::Result::ok)
        {
            if let Some(addr) = line.strip_prefix("LISTENING ") {
                let _ = tx.send(addr.to_string());
            }
        }
    });
    let port = rx.recv_timeout(SECS(10))?.parse::<SocketAddr>()?.port();

    let a = start(root, "e")?;
    let t0 = Instant::now();
    let peer = a
        .node
        .pair(SocketAddr::from(([127, 0, 0, 1], port)))
        .await?;
    if a.rec
        .wait(t0, SECS(5), |r| *r == Rec::Connected(peer.id))
        .await
        .is_none()
    {
        report.check(
            "connects to a separate DeskMesh process",
            false,
            "never connected",
        );
        return Ok(());
    }

    // Arranging screens on one computer applies to the other.
    let layout_file = deskmesh_core::Layout::path_in(&root.join("child"));
    let mut arranged = deskmesh_core::Layout::default();
    arranged.include(a.node.id(), "A");
    arranged.include(peer.id, "B");
    arranged.version = 1_000;
    a.node.send(
        &peer.id,
        Session::Arrangement {
            version: arranged.version,
            places: arranged.to_wire(),
        },
    );
    let t = Instant::now();
    let mut mirrored = None;
    while t.elapsed() < SECS(5) && mirrored.is_none() {
        tokio::time::sleep(Duration::from_millis(50)).await;
        mirrored = deskmesh_core::Layout::load(&layout_file, peer.id, "B")
            .ok()
            .filter(|layout| layout.version == 1_000)
            .map(|layout| layout.edges(&peer.id));
    }
    report.check(
        "a layout made on one computer applies to the other",
        mirrored
            .as_ref()
            .is_some_and(|edges| edges.get(&Edge::Left) == Some(&a.node.id())),
        format!("{mirrored:?}"),
    );

    let pid = child.0.id().to_string();
    // A pause like a Wi-Fi dropout keeps the connection. Control doesn't wait for
    // the connection to end: the session gives it back after `SILENCE` (tested
    // in deskmesh-core).
    let t = Instant::now();
    Command::new("kill").args(["-STOP", &pid]).status()?;
    let dropped = a
        .rec
        .wait(t, Duration::from_millis(2500), |r| {
            *r == Rec::Disconnected(peer.id)
        })
        .await;
    Command::new("kill").args(["-CONT", &pid]).status()?;
    report.check(
        "a 2.5 s silence, like a Wi-Fi dropout, keeps the connection",
        dropped.is_none(),
        ms(dropped),
    );
    tokio::time::sleep(SECS(1)).await;
    let t = Instant::now();
    Command::new("kill").args(["-STOP", &pid]).status()?;
    let lost = a
        .rec
        .wait(t, SECS(14), |r| *r == Rec::Disconnected(peer.id))
        .await;
    report.check(
        "notices a device that stopped answering (target under 11 s)",
        lost.is_some_and(|d| d < SECS(11)),
        ms(lost),
    );
    let t = Instant::now();
    Command::new("kill").args(["-CONT", &pid]).status()?;
    let back = a
        .rec
        .wait(t, SECS(6), |r| *r == Rec::Connected(peer.id))
        .await;
    report.check(
        "reconnects when it answers again (under 3 s)",
        back.is_some_and(|d| d < SECS(3)),
        ms(back),
    );
    a.node.shutdown();
    Ok(())
}

#[cfg(not(unix))]
async fn silent_loss(_root: &Path, report: &mut Report) -> Result<()> {
    report.info(
        "silent network loss",
        "checked on macOS (it needs to pause a process)",
    );
    Ok(())
}
