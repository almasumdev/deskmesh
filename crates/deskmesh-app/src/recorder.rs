//! Records node events with timestamps so tests can wait for them, and
//! answers pairing prompts automatically.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use deskmesh_net::{DeviceId, NodeEvent};
use tokio::sync::mpsc::UnboundedReceiver;

#[derive(Debug, Clone, PartialEq)]
pub enum Rec {
    Connected(DeviceId),
    Disconnected(DeviceId),
    Paired(DeviceId),
    Code(String),
    Discovered(DeviceId, Vec<SocketAddr>),
}

#[derive(Clone)]
pub struct Recorder {
    log: Arc<Mutex<Vec<(Instant, Rec)>>>,
    accept: Arc<AtomicBool>,
}

impl Recorder {
    /// Consumes a node's events. Pairing prompts are accepted until
    /// [`Recorder::set_accept`] says otherwise.
    pub fn attach(mut events: UnboundedReceiver<NodeEvent>) -> Self {
        let recorder = Self {
            log: Arc::default(),
            accept: Arc::new(AtomicBool::new(true)),
        };
        let this = recorder.clone();
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                let rec = match event {
                    NodeEvent::Connected { id, .. } => Rec::Connected(id),
                    NodeEvent::Disconnected { id, .. } => Rec::Disconnected(id),
                    NodeEvent::Paired { peer } => Rec::Paired(peer.id),
                    NodeEvent::Discovered { found, .. } => {
                        Rec::Discovered(found.id, found.addresses)
                    }
                    NodeEvent::PairingRequest(prompt) => {
                        let code = prompt.code.clone();
                        prompt.answer(this.accept.load(Ordering::SeqCst));
                        Rec::Code(code)
                    }
                    NodeEvent::Listening { .. }
                    | NodeEvent::Lost { .. }
                    | NodeEvent::Forgotten { .. }
                    | NodeEvent::Warning(_)
                    | NodeEvent::Session { .. }
                    | NodeEvent::Motion { .. }
                    | NodeEvent::Clipboard { .. }
                    | NodeEvent::Video { .. } => continue,
                };
                this.log
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push((Instant::now(), rec));
            }
        });
        recorder
    }

    pub fn set_accept(&self, accept: bool) {
        self.accept.store(accept, Ordering::SeqCst);
    }

    pub fn codes(&self) -> Vec<String> {
        self.log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter_map(|(_, r)| match r {
                Rec::Code(code) => Some(code.clone()),
                _ => None,
            })
            .collect()
    }

    /// Waits up to `timeout` for an event matching `matches` that happened
    /// at or after `since`, and returns how long after `since` it came.
    pub async fn wait(
        &self,
        since: Instant,
        timeout: Duration,
        matches: impl Fn(&Rec) -> bool,
    ) -> Option<Duration> {
        let end = Instant::now() + timeout;
        loop {
            let hit = self
                .log
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .find(|(at, rec)| *at >= since && matches(rec))
                .map(|(at, _)| at.saturating_duration_since(since));
            if hit.is_some() || Instant::now() >= end {
                return hit;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

/// "123 ms" or "never".
pub fn ms(d: Option<Duration>) -> String {
    d.map_or_else(|| "never".to_string(), |d| format!("{} ms", d.as_millis()))
}
