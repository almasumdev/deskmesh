//! `deskmesh kvmtest <ADDRESS>`: automatic end-to-end test of keyboard and
//! mouse sharing with another computer, which must be running
//! `deskmesh run --test-auto-accept`. This computer's input is driven
//! synthetically; the other computer reports what it received.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use deskmesh_core::{Kvm, KvmEvent, KvmOptions, Mode};
use deskmesh_net::{DeviceId, Node, NodeEvent};
use deskmesh_platform::{self as platform, Injector};
use deskmesh_proto::keys::usage;
use deskmesh_proto::{Edge, PeerStatus};

use crate::netcmd::{Options, Result, node_config};
use crate::report::Report;

const SECS: fn(u64) -> Duration = Duration::from_secs;

/// Native codes on this computer for Shift, Ctrl, Alt and Esc.
#[cfg(windows)]
const KEYS: [u32; 4] = [0x2A, 0x1D, 0x38, 0x01];
#[cfg(target_os = "macos")]
const KEYS: [u32; 4] = [56, 59, 58, 53];
#[cfg(target_os = "linux")]
const KEYS: [u32; 4] = [50, 37, 64, 9];
#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
const KEYS: [u32; 4] = [0; 4];

#[derive(Debug, Clone)]
enum Rec {
    Mode(Mode),
    Status(DeviceId, PeerStatus),
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<(Instant, Rec)>>>);

impl Log {
    fn push(&self, rec: Rec) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((Instant::now(), rec));
    }

    async fn wait<T>(
        &self,
        since: Instant,
        timeout: Duration,
        pick: impl Fn(&Rec) -> Option<T>,
    ) -> Option<T> {
        let end = Instant::now() + timeout;
        loop {
            let hit = self
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .filter(|(at, _)| *at >= since)
                .find_map(|(_, rec)| pick(rec));
            if hit.is_some() || Instant::now() >= end {
                return hit;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn mode(&self, since: Instant, wanted: Mode) -> Option<Duration> {
        self.wait(since, SECS(3), |r| {
            matches!(r, Rec::Mode(m) if *m == wanted).then_some(())
        })
        .await
        .map(|()| since.elapsed())
    }
}

pub async fn run(target: SocketAddr, options: &Options, expect_refusal: bool) -> Result<()> {
    println!("DeskMesh keyboard and mouse test against {target}. That computer must be running:");
    println!("  deskmesh run --test-auto-accept");
    println!("This computer's own keyboard and mouse are blocked for moments during the test.");
    let mut report = Report::default();

    let (node, events) = Node::start(node_config(options))?;
    let log = Log::default();
    let (kvm, mut out) = Kvm::start(
        node.clone(),
        events,
        KvmOptions {
            layout: HashMap::new(),
            include_injected: true,
            clipboard: false,
            test_mode: false,
            swap_ctrl_cmd: false,
            pointer_speed: 1.0,
            edge_delay: Duration::ZERO,
            reverse_scroll: false,
            arrival_guard: Duration::ZERO,
        },
    )?;
    let pump = log.clone();
    tokio::spawn(async move {
        while let Some(event) = out.recv().await {
            match event {
                KvmEvent::Mode(mode) => pump.push(Rec::Mode(mode)),
                KvmEvent::PeerStatus(id, status) => pump.push(Rec::Status(id, status)),
                KvmEvent::Node(NodeEvent::PairingRequest(prompt)) => prompt.answer(true),
                KvmEvent::Node(_)
                | KvmEvent::Notice(_)
                | KvmEvent::Info(_)
                | KvmEvent::Log(_)
                | KvmEvent::PeerArrangement { .. }
                | KvmEvent::PeerPlacement { .. }
                | KvmEvent::PeerSize { .. }
                | KvmEvent::Desk { .. }
                | KvmEvent::ClipboardStatus(..) => {}
            }
        }
    });

    let id = match node
        .peers()
        .into_iter()
        .find(|p| p.addresses.iter().any(|a| a.ip() == target.ip()))
    {
        Some(peer) => peer.id,
        None => node.pair(target).await?.id,
    };
    let name = node
        .peers()
        .into_iter()
        .find(|p| p.id == id)
        .map_or_else(|| id.to_string(), |p| p.name);
    kvm.set_layout(HashMap::from([(Edge::Right, id)]));
    let t = Instant::now();
    while !node.is_connected(&id) && t.elapsed() < SECS(8) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    if !report.check("connected", node.is_connected(&id), format!("to {name}")) {
        return report.finish();
    }

    let mut input = Injector::for_tests()?;
    let screens = platform::screens()?;
    let (max_x, mid_y, scale) = screens
        .iter()
        .find(|s| s.primary)
        .or(screens.first())
        .map(|s| {
            (
                s.x + s.width,
                s.y + s.height / 2.0,
                if cfg!(windows) { s.scale } else { 1.0 },
            )
        })
        .ok_or("no screens found")?;
    let home = platform::pointer_position()?;
    let [shift, ctrl, alt, esc] = KEYS;

    let result = if expect_refusal {
        refusal(&mut report, &log, &mut input, id, (max_x, mid_y)).await
    } else {
        steps(
            &mut report,
            &kvm,
            &log,
            &node,
            &mut input,
            id,
            &name,
            (max_x, mid_y, scale),
            [shift, ctrl, alt, esc],
        )
        .await
    };
    // Real input during the run explains otherwise puzzling failures.
    if let Some(status) = kvm.status().await {
        report.info(
            "real keyboard and mouse events during this run",
            format!(
                "{}{}",
                status.device_events,
                if status.device_events > 0 {
                    " (someone was using this computer, so failures may not be real)"
                } else {
                    ""
                }
            ),
        );
    }
    // Stop sharing first, so the key releases below are not blocked.
    kvm.stop();
    tokio::time::sleep(Duration::from_millis(300)).await;
    input.release_all();
    let _ = input.move_to(home.0, home.1);
    if let Err(e) = result {
        report.check("test ran to the end", false, e.to_string());
    }
    node.finish().await;
    report.finish()
}

#[allow(clippy::too_many_arguments)]
async fn steps(
    report: &mut Report,
    kvm: &Kvm,
    log: &Log,
    node: &Node,
    input: &mut Injector,
    id: DeviceId,
    name: &str,
    (max_x, mid_y, scale): (f64, f64, f64),
    [shift, ctrl, alt, esc]: [u32; 4],
) -> Result<()> {
    let status = |since: Instant| async move {
        kvm.request_peer_status(id);
        log.wait(since, SECS(2), |r| match r {
            Rec::Status(from, s) if *from == id => Some(s.clone()),
            _ => None,
        })
        .await
    };

    // 1. Crossing the right edge hands control to the other computer.
    let t = cross_right(input, max_x, mid_y).await?;
    let crossed = log.mode(t, Mode::Sending(id)).await;
    if !report.check(
        "pointer crosses to the other computer at the right edge",
        crossed.is_some(),
        format!("{name}, after {crossed:?}"),
    ) {
        return Ok(());
    }
    let first = status(Instant::now()).await.ok_or("no status reply")?;
    // Pushes after the crossing carry on, so the pointer may be a little in.
    let controlled = first.mode == "receiving" && first.pointer.0 <= 60.0;
    report.check(
        "the other computer is being controlled, pointer at its left edge",
        controlled,
        format!("{first:?}"),
    );
    if first.mode != "receiving" {
        report.info(
            "hint",
            "the other computer handed control back at once. Is another keyboard and mouse sharing program running on either computer?",
        );
    }

    // 2. Motion arrives, in logical units.
    for _ in 0..20 {
        input.move_by(5.0, 3.0)?;
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let moved = status(Instant::now()).await.ok_or("no status reply")?;
    let (dx, dy) = (
        moved.pointer.0 - first.pointer.0,
        moved.pointer.1 - first.pointer.1,
    );
    // Logical units: divided by this screen's scaling, multiplied by the
    // other computer's (Windows works in physical pixels, macOS in points).
    let other = node
        .connections()
        .into_iter()
        .find(|c| c.id == id)
        .map(|c| c.device);
    let other_scale = match &other {
        Some(d) if d.os == "Windows" => d
            .screens
            .iter()
            .find(|s| s.primary)
            .map_or(1.0, |s| s.scale),
        _ => 1.0,
    };
    let (ex, ey) = (100.0 / scale * other_scale, 60.0 / scale * other_scale);
    let close = |got: f64, want: f64| (got - want).abs() <= (want.abs() * 0.15).max(6.0);
    report.check(
        "pointer moves on the other computer",
        close(dx, ex) && close(dy, ey),
        format!("moved {dx:+.0},{dy:+.0}, expected about {ex:+.0},{ey:+.0}"),
    );

    // 3. Keys arrive as the same physical keys, Ctrl as Ctrl.
    let held = |s: &PeerStatus| s.held.clone();
    input.key(shift, true)?;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let pressed = status(Instant::now()).await.map(|s| held(&s));
    input.key(shift, false)?;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let released = status(Instant::now()).await.map(|s| held(&s));
    report.check(
        "Shift is held and released on the other computer",
        pressed == Some(vec![usage::LEFT_SHIFT]) && released == Some(vec![]),
        format!("while held {pressed:?}, after release {released:?}"),
    );
    input.key(ctrl, true)?;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let ctrl_held = status(Instant::now()).await.map(|s| held(&s));
    input.key(ctrl, false)?;
    report.check(
        "Ctrl arrives as Ctrl",
        ctrl_held == Some(vec![usage::LEFT_CTRL]),
        format!("held {ctrl_held:?}"),
    );

    // 4. Ctrl + Alt + Shift + Esc takes control back.
    for key in [ctrl, alt, shift] {
        input.key(key, true)?;
    }
    let t = Instant::now();
    input.key(esc, true)?;
    let back = log.mode(t, Mode::Local).await;
    for key in [esc, shift, alt, ctrl] {
        input.key(key, false)?;
    }
    let after = status(Instant::now()).await;
    report.check(
        "Ctrl+Alt+Shift+Esc takes control back, other computer releases keys",
        back.is_some()
            && after
                .as_ref()
                .is_some_and(|s| s.mode == "local" && s.held.is_empty()),
        format!("after {back:?}; other computer {after:?}"),
    );

    // 5. Moving back through the edge returns control.
    let t = cross_right(input, max_x, mid_y).await?;
    if log.mode(t, Mode::Sending(id)).await.is_some() {
        let sent_before = kvm.status().await.map_or(0, |s| s.motions_sent);
        let other_before = status(Instant::now()).await;
        // Move left only until control comes back, so no extra movement
        // lands on this computer.
        let t = Instant::now();
        let mut returned = None;
        for _ in 0..60 {
            input.move_by(-5.0, 0.0)?;
            tokio::time::sleep(Duration::from_millis(5)).await;
            let back = log.wait(t, Duration::ZERO, |r| {
                matches!(r, Rec::Mode(Mode::Local)).then_some(())
            });
            if back.await.is_some() {
                returned = Some(t.elapsed());
                break;
            }
        }
        if returned.is_none() {
            let sent = kvm.status().await.map_or(0, |s| s.motions_sent) - sent_before;
            let other_now = status(Instant::now()).await;
            let later = log.mode(t, Mode::Local).await;
            report.info(
                "move-back details",
                format!(
                    "this computer forwarded {sent} movements; other computer before {other_before:?}, \
                     after {other_now:?}; control came back after {later:?}"
                ),
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        let here = platform::pointer_position()?;
        report.check(
            "moving back through the edge returns control and the pointer",
            returned.is_some() && here.0 >= max_x - 40.0,
            format!("after {returned:?}, pointer at {:.0},{:.0}", here.0, here.1),
        );
    } else {
        report.check(
            "moving back through the edge returns control and the pointer",
            false,
            "skipped: could not cross again",
        );
    }

    // 6. A dropped connection returns control at once and releases keys.
    let t = cross_right(input, max_x, mid_y).await?;
    if log.mode(t, Mode::Sending(id)).await.is_some() {
        input.key(shift, true)?;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let t = Instant::now();
        node.drop_connection(&id);
        let local = log.mode(t, Mode::Local).await;
        input.key(shift, false)?;
        report.check(
            "a dropped connection returns control here at once",
            local.is_some(),
            format!("after {local:?}"),
        );
        let t = Instant::now();
        while !node.is_connected(&id) && t.elapsed() < SECS(5) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        let here = kvm.status().await.map(|s| s.mode);
        let other = status(Instant::now()).await;
        // Both sides must agree on who is in control, and nothing is held.
        let agree = matches!(
            (here, other.as_ref().map(|s| s.mode.as_str())),
            (Some(Mode::Local), Some("local")) | (Some(Mode::Sending(_)), Some("receiving"))
        );
        report.check(
            "after reconnecting, both computers agree who is in control and no keys are held",
            agree && other.as_ref().is_some_and(|s| s.held.is_empty()),
            format!("this computer {here:?}, other computer {other:?}"),
        );
    } else {
        report.check(
            "a dropped connection returns control here at once",
            false,
            "skipped: could not cross again",
        );
        report.check(
            "after reconnecting, both computers agree who is in control and no keys are held",
            false,
            "skipped",
        );
    }

    // 7. Ctrl+Alt+Shift+<n> jumps straight to a computer; +1 comes back.
    if let Some(slot) = node
        .peers()
        .iter()
        .position(|p| p.id == id)
        .map(|i| i + 2)
        .filter(|n| *n <= 9)
    {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let t = Instant::now();
        for key in [ctrl, alt, shift] {
            input.key(key, true)?;
        }
        tap(input, digit(slot))?;
        let jumped = log.mode(t, Mode::Sending(id)).await;
        let t = Instant::now();
        tap(input, digit(1))?;
        let home = log.mode(t, Mode::Local).await;
        for key in [shift, alt, ctrl] {
            input.key(key, false)?;
        }
        report.check(
            &format!(
                "Ctrl+Alt+Shift+{slot} jumps to the other computer, Ctrl+Alt+Shift+1 comes back"
            ),
            jumped.is_some() && home.is_some(),
            format!("jumped after {jumped:?}, back after {home:?}"),
        );
    }
    Ok(())
}

/// This computer's native code for the digit key `n` (1–9).
fn digit(n: usize) -> u32 {
    let usage = 0x1E + u16::try_from(n - 1).unwrap_or(0);
    let native = if cfg!(windows) {
        deskmesh_proto::keys::windows::from_hid(usage)
    } else if cfg!(target_os = "linux") {
        deskmesh_proto::keys::linux::from_hid(usage)
    } else {
        deskmesh_proto::keys::mac::from_hid(usage)
    };
    native.unwrap_or_default()
}

fn tap(input: &mut Injector, code: u32) -> Result<()> {
    input.key(code, true)?;
    input.key(code, false)?;
    Ok(())
}

/// Against a computer that can't be controlled: this computer must get its
/// pointer and input back at once, and not be left with a hidden pointer.
async fn refusal(
    report: &mut Report,
    log: &Log,
    input: &mut Injector,
    id: DeviceId,
    (max_x, mid_y): (f64, f64),
) -> Result<()> {
    let t = cross_right(input, max_x, mid_y).await?;
    let crossed = log.mode(t, Mode::Sending(id)).await;
    let back = log.mode(t, Mode::Local).await;
    report.check(
        "a computer that refuses control gives the pointer back",
        crossed.is_some() && back.is_some(),
        format!("crossed after {crossed:?}, back after {back:?}"),
    );
    let before = platform::pointer_position()?;
    input.move_by(-40.0, 0.0)?;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let after = platform::pointer_position()?;
    report.check(
        "the pointer moves on this computer afterwards",
        after.0 < before.0,
        format!("from {before:?} to {after:?}"),
    );
    Ok(())
}

/// Puts the pointer near the right edge and pushes it across. Returns when
/// the push started.
async fn cross_right(input: &mut Injector, max_x: f64, mid_y: f64) -> Result<Instant> {
    input.move_to(max_x - 20.0, mid_y)?;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let t = Instant::now();
    for _ in 0..8 {
        input.move_by(5.0, 0.0)?;
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(t)
}
