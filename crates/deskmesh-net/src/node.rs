//! A running DeskMesh device on the network. It listens for peers, keeps a
//! connection to every paired peer, pairs new ones and reports what happens.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use deskmesh_proto::{
    Control, Course, DeviceInfo, Motion, OLDEST_COMPATIBLE_PROTOCOL, PROTOCOL_VERSION,
    RejectReason, Session, compatible_with,
};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::JoinSet;

use crate::discovery::{Discovery, DiscoveryEvent, Found};
use crate::identity::{DeviceId, Identity};
use crate::trust::{Peer, PeerPermissions, TrustStore};
use crate::video::{VideoLink, VideoOut};
use crate::wire::{decode, read_frame, read_msg, write_msg};
use crate::{NetError, Result, tls};

/// UDP port DeskMesh listens on by default.
pub const DEFAULT_PORT: u16 = 47031;

/// Largest copied item accepted from a peer, a guard above any size limit
/// the user can pick.
/// How often to look for having just woken from sleep.
const WAKE_CHECK: Duration = Duration::from_secs(5);
/// A big copy goes out in pieces this size, checking the network between them.
const CLIPBOARD_CHUNK: usize = 64 * 1024;
/// Replies taking this much longer than usual mean the network is filling up.
const BUSY_NETWORK_DELAY: Duration = Duration::from_millis(30);
/// The longest a copy waits between pieces, as the delay may have another cause.
const LONGEST_EASING_OFF: Duration = Duration::from_millis(200);
const MAX_CLIPBOARD_BYTES: usize = 64 * 1024 * 1024;

const CONNECT_TIMEOUT: Duration = Duration::from_millis(1500);
/// How long the pictures' own socket tries alone before the main one joins.
/// On a home network a connection takes well under a tenth of this.
const BULK_HEAD_START: Duration = ms(500);
/// The head start and then a whole [`CONNECT_TIMEOUT`] for the main socket.
const VIDEO_CONNECT_TIMEOUT: Duration = ms(2000);
/// How long the main socket goes first after the pictures' own got nowhere.
/// Then their own gets another chance, as the firewall may have changed.
const MAIN_FIRST_FOR: Duration = Duration::from_secs(10 * 60);
const PAIRING_TIMEOUT: Duration = Duration::from_secs(120);
/// How long a new connection may wait before saying who it is.
const FIRST_MESSAGE_WITHIN: Duration = Duration::from_secs(5);
/// Waits between failed reconnect attempts. The first attempt after a drop
/// is immediate; peers are on the same LAN, so retries stay frequent.
const RETRY_DELAYS: [Duration; 4] = [ms(250), ms(500), ms(1000), ms(2000)];
/// The device with the higher ID waits this long before dialing, so usually
/// only one side dials and duplicate connections are rare.
const HIGHER_ID_DELAY: Duration = ms(700);
/// Two connections this close together are both sides dialing at once. A new
/// one any later means the other computer lost the old one, by restarting or
/// by its network dropping, however alive it still looks from here.
const DIALED_AT_ONCE: Duration = Duration::from_secs(3);

const CLOSE_NORMAL: u32 = 0;
const CLOSE_DUPLICATE: u32 = 1;
const CLOSE_REJECTED: u32 = 2;
const CLOSE_FORGOTTEN: u32 = 3;

const fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

pub struct NodeConfig {
    /// Folder with the identity and paired devices.
    pub dir: PathBuf,
    /// UDP port to listen on; 0 picks a free one.
    pub port: u16,
    pub device: DeviceInfo,
    /// Advertise and look for devices with mDNS.
    pub discovery: bool,
}

#[derive(Debug)]
pub enum NodeEvent {
    Listening {
        addr: SocketAddr,
        /// Whether the system agreed to send DeskMesh's packets ahead of bulk
        /// traffic (macOS only so far).
        fast_lane: bool,
    },
    Discovered {
        found: Found,
        paired: bool,
    },
    /// A device found earlier has left the network or stopped running.
    Lost {
        id: DeviceId,
    },
    Connected {
        id: DeviceId,
        device: DeviceInfo,
        addr: SocketAddr,
    },
    Disconnected {
        id: DeviceId,
        name: String,
        reason: String,
    },
    /// Both devices now show `code`; answer whether the user confirmed it.
    PairingRequest(PairingPrompt),
    Paired {
        peer: Peer,
    },
    /// The other device removed this one, so it was removed here too.
    Forgotten {
        id: DeviceId,
    },
    Warning(String),
    /// A keyboard and mouse session message from a connected peer.
    Session {
        id: DeviceId,
        msg: Session,
    },
    /// An encoded copied item from a connected peer.
    Clipboard {
        id: DeviceId,
        data: Vec<u8>,
    },
    /// A connected peer opened a connection with pictures of its screen, for
    /// the `watch` this computer asked it for.
    Video {
        id: DeviceId,
        watch: u32,
        link: VideoLink,
    },
    /// Pointer movement (or a heartbeat) from a connected peer, with how far
    /// it has gone in all if the peer said.
    Motion {
        id: DeviceId,
        motion: Motion,
        course: Option<Course>,
    },
}

pub struct PairingPrompt {
    pub id: DeviceId,
    pub device: DeviceInfo,
    pub code: String,
    /// True when the other device started the pairing.
    pub incoming: bool,
    answer: oneshot::Sender<bool>,
}

impl PairingPrompt {
    pub fn answer(self, codes_match: bool) {
        let _ = self.answer.send(codes_match);
    }
}

impl fmt::Debug for PairingPrompt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairingPrompt")
            .field("id", &self.id)
            .field("name", &self.device.name)
            .field("code", &self.code)
            .field("incoming", &self.incoming)
            .finish()
    }
}

/// A connected peer, as reported by [`Node::connections`].
#[derive(Debug, Clone)]
pub struct Connection {
    pub id: DeviceId,
    pub device: DeviceInfo,
    /// The protocol version it speaks.
    pub protocol: u16,
    pub addr: SocketAddr,
    pub rtt: Duration,
}

#[derive(Clone)]
pub struct Node {
    inner: Arc<Inner>,
}

struct Inner {
    endpoint: quinn::Endpoint,
    identity: Identity,
    device: DeviceInfo,
    trust_path: PathBuf,
    trust: Mutex<TrustStore>,
    events: mpsc::UnboundedSender<NodeEvent>,
    live: Mutex<HashMap<DeviceId, Live>>,
    /// One per running reconnect task; notified to make it try right away.
    keepers: Mutex<HashMap<DeviceId, Arc<Notify>>>,
    discovered: Mutex<HashMap<DeviceId, Vec<SocketAddr>>>,
    discovery: Mutex<Option<Discovery>>,
    /// For connections carrying pictures: outside the fast Wi-Fi lane, so
    /// they never go ahead of the pointer. Made when first needed.
    bulk: Mutex<Option<quinn::Endpoint>>,
    /// Addresses the pictures' own socket couldn't reach while the main one
    /// could.
    video_from_main: Mutex<HashMap<SocketAddr, Instant>>,
    /// Numbers picture connection tries, so a slow check of an old one
    /// doesn't undo what a newer one found.
    video_dials: std::sync::atomic::AtomicU64,
    latest_video_dial: Mutex<HashMap<SocketAddr, u64>>,
    /// Tests: where the pictures' own socket sends instead, standing in for
    /// a firewall that lets nothing in from it.
    #[cfg(test)]
    bulk_blackhole: Mutex<Option<SocketAddr>>,
    shut_down: AtomicBool,
}

struct Live {
    /// When this connection was recorded.
    since: Instant,
    conn: quinn::Connection,
    /// Which side opened this connection, for resolving duplicates.
    dialer: DeviceId,
    device: DeviceInfo,
    protocol: u16,
    /// Queue for the session messages written to the control stream.
    control: mpsc::UnboundedSender<Session>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn connection_error(e: impl fmt::Display) -> NetError {
    NetError::Connection(e.to_string())
}

/// What a refusal from another device means here.
fn rejection(reason: RejectReason, protocol: u16) -> NetError {
    if reason == RejectReason::IncompatibleVersion {
        NetError::DifferentVersion { theirs: protocol }
    } else {
        NetError::Rejected(reason)
    }
}

impl Node {
    /// Starts listening and connecting to paired peers. Must be called from
    /// inside a Tokio runtime.
    pub fn start(config: NodeConfig) -> Result<(Self, mpsc::UnboundedReceiver<NodeEvent>)> {
        let identity = Identity::load_or_create(&config.dir)?;
        let trust_path = TrustStore::path_in(&config.dir);
        let trust = TrustStore::load(&trust_path)?;
        let cannot_listen =
            |e| NetError::Config(format!("could not listen on UDP port {}: {e}", config.port));
        let socket = std::net::UdpSocket::bind(SocketAddr::from(([0, 0, 0, 0], config.port)))
            .map_err(cannot_listen)?;
        let fast_lane = crate::lane::use_fast_lane(&socket);
        let mut endpoint = quinn::Endpoint::new(
            quinn::EndpointConfig::default(),
            Some(tls::server_config(&identity)?),
            socket,
            Arc::new(quinn::TokioRuntime),
        )
        .map_err(cannot_listen)?;
        endpoint.set_default_client_config(tls::client_config(&identity)?);
        let addr = endpoint.local_addr()?;

        let (events, rx) = mpsc::unbounded_channel();
        let node = Self {
            inner: Arc::new(Inner {
                endpoint,
                identity,
                device: config.device,
                trust_path,
                trust: Mutex::new(trust),
                events,
                live: Mutex::new(HashMap::new()),
                keepers: Mutex::new(HashMap::new()),
                discovered: Mutex::new(HashMap::new()),
                discovery: Mutex::new(None),
                bulk: Mutex::new(None),
                video_from_main: Mutex::new(HashMap::new()),
                video_dials: std::sync::atomic::AtomicU64::new(0),
                latest_video_dial: Mutex::new(HashMap::new()),
                #[cfg(test)]
                bulk_blackhole: Mutex::new(None),
                shut_down: AtomicBool::new(false),
            }),
        };
        node.emit(NodeEvent::Listening { addr, fast_lane });
        tokio::spawn(node.clone().accept_loop());
        tokio::spawn(node.clone().notice_waking_up());
        for peer in node.peers() {
            node.keep_connected(peer.id);
        }
        if config.discovery {
            let finder = node.clone();
            let device = &node.inner.device;
            match Discovery::start(
                node.id(),
                &device.name,
                &device.os,
                addr.port(),
                move |event| match event {
                    DiscoveryEvent::Found(found) => finder.on_discovered(found),
                    DiscoveryEvent::Lost(id) => finder.emit(NodeEvent::Lost { id }),
                },
            ) {
                Ok(discovery) => *lock(&node.inner.discovery) = Some(discovery),
                Err(e) => node.emit(NodeEvent::Warning(format!(
                    "Automatic discovery is off ({e}). Devices can still be added by address."
                ))),
            }
        }
        Ok((node, rx))
    }

    pub fn id(&self) -> DeviceId {
        self.inner.identity.id
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.inner.endpoint.local_addr()?)
    }

    pub fn peers(&self) -> Vec<Peer> {
        lock(&self.inner.trust).peers.clone()
    }

    pub fn is_paired(&self, id: &DeviceId) -> bool {
        lock(&self.inner.trust).contains(id)
    }

    pub fn is_connected(&self, id: &DeviceId) -> bool {
        lock(&self.inner.live)
            .get(id)
            .is_some_and(|l| l.conn.close_reason().is_none())
    }

    pub fn connections(&self) -> Vec<Connection> {
        lock(&self.inner.live)
            .iter()
            .map(|(id, l)| Connection {
                id: *id,
                device: l.device.clone(),
                protocol: l.protocol,
                addr: l.conn.remote_address(),
                rtt: l.conn.rtt(),
            })
            .collect()
    }

    /// Pairs with the device at `addr`. Both sides get a
    /// [`NodeEvent::PairingRequest`] and must confirm the code.
    pub async fn pair(&self, addr: SocketAddr) -> Result<Peer> {
        let conn = connect_one(&self.inner.endpoint, addr).await?;
        let id = tls::peer_id(&conn)?;
        if id == self.id() {
            conn.close(CLOSE_NORMAL.into(), b"self");
            return Err(NetError::Connection("that address is this device".into()));
        }
        let code = tls::pairing_code(&conn)?;
        let (mut send, mut recv) = conn.open_bi().await.map_err(connection_error)?;
        write_msg(&mut send, &self.pair_request()).await?;
        let device = match read_msg(&mut recv).await? {
            Control::PairRequest {
                protocol,
                oldest,
                device,
            } => {
                if !compatible_with(protocol, oldest) {
                    return Err(NetError::DifferentVersion { theirs: protocol });
                }
                device
            }
            Control::Reject { reason, protocol } => {
                return Err(rejection(reason, protocol));
            }
            other => return Err(NetError::Protocol(format!("unexpected reply {other:?}"))),
        };
        self.finish_pairing(conn, id, device, code, false, send, recv)
            .await
    }

    /// Removes a paired device and closes its connection.
    pub fn forget(&self, id: &DeviceId) -> bool {
        let removed = self.update_trust(|t| t.remove(id).is_some());
        if let Some(live) = lock(&self.inner.live).remove(id) {
            live.conn.close(CLOSE_FORGOTTEN.into(), b"forgotten");
        }
        self.wake(id);
        removed
    }

    /// The other device removed this one, so pairing is over on both sides.
    fn forgotten_by_peer(&self, id: DeviceId) {
        if self.update_trust(|t| t.remove(&id).is_some()) {
            self.emit(NodeEvent::Forgotten { id });
        }
    }

    /// Changes what a paired device is allowed to do. Saved right away.
    pub fn set_permissions(&self, id: &DeviceId, permissions: PeerPermissions) {
        self.update_trust(|t| {
            t.peers.iter_mut().find(|p| p.id == *id).is_some_and(|p| {
                p.permissions = permissions;
                true
            })
        });
    }

    /// Adds a device to the trust store without pairing (config import and
    /// tests).
    pub fn add_trusted(&self, peer: Peer) {
        let id = peer.id;
        self.update_trust(|t| {
            t.upsert(peer);
            true
        });
        self.keep_connected(id);
    }

    /// Closes the connection to a peer as if the network dropped. The
    /// reconnect logic then takes over (used by the self-test).
    pub fn drop_connection(&self, id: &DeviceId) {
        if let Some(live) = lock(&self.inner.live).get(id) {
            live.conn.close(CLOSE_NORMAL.into(), b"dropped for test");
        }
    }

    /// Queues a session message to a connected peer. Returns false if the
    /// peer is not connected.
    pub fn send(&self, id: &DeviceId, msg: Session) -> bool {
        lock(&self.inner.live)
            .get(id)
            .is_some_and(|live| live.control.send(msg).is_ok())
    }

    /// Sends pointer movement as a datagram: never retransmitted, so a lost
    /// one never delays newer movement. The course lets the next datagram make
    /// up for one that was lost.
    pub fn send_motion(&self, id: &DeviceId, motion: Motion, course: Option<Course>) -> bool {
        lock(&self.inner.live).get(id).is_some_and(|live| {
            live.conn
                .send_datagram(bytes::Bytes::from(motion.encode_with(course)))
                .is_ok()
        })
    }

    /// How many packets have arrived from a connected peer so far. While it
    /// stays the same, nothing at all is getting through from that computer.
    pub fn packets_from(&self, id: &DeviceId) -> Option<u64> {
        lock(&self.inner.live)
            .get(id)
            .map(|live| live.conn.stats().udp_rx.datagrams)
    }

    /// How the link to a connected peer is doing: the round trip time, and how
    /// many packets sent to it were lost so far.
    pub fn link_quality(&self, id: &DeviceId) -> Option<(Duration, u64)> {
        lock(&self.inner.live).get(id).map(|live| {
            let path = live.conn.stats().path;
            (path.rtt, path.lost_packets)
        })
    }

    /// Sends a copied item on a stream of its own, at low priority, so it
    /// never holds up keys or control messages.
    pub fn send_clipboard(&self, id: &DeviceId, data: Vec<u8>) -> bool {
        let conn = lock(&self.inner.live).get(id).map(|live| live.conn.clone());
        let Some(conn) = conn else {
            return false;
        };
        tokio::spawn(async move {
            let Ok(mut stream) = conn.open_uni().await else {
                return;
            };
            let _ = stream.set_priority(-1);
            // A big copy shouldn't fill the network's buffers, because the pointer
            // would then wait in line behind it. So it eases off whenever replies
            // start taking longer than they did before it began.
            let usual = conn.rtt();
            for chunk in data.chunks(CLIPBOARD_CHUNK) {
                if stream.write_all(chunk).await.is_err() {
                    return;
                }
                let eased_off = Instant::now();
                while conn.rtt() > usual + BUSY_NETWORK_DELAY
                    && eased_off.elapsed() < LONGEST_EASING_OFF
                {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
            let _ = stream.finish();
            let _ = stream.stopped().await;
        });
        true
    }

    /// Whether a connected peer can watch and be watched.
    pub fn can_watch(&self, id: &DeviceId) -> bool {
        lock(&self.inner.live)
            .get(id)
            .is_some_and(|l| l.protocol >= deskmesh_proto::WATCH_PROTOCOL)
    }

    /// Whether a connected peer takes input from a Watch window itself
    /// ([`deskmesh_proto::Session::ViewPointer`] and the rest).
    pub fn takes_view_input(&self, id: &DeviceId) -> bool {
        lock(&self.inner.live)
            .get(id)
            .is_some_and(|l| l.protocol >= deskmesh_proto::VIEW_INPUT_PROTOCOL)
    }

    /// Opens a connection to a connected peer for pictures of this screen,
    /// for the `watch` it asked for. It comes from a socket of its own, so
    /// pictures queue behind the pointer, never ahead of it.
    pub async fn open_video(&self, id: DeviceId, watch: u32) -> Result<VideoOut> {
        let addr = lock(&self.inner.live)
            .get(&id)
            .map(|l| l.conn.remote_address())
            .ok_or_else(|| NetError::Connection("not connected".into()))?;
        let conn = self.dial_video(addr).await?;
        if tls::peer_id(&conn)? != id {
            conn.close(CLOSE_NORMAL.into(), b"wrong device");
            return Err(NetError::Connection("a different device answered".into()));
        }
        let (mut send, recv) = conn.open_bi().await.map_err(connection_error)?;
        write_msg(&mut send, &Control::Watch { watch }).await?;
        Ok(VideoOut::new(conn, send, recv))
    }

    /// Pictures go from a socket of their own, so they never go ahead of the
    /// pointer in the fast lane. A firewall may let nothing new in from that
    /// socket, though: Windows on a network it calls public, or macOS when
    /// it hasn't let DeskMesh reach the local network since an update. So if
    /// it hasn't answered after a moment, the main socket tries as well. That
    /// one sends from the same place as the live connection, which every
    /// firewall on the way already lets through. Where the pictures' own
    /// socket then fails by itself too, the main one goes first to that
    /// address for a while.
    async fn dial_video(&self, addr: SocketAddr) -> Result<quinn::Connection> {
        let config = tls::video_client_config(&self.inner.identity)?;
        #[cfg(test)]
        let bulk_addr = lock(&self.inner.bulk_blackhole).unwrap_or(addr);
        #[cfg(not(test))]
        let bulk_addr = addr;
        // Made only when tried, so a socket that can't be had doesn't stop
        // the main one.
        let node = self.clone();
        let bulk_config = config.clone();
        let bulk: Dial =
            Box::pin(async move { dial_from(node.bulk_endpoint()?, bulk_config, bulk_addr).await });
        let main: Dial = Box::pin(dial_from(self.inner.endpoint.clone(), config, addr));
        let main_first = self.video_goes_main(addr);
        let attempt = {
            let n = self.inner.video_dials.fetch_add(1, Ordering::Relaxed);
            lock(&self.inner.latest_video_dial).insert(addr, n);
            n
        };
        let (first, second) = if main_first {
            (main, bulk)
        } else {
            (bulk, main)
        };
        let mut last_error = None;
        let won =
            tokio::time::timeout(VIDEO_CONNECT_TIMEOUT, race(first, second, &mut last_error)).await;
        let Ok(Some(won)) = won else {
            // The address goes in the message, to show where it couldn't get to.
            return Err(NetError::Connection(match (won, last_error) {
                (Ok(_), Some(e)) => format!("couldn't reach {addr}: {e}"),
                (Err(_), Some(e)) => format!("timed out reaching {addr} ({e})"),
                _ => format!("timed out reaching {addr}"),
            }));
        };
        let from_main = won.by_first == main_first;
        match (from_main, won.loser) {
            // Late is not the same as blocked: one lost packet takes longer
            // than the head start to send again.
            (true, Some(bulk)) if !main_first => {
                self.see_if_bulk_gets_through(addr, bulk, attempt);
            }
            // Its own socket failed outright before the main one got through.
            (true, None) if !main_first => {
                if let Some(e) = &last_error {
                    log::warn!("pictures for {addr} go from the main socket: their own got {e}");
                }
                lock(&self.inner.video_from_main).insert(addr, Instant::now());
            }
            (false, _) => {
                lock(&self.inner.video_from_main).remove(&addr);
            }
            _ => {}
        }
        Ok(won.conn)
    }

    fn video_goes_main(&self, addr: SocketAddr) -> bool {
        let mut from_main = lock(&self.inner.video_from_main);
        from_main.retain(|_, since| since.elapsed() < MAIN_FIRST_FOR);
        from_main.contains_key(&addr)
    }

    fn see_if_bulk_gets_through(&self, addr: SocketAddr, bulk: Dial, attempt: u64) {
        let node = self.clone();
        tokio::spawn(async move {
            let result = tokio::time::timeout(CONNECT_TIMEOUT, bulk).await;
            // Quitting closes the socket, which says nothing about firewalls;
            // and a newer try to the same address knows better.
            let newest = lock(&node.inner.latest_video_dial).get(&addr) == Some(&attempt);
            if node.inner.shut_down.load(Ordering::SeqCst) || !newest {
                if let Ok(Ok(conn)) = result {
                    conn.close(CLOSE_NORMAL.into(), b"not needed");
                }
                return;
            }
            match result {
                Ok(Ok(conn)) => {
                    conn.close(CLOSE_NORMAL.into(), b"not needed");
                    lock(&node.inner.video_from_main).remove(&addr);
                }
                result => {
                    let why = match result {
                        Ok(Err(e)) => e.to_string(),
                        _ => "no answer".into(),
                    };
                    log::warn!("pictures for {addr} go from the main socket: their own got {why}");
                    lock(&node.inner.video_from_main).insert(addr, Instant::now());
                }
            }
        });
    }

    fn bulk_endpoint(&self) -> Result<quinn::Endpoint> {
        let mut bulk = lock(&self.inner.bulk);
        if let Some(endpoint) = bulk.as_ref() {
            return Ok(endpoint.clone());
        }
        let socket = std::net::UdpSocket::bind(SocketAddr::from(([0, 0, 0, 0], 0)))?;
        let endpoint = quinn::Endpoint::new(
            quinn::EndpointConfig::default(),
            None,
            socket,
            Arc::new(quinn::TokioRuntime),
        )?;
        *bulk = Some(endpoint.clone());
        Ok(endpoint)
    }

    /// One connection attempt to a paired peer, trying all of its known
    /// addresses at once.
    pub async fn connect_now(&self, id: DeviceId) -> Result<()> {
        let addresses = self.addresses_for(&id);
        if addresses.is_empty() {
            return Err(NetError::Connection("no known address".into()));
        }
        let conn = self.connect_any(addresses, id).await?;
        let (mut send, mut recv) = conn.open_bi().await.map_err(connection_error)?;
        write_msg(&mut send, &self.hello()).await?;
        let reply = tokio::time::timeout(FIRST_MESSAGE_WITHIN, read_msg(&mut recv))
            .await
            .map_err(|_| NetError::Connection("the other computer didn't answer hello".into()))?;
        match reply? {
            Control::Hello {
                protocol,
                oldest,
                device,
            } => {
                if !compatible_with(protocol, oldest) {
                    conn.close(CLOSE_REJECTED.into(), b"rejected");
                    return Err(NetError::DifferentVersion { theirs: protocol });
                }
                self.register(id, conn, (device, protocol), self.id(), send, recv);
                Ok(())
            }
            Control::Reject { reason, protocol } => {
                conn.close(CLOSE_REJECTED.into(), b"rejected");
                // It forgot this device while they weren't connected.
                if reason == RejectReason::NotPaired {
                    self.forgotten_by_peer(id);
                }
                Err(rejection(reason, protocol))
            }
            other => Err(NetError::Protocol(format!("unexpected reply {other:?}"))),
        }
    }

    /// Shuts down and waits briefly, so peers get the goodbye and know at once
    /// instead of timing out.
    pub async fn finish(&self) {
        self.shutdown();
        let _ = tokio::time::timeout(ms(300), self.inner.endpoint.wait_idle()).await;
    }

    pub fn shutdown(&self) {
        self.inner.shut_down.store(true, Ordering::SeqCst);
        lock(&self.inner.discovery).take();
        self.inner
            .endpoint
            .close(CLOSE_NORMAL.into(), b"shutting down");
        if let Some(bulk) = lock(&self.inner.bulk).take() {
            bulk.close(CLOSE_NORMAL.into(), b"shutting down");
        }
        for notify in lock(&self.inner.keepers).values() {
            notify.notify_one();
        }
    }

    // ------------------------------------------------------------ internals

    /// After sleep, connections are gone and waiting out a retry delay is pointless.
    /// Sleep shows up as a timer that took far longer than it should have.
    async fn notice_waking_up(self) {
        while !self.inner.shut_down.load(Ordering::SeqCst) {
            // The wall clock, because on a Mac and on Linux the other one
            // stands still while the computer sleeps.
            let started = std::time::SystemTime::now();
            let before = Instant::now();
            tokio::time::sleep(WAKE_CHECK).await;
            let slept = started.elapsed().unwrap_or_default();
            if slept > WAKE_CHECK * 3 {
                // A connection from before the sleep is dead, but can go on
                // looking alive for as long again as its timeout. One made
                // since waking is fine, and closing it would only mean
                // connecting a second time.
                for live in lock(&self.inner.live).values() {
                    if live.since < before {
                        live.conn.close(CLOSE_NORMAL.into(), b"woke up");
                    }
                }
                for notify in lock(&self.inner.keepers).values() {
                    notify.notify_one();
                }
            }
        }
    }

    fn emit(&self, event: NodeEvent) {
        let _ = self.inner.events.send(event);
    }

    fn hello(&self) -> Control {
        Control::Hello {
            protocol: PROTOCOL_VERSION,
            oldest: OLDEST_COMPATIBLE_PROTOCOL,
            device: self.inner.device.clone(),
        }
    }

    fn pair_request(&self) -> Control {
        Control::PairRequest {
            protocol: PROTOCOL_VERSION,
            oldest: OLDEST_COMPATIBLE_PROTOCOL,
            device: self.inner.device.clone(),
        }
    }

    /// Applies a change to the trust store and saves it if `change` returns true.
    fn update_trust(&self, change: impl FnOnce(&mut TrustStore) -> bool) -> bool {
        let mut trust = lock(&self.inner.trust);
        let changed = change(&mut trust);
        if changed && let Err(e) = trust.save(&self.inner.trust_path) {
            self.emit(NodeEvent::Warning(format!(
                "Could not save paired devices: {e}"
            )));
        }
        changed
    }

    fn addresses_for(&self, id: &DeviceId) -> Vec<SocketAddr> {
        let mut addresses = lock(&self.inner.trust)
            .get(id)
            .map(|p| p.addresses.clone())
            .unwrap_or_default();
        if let Some(found) = lock(&self.inner.discovered).get(id) {
            for addr in found {
                if !addresses.contains(addr) {
                    addresses.push(*addr);
                }
            }
        }
        addresses
    }

    fn on_discovered(&self, found: Found) {
        let paired = self.is_paired(&found.id);
        lock(&self.inner.discovered).insert(found.id, found.addresses.clone());
        if paired && !self.is_connected(&found.id) {
            self.wake(&found.id);
        }
        self.emit(NodeEvent::Discovered { found, paired });
    }

    fn wake(&self, id: &DeviceId) {
        if let Some(notify) = lock(&self.inner.keepers).get(id) {
            notify.notify_one();
        }
    }

    async fn accept_loop(self) {
        while let Some(incoming) = self.inner.endpoint.accept().await {
            let node = self.clone();
            tokio::spawn(async move {
                // Failed handshakes and rejected strangers need no report.
                let _ = node.handle_incoming(incoming).await;
            });
        }
    }

    async fn handle_incoming(&self, incoming: quinn::Incoming) -> Result<()> {
        let conn = incoming.await.map_err(connection_error)?;
        let id = tls::peer_id(&conn)?;
        // Anyone can get this far. Saying nothing doesn't keep a connection.
        let first = tokio::time::timeout(FIRST_MESSAGE_WITHIN, async {
            let (send, mut recv) = conn.accept_bi().await.map_err(connection_error)?;
            let msg = read_msg(&mut recv).await?;
            Ok::<_, NetError>((send, recv, msg))
        })
        .await;
        let Ok(first) = first else {
            conn.close(CLOSE_NORMAL.into(), b"said nothing");
            return Err(NetError::Connection("the other device said nothing".into()));
        };
        let (mut send, recv, first) = first?;
        match first {
            Control::Hello {
                protocol,
                oldest,
                device,
            } => {
                let reason = if !compatible_with(protocol, oldest) {
                    Some(RejectReason::IncompatibleVersion)
                } else if !self.is_paired(&id) {
                    Some(RejectReason::NotPaired)
                } else {
                    None
                };
                if let Some(reason) = reason {
                    let protocol = PROTOCOL_VERSION;
                    write_msg(&mut send, &Control::Reject { reason, protocol }).await?;
                    finish_and_wait(&mut send).await;
                    conn.close(CLOSE_REJECTED.into(), b"rejected");
                    return Ok(());
                }
                write_msg(&mut send, &self.hello()).await?;
                self.register(id, conn, (device, protocol), id, send, recv);
                Ok(())
            }
            Control::Watch { watch } => {
                if !self.is_connected(&id) {
                    conn.close(CLOSE_REJECTED.into(), b"rejected");
                    return Ok(());
                }
                self.emit(NodeEvent::Video {
                    id,
                    watch,
                    link: VideoLink::new(conn, send, recv),
                });
                Ok(())
            }
            Control::PairRequest {
                protocol,
                oldest,
                device,
            } => {
                if !compatible_with(protocol, oldest) {
                    let reason = RejectReason::IncompatibleVersion;
                    let protocol = PROTOCOL_VERSION;
                    write_msg(&mut send, &Control::Reject { reason, protocol }).await?;
                    finish_and_wait(&mut send).await;
                    return Ok(());
                }
                let code = tls::pairing_code(&conn)?;
                write_msg(&mut send, &self.pair_request()).await?;
                self.finish_pairing(conn, id, device, code, true, send, recv)
                    .await
                    .map(|_| ())
            }
            other => Err(NetError::Protocol(format!(
                "unexpected first message {other:?}"
            ))),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn finish_pairing(
        &self,
        conn: quinn::Connection,
        id: DeviceId,
        device: DeviceInfo,
        code: String,
        incoming: bool,
        mut send: quinn::SendStream,
        mut recv: quinn::RecvStream,
    ) -> Result<Peer> {
        let (answer, reply) = oneshot::channel();
        self.emit(NodeEvent::PairingRequest(PairingPrompt {
            id,
            device: device.clone(),
            code,
            incoming,
            answer,
        }));
        let mine = matches!(
            tokio::time::timeout(PAIRING_TIMEOUT, reply).await,
            Ok(Ok(true))
        );
        write_msg(&mut send, &Control::PairDecision { accepted: mine }).await?;
        let theirs = matches!(
            tokio::time::timeout(PAIRING_TIMEOUT, read_msg::<Control>(&mut recv)).await,
            Ok(Ok(Control::PairDecision { accepted: true }))
        );
        finish_and_wait(&mut send).await;
        if !(mine && theirs) {
            conn.close(CLOSE_NORMAL.into(), b"pairing declined");
            return Err(NetError::PairingDeclined { by_peer: mine });
        }

        let mut peer = Peer {
            id,
            name: device.name,
            os: device.os,
            addresses: vec![conn.remote_address()],
            paired_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
            permissions: PeerPermissions::default(),
        };
        self.update_trust(|t| {
            // Pairing again, as after a reinstall there, keeps what the user
            // allowed or turned off for that computer.
            if let Some(known) = t.get(&id) {
                peer.permissions = known.permissions;
            }
            t.upsert(peer.clone());
            true
        });
        conn.close(CLOSE_NORMAL.into(), b"paired");
        self.emit(NodeEvent::Paired { peer: peer.clone() });
        self.keep_connected(id);
        Ok(peer)
    }

    /// Tries every address at once and keeps the first that `expected` answers
    /// at. Another computer may have been given an old address since, and its
    /// answer only rules out that address.
    async fn connect_any(
        &self,
        addresses: Vec<SocketAddr>,
        expected: DeviceId,
    ) -> Result<quinn::Connection> {
        let mut attempts = JoinSet::new();
        for addr in addresses {
            let endpoint = self.inner.endpoint.clone();
            attempts.spawn(async move { connect_one(&endpoint, addr).await });
        }
        let mut last_error = NetError::Connection("no address answered".into());
        while let Some(result) = attempts.join_next().await {
            match result {
                Ok(Ok(conn)) if tls::peer_id(&conn).ok() == Some(expected) => return Ok(conn),
                Ok(Ok(conn)) => {
                    conn.close(CLOSE_NORMAL.into(), b"wrong device");
                    last_error = NetError::Connection(format!(
                        "a different device answered at {}",
                        conn.remote_address()
                    ));
                }
                Ok(Err(e)) => last_error = e,
                Err(_) => {}
            }
        }
        Err(last_error)
    }

    /// Records a ready connection, resolving duplicates, and watches it.
    fn register(
        &self,
        id: DeviceId,
        conn: quinn::Connection,
        // What it said about itself, and the protocol version it speaks.
        (device, protocol): (DeviceInfo, u16),
        dialer: DeviceId,
        send: quinn::SendStream,
        recv: quinn::RecvStream,
    ) {
        let addr = conn.remote_address();
        {
            let mut live = lock(&self.inner.live);
            if let Some(existing) = live.get(&id) {
                let open = existing.conn.close_reason().is_none();
                // Both sides dialing at once make two connections, and both
                // apply the same rule: keep the one opened by the device with
                // the lower ID.
                if open && existing.since.elapsed() < DIALED_AT_ONCE && existing.dialer < dialer {
                    conn.close(CLOSE_DUPLICATE.into(), b"duplicate");
                    return;
                }
                if open {
                    existing.conn.close(CLOSE_DUPLICATE.into(), b"duplicate");
                }
                // Whatever was under way on the old connection is lost, and
                // messages still on their way over it never arrive. Anything
                // waiting on that computer has to hear, even when it came back
                // so fast it wasn't missed. Said here, with the list held, so
                // it can't come after the news of the new connection.
                self.emit(NodeEvent::Disconnected {
                    id,
                    name: existing.device.name.clone(),
                    reason: "it reconnected".to_string(),
                });
            }
            let (control, queue) = mpsc::unbounded_channel();
            self.run_session_streams(&conn, id, send, recv, queue);
            live.insert(
                id,
                Live {
                    since: Instant::now(),
                    conn: conn.clone(),
                    dialer,
                    device: device.clone(),
                    protocol,
                    control,
                },
            );
            self.emit(NodeEvent::Connected { id, device, addr });
        }
        self.update_trust(|t| t.remember_address(&id, addr));

        let node = self.clone();
        tokio::spawn(async move {
            let error = conn.closed().await;
            let removed = {
                let mut live = lock(&node.inner.live);
                let ours = live
                    .get(&id)
                    .is_some_and(|l| l.conn.stable_id() == conn.stable_id());
                let removed = if ours { live.remove(&id) } else { None };
                // Said with the list held, so a new connection's news can't
                // get in ahead of this.
                if let Some(gone) = &removed {
                    node.emit(NodeEvent::Disconnected {
                        id,
                        name: gone.device.name.clone(),
                        reason: describe(&error),
                    });
                }
                removed
            };
            if removed.is_some() {
                let forgotten = matches!(
                    &error,
                    quinn::ConnectionError::ApplicationClosed(close)
                        if close.error_code == CLOSE_FORGOTTEN.into()
                );
                if forgotten {
                    node.forgotten_by_peer(id);
                }
                node.wake(&id);
            }
        });
    }

    /// Keeps the control stream open for session messages in both
    /// directions, and receives pointer datagrams.
    fn run_session_streams(
        &self,
        conn: &quinn::Connection,
        id: DeviceId,
        mut send: quinn::SendStream,
        mut recv: quinn::RecvStream,
        mut queue: mpsc::UnboundedReceiver<Session>,
    ) {
        tokio::spawn(async move {
            while let Some(msg) = queue.recv().await {
                if write_msg(&mut send, &Control::Session(msg)).await.is_err() {
                    break;
                }
            }
        });
        let node = self.clone();
        let reader = conn.clone();
        tokio::spawn(async move {
            // A message this version can't read is one from a newer version.
            // Skipping it keeps everything else working.
            while let Ok(frame) = read_frame(&mut recv).await {
                if let Ok(Control::Session(msg)) = decode(&frame) {
                    node.emit(NodeEvent::Session { id, msg });
                }
            }
            // Without this stream nothing gets through, so don't look connected.
            reader.close(CLOSE_NORMAL.into(), b"control stream ended");
        });
        let node = self.clone();
        let streams = conn.clone();
        tokio::spawn(async move {
            while let Ok(mut stream) = streams.accept_uni().await {
                let wanted = lock(&node.inner.trust)
                    .get(&id)
                    .is_some_and(|peer| peer.permissions.clipboard_receive);
                if !wanted {
                    let _ = stream.stop(0u32.into());
                    continue;
                }
                let node = node.clone();
                tokio::spawn(async move {
                    if let Ok(data) = stream.read_to_end(MAX_CLIPBOARD_BYTES).await {
                        node.emit(NodeEvent::Clipboard { id, data });
                    }
                });
            }
        });
        let node = self.clone();
        let conn = conn.clone();
        tokio::spawn(async move {
            while let Ok(data) = conn.read_datagram().await {
                if let Some((motion, course)) = Motion::decode_with(&data) {
                    node.emit(NodeEvent::Motion { id, motion, course });
                }
            }
        });
    }

    /// Starts the task that keeps this peer connected, unless one is running.
    fn keep_connected(&self, id: DeviceId) {
        let notify = {
            let mut keepers = lock(&self.inner.keepers);
            if let Some(existing) = keepers.get(&id) {
                existing.notify_one();
                return;
            }
            let notify = Arc::new(Notify::new());
            keepers.insert(id, Arc::clone(&notify));
            notify
        };
        let node = self.clone();
        tokio::spawn(async move {
            node.reconnect_loop(id, &notify).await;
            lock(&node.inner.keepers).remove(&id);
        });
    }

    async fn reconnect_loop(&self, id: DeviceId, notify: &Notify) {
        let mut failures = 0usize;
        let mut warned = false;
        while self.is_paired(&id) && !self.inner.shut_down.load(Ordering::SeqCst) {
            if self.is_connected(&id) {
                failures = 0;
                notify.notified().await;
                continue;
            }
            // Every time, not only the first: after a dropout both sides try
            // again on their own clocks, and dialing at once makes a
            // connection that then has to be dropped.
            if self.id() > id {
                tokio::time::sleep(HIGHER_ID_DELAY).await;
                if self.is_connected(&id) || !self.is_paired(&id) {
                    continue;
                }
            }
            match self.connect_now(id).await {
                Ok(()) => {
                    failures = 0;
                    warned = false;
                    continue;
                }
                Err(NetError::DifferentVersion { theirs }) if !warned => {
                    warned = true;
                    let name = self
                        .peers()
                        .into_iter()
                        .find(|peer| peer.id == id)
                        .map_or_else(|| "The other computer".to_string(), |peer| peer.name);
                    let (older, whose) = if theirs < PROTOCOL_VERSION {
                        (name.as_str(), "it")
                    } else {
                        ("This computer", "this one")
                    };
                    self.emit(NodeEvent::Warning(format!(
                        "{older} has an older version of DeskMesh, so {name} can't connect. \
                         Update {whose}. This one is on protocol {PROTOCOL_VERSION}, shown \
                         under About."
                    )));
                }
                // The same line goes in the log at most once a minute.
                Err(e) => {
                    let name = self
                        .peers()
                        .into_iter()
                        .find(|peer| peer.id == id)
                        .map_or_else(String::new, |peer| peer.name);
                    log::warn!("couldn't reach {name}: {e}");
                }
            }
            let delay = RETRY_DELAYS[failures.min(RETRY_DELAYS.len() - 1)];
            failures += 1;
            tokio::select! {
                () = tokio::time::sleep(delay) => {}
                () = notify.notified() => {}
            }
        }
    }
}

async fn connect_one(endpoint: &quinn::Endpoint, addr: SocketAddr) -> Result<quinn::Connection> {
    let connecting = endpoint
        .connect(addr, tls::SERVER_NAME)
        .map_err(connection_error)?;
    match tokio::time::timeout(CONNECT_TIMEOUT, connecting).await {
        Ok(Ok(conn)) => Ok(conn),
        Ok(Err(e)) => Err(connection_error(e)),
        Err(_) => Err(NetError::Connection(format!("{addr} did not answer"))),
    }
}

type Dial = Pin<Box<dyn Future<Output = Result<quinn::Connection>> + Send>>;

struct Won {
    conn: quinn::Connection,
    by_first: bool,
    /// The other try, still going, when the second got through first.
    loser: Option<Dial>,
}

/// The first try goes alone for [`BULK_HEAD_START`], or until it fails; then
/// the second joins. The first to get through wins; errors go in `last_error`.
async fn race(mut first: Dial, mut second: Dial, last_error: &mut Option<NetError>) -> Option<Won> {
    let head_start = tokio::time::sleep(BULK_HEAD_START);
    tokio::pin!(head_start);
    tokio::select! {
        result = &mut first => match result {
            Ok(conn) => return Some(Won { conn, by_first: true, loser: None }),
            Err(e) => {
                *last_error = Some(e);
                return last_try(second, false, last_error).await;
            }
        },
        () = &mut head_start => {}
    }
    tokio::select! {
        result = &mut first => match result {
            Ok(conn) => Some(Won { conn, by_first: true, loser: None }),
            Err(e) => {
                *last_error = Some(e);
                last_try(second, false, last_error).await
            }
        },
        result = &mut second => match result {
            Ok(conn) => Some(Won { conn, by_first: false, loser: Some(first) }),
            Err(e) => {
                *last_error = Some(e);
                last_try(first, true, last_error).await
            }
        },
    }
}

async fn last_try(dial: Dial, by_first: bool, last_error: &mut Option<NetError>) -> Option<Won> {
    match dial.await {
        Ok(conn) => Some(Won {
            conn,
            by_first,
            loser: None,
        }),
        Err(e) => {
            *last_error = Some(e);
            None
        }
    }
}

/// One try at a connection for pictures, from the given socket.
async fn dial_from(
    endpoint: quinn::Endpoint,
    config: quinn::ClientConfig,
    addr: SocketAddr,
) -> Result<quinn::Connection> {
    endpoint
        .connect_with(config, addr, tls::SERVER_NAME)
        .map_err(connection_error)?
        .await
        .map_err(connection_error)
}

/// Finishes the stream and waits briefly for the peer to receive it, so a
/// close right after does not cut off the last message.
async fn finish_and_wait(send: &mut quinn::SendStream) {
    let _ = send.finish();
    let _ = tokio::time::timeout(ms(500), send.stopped()).await;
}

fn describe(error: &quinn::ConnectionError) -> String {
    match error {
        quinn::ConnectionError::TimedOut => "stopped answering".into(),
        quinn::ConnectionError::ApplicationClosed(close) => {
            let reason = String::from_utf8_lossy(&close.reason);
            if reason.is_empty() {
                "closed by the other device".into()
            } else {
                format!("closed: {reason}")
            }
        }
        quinn::ConnectionError::LocallyClosed => "closed on this device".into(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod video_tests {
    use super::*;

    fn start(root: &std::path::Path, name: &str) -> (Node, mpsc::UnboundedReceiver<NodeEvent>) {
        Node::start(NodeConfig {
            dir: root.join(name),
            port: 0,
            device: DeviceInfo {
                name: name.into(),
                os: "test".into(),
                app_version: "0".into(),
                screens: Vec::new(),
            },
            discovery: false,
        })
        .expect("node starts")
    }

    fn loopback(node: &Node) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], node.local_addr().expect("addr").port()))
    }

    fn trust(node: &Node, other: &Node) {
        node.add_trusted(Peer {
            id: other.id(),
            name: "other".into(),
            os: "test".into(),
            addresses: vec![loopback(other)],
            paired_at: 0,
            permissions: PeerPermissions::default(),
        });
    }

    /// Two paired nodes on this computer, connected to each other.
    async fn pair() -> (tempdir::Dir, Node, Node, mpsc::UnboundedReceiver<NodeEvent>) {
        let dir = tempdir::Dir::new();
        let (a, _a_events) = start(dir.path(), "a");
        let (b, b_events) = start(dir.path(), "b");
        trust(&a, &b);
        trust(&b, &a);
        let t = Instant::now();
        while !(a.is_connected(&b.id()) && b.is_connected(&a.id())) {
            assert!(t.elapsed() < Duration::from_secs(5), "nodes didn't connect");
            tokio::time::sleep(ms(20)).await;
        }
        (dir, a, b, b_events)
    }

    async fn video_arrives(events: &mut mpsc::UnboundedReceiver<NodeEvent>, watch: u32) {
        let wait = async {
            while let Some(event) = events.recv().await {
                if let NodeEvent::Video { watch: w, .. } = event
                    && w == watch
                {
                    return;
                }
            }
            panic!("events ended");
        };
        tokio::time::timeout(Duration::from_secs(3), wait)
            .await
            .expect("the watcher got the pictures' connection");
    }

    #[tokio::test]
    async fn pictures_get_their_own_socket() {
        let (_dir, a, b, mut b_events) = pair().await;
        let _out = a
            .open_video(b.id(), 1)
            .await
            .expect("connection for pictures");
        video_arrives(&mut b_events, 1).await;
        assert!(!a.video_goes_main(loopback(&b)));
        assert!(lock(&a.inner.bulk).is_some());
        a.shutdown();
        b.shutdown();
    }

    #[tokio::test]
    async fn pictures_go_from_the_main_socket_when_their_own_gets_no_answer() {
        let (_dir, a, b, mut b_events) = pair().await;
        // Held open and never read, like a firewall dropping everything.
        let hole = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind");
        *lock(&a.inner.bulk_blackhole) = Some(hole.local_addr().expect("addr"));

        let t = Instant::now();
        let _first = a
            .open_video(b.id(), 1)
            .await
            .expect("connection for pictures");
        video_arrives(&mut b_events, 1).await;
        assert!(t.elapsed() >= BULK_HEAD_START, "own socket tried first");
        // Remembered once its own socket has had its whole time.
        let t = Instant::now();
        while !a.video_goes_main(loopback(&b)) {
            assert!(t.elapsed() < Duration::from_secs(3), "not remembered");
            tokio::time::sleep(ms(50)).await;
        }

        // Next time straight from the main socket, with no head start.
        let t = Instant::now();
        let _second = a
            .open_video(b.id(), 2)
            .await
            .expect("connection for pictures");
        video_arrives(&mut b_events, 2).await;
        assert!(t.elapsed() < BULK_HEAD_START, "took {:?}", t.elapsed());
        a.shutdown();
        b.shutdown();
    }

    /// Passes packets on to `to`, losing only the very first one.
    async fn losing_the_first_packet(to: SocketAddr) -> SocketAddr {
        let outer = Arc::new(
            tokio::net::UdpSocket::bind("127.0.0.1:0")
                .await
                .expect("bind"),
        );
        let inner = Arc::new(
            tokio::net::UdpSocket::bind("127.0.0.1:0")
                .await
                .expect("bind"),
        );
        let addr = outer.local_addr().expect("addr");
        let client = Arc::new(Mutex::new(None::<SocketAddr>));
        let (o, i, c) = (Arc::clone(&outer), Arc::clone(&inner), Arc::clone(&client));
        tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            let mut first = true;
            while let Ok((n, from)) = o.recv_from(&mut buf).await {
                *lock(&c) = Some(from);
                if std::mem::take(&mut first) {
                    continue;
                }
                let _ = i.send_to(&buf[..n], to).await;
            }
        });
        tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            while let Ok((n, _)) = inner.recv_from(&mut buf).await {
                let back = *lock(&client);
                if let Some(back) = back {
                    let _ = outer.send_to(&buf[..n], back).await;
                }
            }
        });
        addr
    }

    #[tokio::test]
    async fn one_lost_packet_is_not_a_firewall() {
        let (_dir, a, b, mut b_events) = pair().await;
        let relay = losing_the_first_packet(loopback(&b)).await;
        *lock(&a.inner.bulk_blackhole) = Some(relay);
        let _first = a
            .open_video(b.id(), 1)
            .await
            .expect("connection for pictures");
        video_arrives(&mut b_events, 1).await;
        // Its own socket gets through late, after the main one already won.
        tokio::time::sleep(CONNECT_TIMEOUT + ms(300)).await;
        assert!(!a.video_goes_main(loopback(&b)));
        a.shutdown();
        b.shutdown();
    }

    #[tokio::test]
    async fn no_answer_anywhere_names_the_address() {
        let (_dir, a, b, _b_events) = pair().await;
        let hole = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind");
        *lock(&a.inner.bulk_blackhole) = Some(hole.local_addr().expect("addr"));
        let addr = loopback(&b);
        // The watcher goes away without a word, so the main socket gets no
        // answer either.
        b.inner.endpoint.set_server_config(None);
        let error = a.open_video(b.id(), 1).await.err().expect("fails");
        assert!(error.to_string().contains(&addr.to_string()), "{error}");
        a.shutdown();
        b.shutdown();
    }

    mod tempdir {
        pub struct Dir(std::path::PathBuf);
        impl Dir {
            pub fn new() -> Self {
                static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let path = std::env::temp_dir()
                    .join(format!("deskmesh-video-test-{}-{n}", std::process::id()));
                let _ = std::fs::remove_dir_all(&path);
                std::fs::create_dir_all(&path).expect("temp dir");
                Self(path)
            }
            pub fn path(&self) -> &std::path::Path {
                &self.0
            }
        }
        impl Drop for Dir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }
}
