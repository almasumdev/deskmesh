//! `deskmesh nettest <ADDRESS>`: automatic test of discovery, pairing,
//! connecting and reconnecting against DeskMesh on another computer. The
//! other computer must be running `deskmesh run --test-auto-accept`.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use deskmesh_net::Node;

use crate::netcmd::{Options, Result, node_config};
use crate::recorder::{Rec, Recorder, ms};
use crate::report::Report;

const SECS: fn(u64) -> Duration = Duration::from_secs;

pub async fn run(target: SocketAddr, options: &Options) -> Result<()> {
    println!("DeskMesh network test against {target}. That computer must be running:");
    println!("  deskmesh run --test-auto-accept");
    let mut report = Report::default();
    let (node, events) = Node::start(node_config(options))?;
    let rec = Recorder::attach(events);
    let t0 = Instant::now();

    let found = rec
        .wait(t0, SECS(5), |r| matches!(r, Rec::Discovered(_, addrs) if addrs.iter().any(|a| a.ip() == target.ip())))
        .await;
    report.check(
        "found by automatic discovery",
        found.is_some(),
        found.map_or(
            "not seen within 5 s (mDNS may be blocked on this network)".into(),
            |d| format!("after {} ms", d.as_millis()),
        ),
    );

    let known = node
        .peers()
        .into_iter()
        .find(|p| p.addresses.iter().any(|a| a.ip() == target.ip()));
    let id = match known {
        Some(peer) => {
            report.info(
                "pairing",
                format!("already paired with {} ({})", peer.name, peer.id),
            );
            peer.id
        }
        None => match node.pair(target).await {
            Ok(peer) => {
                let code = rec.codes().pop().unwrap_or_default();
                report.check(
                    "pairing",
                    true,
                    format!("paired with {} ({}), code {code}", peer.name, peer.id),
                );
                peer.id
            }
            Err(e) => {
                report.check("pairing", false, e.to_string());
                node.finish().await;
                return report.finish();
            }
        },
    };

    let connected = rec.wait(t0, SECS(8), |r| *r == Rec::Connected(id)).await;
    report.check(
        "connects",
        connected.is_some(),
        format!("after {}", ms(connected)),
    );
    if connected.is_none() {
        node.finish().await;
        return report.finish();
    }

    tokio::time::sleep(SECS(2)).await;
    let mut rtts = Vec::new();
    for _ in 0..10 {
        if let Some(c) = node.connections().into_iter().find(|c| c.id == id) {
            rtts.push(c.rtt);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    rtts.sort();
    if let (Some(median), Some(max)) = (rtts.get(rtts.len() / 2), rtts.last()) {
        report.info(
            "round trip",
            format!("median {:.2} ms, max {:.2} ms", ms_f(*median), ms_f(*max)),
        );
    }

    let mut times = Vec::new();
    for _ in 0..3 {
        let t = Instant::now();
        node.drop_connection(&id);
        times.push(rec.wait(t, SECS(6), |r| *r == Rec::Connected(id)).await);
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let shown: Vec<String> = times.iter().map(|t| ms(*t)).collect();
    report.check(
        "reconnects after a dropped connection (3 times, under 3 s)",
        times.iter().all(|t| t.is_some_and(|d| d < SECS(3))),
        shown.join(", "),
    );

    node.finish().await;
    drop(node);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (node, events) = Node::start(node_config(options))?;
    let rec = Recorder::attach(events);
    let t = Instant::now();
    let back = rec.wait(t, SECS(8), |r| *r == Rec::Connected(id)).await;
    report.check(
        "reconnects automatically after restarting DeskMesh (under 3 s)",
        back.is_some_and(|d| d < SECS(3)),
        ms(back),
    );
    node.finish().await;
    report.finish()
}

fn ms_f(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}
