//! `deskmesh cliptest <ADDRESS>`: automatic test of clipboard sync with
//! another computer, which must be running `deskmesh run --test-auto-accept`.
//! Text on the clipboard is restored afterwards.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use deskmesh_core::{Kvm, KvmEvent, KvmOptions, clipboard_sync};
use deskmesh_net::{DeviceId, Node, NodeEvent};
use deskmesh_platform::{Clipboard, ClipboardContent};

use crate::netcmd::{Options, Result, node_config};
use crate::report::Report;

/// What the other computer last said is on its clipboard, and notices.
#[derive(Default)]
struct Seen {
    summary: Option<(Instant, String)>,
    infos: Vec<String>,
}

type Shared = Arc<Mutex<Seen>>;

fn lock(seen: &Shared) -> std::sync::MutexGuard<'_, Seen> {
    seen.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Asks the other computer what is on its clipboard.
async fn ask(kvm: &Kvm, seen: &Shared, id: DeviceId) -> Option<String> {
    let asked = Instant::now();
    kvm.request_clipboard_status(id);
    for _ in 0..200 {
        tokio::time::sleep(Duration::from_millis(10)).await;
        if let Some((at, summary)) = &lock(seen).summary
            && *at >= asked
        {
            return Some(summary.clone());
        }
    }
    None
}

/// Waits until the other computer's clipboard matches. Returns how long it took.
async fn wait_for(kvm: &Kvm, seen: &Shared, id: DeviceId, wanted: &str) -> Option<Duration> {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(6) {
        if ask(kvm, seen, id).await.as_deref() == Some(wanted) {
            return Some(start.elapsed());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    None
}

fn noise_image(width: u32, height: u32) -> ClipboardContent {
    let mut value = 0x2545_f491_u32;
    let rgba = (0..width * height * 4)
        .map(|i| {
            value ^= value << 13;
            value ^= value >> 17;
            value ^= value << 5;
            if i % 4 == 3 { 255 } else { value as u8 }
        })
        .collect();
    ClipboardContent::Image {
        width,
        height,
        rgba,
    }
}

pub async fn run(target: SocketAddr, options: &Options) -> Result<()> {
    println!("DeskMesh clipboard test against {target}. That computer must be running:");
    println!("  deskmesh run --test-auto-accept");
    println!(
        "This changes the clipboard on both computers. Text on this one is put back afterwards."
    );
    let mut report = Report::default();

    let (node, events) = Node::start(node_config(options))?;
    let seen: Shared = Arc::default();
    let (kvm, mut out) = Kvm::start(
        node.clone(),
        events,
        KvmOptions {
            layout: HashMap::new(),
            include_injected: false,
            clipboard: true,
            test_mode: false,
            swap_ctrl_cmd: false,
            pointer_speed: 1.0,
            edge_delay: Duration::ZERO,
            reverse_scroll: false,
            arrival_guard: Duration::ZERO,
        },
    )?;
    let pump = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Some(event) = out.recv().await {
            match event {
                KvmEvent::ClipboardStatus(_, summary) => {
                    lock(&pump).summary = Some((Instant::now(), summary));
                }
                KvmEvent::Info(text) => lock(&pump).infos.push(text),
                KvmEvent::Node(NodeEvent::PairingRequest(prompt)) => prompt.answer(true),
                _ => {}
            }
        }
    });

    let known = node
        .peers()
        .into_iter()
        .find(|p| p.addresses.iter().any(|a| a.ip() == target.ip()));
    let id = match known {
        Some(peer) => peer.id,
        None => node.pair(target).await?.id,
    };
    let start = Instant::now();
    while !node.is_connected(&id) && start.elapsed() < Duration::from_secs(10) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    if !report.check("connected", node.is_connected(&id), "") {
        kvm.stop();
        node.finish().await;
        return report.finish();
    }

    let Some(clipboard) = kvm.clipboard() else {
        report.check(
            "clipboard opens",
            false,
            "could not open this computer's clipboard",
        );
        kvm.stop();
        node.finish().await;
        return report.finish();
    };
    // Whatever happens below, the user's text goes back on the clipboard.
    let previous = clipboard.read_text();
    let result = steps(&mut report, &kvm, &clipboard, &seen, id, start).await;
    if let Err(e) = result {
        report.check("test ran to the end", false, e.to_string());
    }
    if let Some(text) = previous {
        match clipboard.copy_as_other_app(ClipboardContent::Text(text), false) {
            Ok(()) => tokio::time::sleep(Duration::from_millis(600)).await,
            Err(e) => {
                report.check("clipboard text put back", false, e.to_string());
            }
        }
    }
    kvm.stop();
    node.finish().await;
    report.finish()
}

async fn steps(
    report: &mut Report,
    kvm: &Kvm,
    clipboard: &Clipboard,
    seen: &Shared,
    id: DeviceId,
    start: Instant,
) -> Result<()> {
    // A copied item reaches the other computer's real clipboard.
    let stamp = start.elapsed().as_nanos();
    let text = ClipboardContent::Text(format!("deskmesh clipboard test {stamp} ünï✓"));
    clipboard.copy_as_other_app(text.clone(), false)?;
    let took = wait_for(kvm, seen, id, &text.summary()).await;
    report.check(
        "copied text reaches the other computer",
        took.is_some(),
        format!("after {took:?}"),
    );

    let small = noise_image(64, 64);
    clipboard.copy_as_other_app(small.clone(), false)?;
    let took = wait_for(kvm, seen, id, &small.summary()).await;
    report.check(
        "a copied small image reaches it",
        took.is_some(),
        format!("after {took:?}"),
    );

    let large = noise_image(1200, 800);
    clipboard.copy_as_other_app(large.clone(), false)?;
    let took = wait_for(kvm, seen, id, &large.summary()).await;
    report.check(
        "a copied large image (about 3 MB) reaches it",
        took.is_some(),
        format!("after {took:?}"),
    );

    // Over the size limit: not sent, and the user is told.
    let before = ask(kvm, seen, id).await;
    kvm.set_clipboard(true, 1024);
    tokio::time::sleep(Duration::from_millis(100)).await;
    clipboard.copy_as_other_app(ClipboardContent::Text("x".repeat(5000)), false)?;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let after = ask(kvm, seen, id).await;
    let told = lock(seen).infos.iter().any(|t| t.contains("not synced"));
    report.check(
        "an item over the size limit is not sent, and says so",
        before.is_some() && before == after && told,
        format!("other computer before {before:?}, after {after:?}, told the user: {told}"),
    );
    kvm.set_clipboard(true, clipboard_sync::DEFAULT_MAX_BYTES);
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Password-manager copies never leave this computer.
    let before = ask(kvm, seen, id).await;
    clipboard.copy_as_other_app(ClipboardContent::Text(format!("secret {stamp}")), true)?;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let after = ask(kvm, seen, id).await;
    let here = clipboard.summary();
    report.check(
        "a copy marked secret is detected here",
        here == "secret",
        format!("this computer sees it as {here:?}"),
    );
    report.check(
        "a copy marked secret never reaches the other computer",
        before.is_some() && before == after,
        format!("other computer before {before:?}, after {after:?}"),
    );

    Ok(())
}
