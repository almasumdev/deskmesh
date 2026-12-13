//! Watch: seeing another computer's screen or window in a window here, and
//! letting other computers see this one's.
//!
//! The watcher asks with [`Session::WatchStart`] or
//! [`Session::WatchStartWindow`]; the watched computer opens a connection of
//! its own and sends compressed pictures on it. It keeps at most
//! [`IN_FLIGHT`] pictures on the way: on a slow network the watcher gets
//! fewer pictures, never late ones, and the pointer's packets never wait
//! behind a pile of video.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use deskmesh_core::{WatchedBy, WatchedTarget};
use deskmesh_net::{DeviceId, Node, NodeEvent, VideoFrame, VideoLink};
use deskmesh_platform::note;
use deskmesh_proto::{Screen, Session, VideoDown, WatchQuality, WindowInfo};
use deskmesh_watch::{
    Capture, CaptureOptions, CaptureTarget, Picture, Settings, ShareableWindow, VideoDecoder,
    VideoEncoder,
};
use slint::{Rgb8Pixel, SharedPixelBuffer};
use tokio::sync::{Notify, mpsc};

/// What a watcher looks at on the other computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Target {
    /// A screen, by its place in the other computer's
    /// [`deskmesh_proto::DeviceInfo::screens`].
    Screen(u32),
    /// A window, by its id in that computer's [`Session::WatchList`].
    Window(u64),
}

/// The most windows a list carries; past this nobody scrolls anyway.
const MOST_WINDOWS: usize = 80;
/// Window titles longer than this are cut, as nobody sees the end of them.
const LONGEST_TITLE: usize = 200;

/// Pictures sent but not yet shown on the other side.
const IN_FLIGHT: u32 = 2;
/// How often the watcher hears how it's going.
const STATS_EVERY: Duration = Duration::from_secs(1);
/// How often a capture is asked whether it ended by itself.
const CHECK_ENDED_EVERY: Duration = Duration::from_millis(500);
/// How often the watched side looks where its pointer is, and so the most
/// often it tells the watcher: 30 times a second.
const POINTER_EVERY: Duration = Duration::from_millis(33);
/// How often it looks again where the system can't say where the pointer is
/// (Wayland), in case that changes.
const POINTER_UNKNOWN_EVERY: Duration = Duration::from_secs(1);
/// A watched window's frame is asked for every this many looks at the
/// pointer: a few times a second is plenty for a window being moved.
const FRAME_EVERY: u32 = 4;
/// A pointer that hasn't moved is told again this often, so the watcher knows
/// it is still there.
const POINTER_STILL_EVERY: Duration = Duration::from_secs(1);
/// What the watcher heard of the pointer longer ago than this is forgotten.
const POINTER_FORGOTTEN: Duration = Duration::from_secs(2);
/// Moves smaller than this, along the picture's width or height, aren't told.
const POINTER_STEP: f32 = 1e-4;

/// What a window showing another computer's screen hears.
pub enum ViewerUpdate {
    Picture(SharedPixelBuffer<Rgb8Pixel>),
    /// Pictures a second, thousands of bits a second and the round trip.
    Stats {
        fps: f32,
        kbps: u32,
        round_trip: Duration,
    },
    /// Watching ended, with why for the user.
    Ended(String),
}

pub type ViewerSink = Arc<dyn Fn(u32, ViewerUpdate) + Send + Sync>;
/// Computers watching this one, by who and their number for it: what stops
/// the pictures, and what they show.
type Sources = HashMap<(DeviceId, u32), (Arc<Notify>, Target)>;
/// Where keyboard and mouse sharing hears who is watching this computer.
pub type WatchedSink = Box<dyn Fn(Vec<WatchedBy>) + Send + Sync>;

pub fn quality_for(fps: u8, kbps: u32, show_pointer: bool) -> WatchQuality {
    WatchQuality {
        max_width: 1920,
        max_height: 1200,
        fps,
        kbps,
        show_pointer,
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Viewer {
    peer: DeviceId,
    target: Target,
    /// Replies to the watched computer, once its pictures are coming.
    reply: Option<mpsc::UnboundedSender<VideoDown>>,
    /// Where the watched computer last said its pointer is on the picture,
    /// and when.
    pointer: Option<(Pointer, Instant)>,
}

/// The watched computer's pointer on a picture: along its width and height
/// (0.0 to 1.0), and whether it's on the picture at all.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Pointer {
    x: f32,
    y: f32,
    shown: bool,
}

pub struct WatchHub {
    node: Node,
    /// This computer's screens, as told to the others.
    screens: Vec<Screen>,
    sink: ViewerSink,
    next_watch: AtomicU32,
    viewers: Mutex<HashMap<u32, Viewer>>,
    /// Computers watching this one, each stopped by its notify.
    sources: Mutex<Sources>,
    /// Told whenever `sources` changes.
    watched_sink: Mutex<Option<WatchedSink>>,
    /// The windows each other computer last said could be watched.
    windows: Mutex<HashMap<DeviceId, Vec<WindowInfo>>>,
    /// Computers this one is listing its windows for right now, so a slow
    /// answer isn't asked for again before it's done.
    listing: Mutex<HashSet<DeviceId>>,
}

impl WatchHub {
    pub fn new(node: Node, screens: Vec<Screen>, sink: ViewerSink) -> Arc<Self> {
        Arc::new(Self {
            node,
            screens,
            sink,
            next_watch: AtomicU32::new(1),
            viewers: Mutex::new(HashMap::new()),
            sources: Mutex::new(HashMap::new()),
            watched_sink: Mutex::new(None),
            windows: Mutex::new(HashMap::new()),
            listing: Mutex::new(HashSet::new()),
        })
    }

    /// Starts watching `target` on `peer`; pictures go to the sink under the
    /// number this returns.
    pub fn watch(&self, peer: DeviceId, target: Target, quality: WatchQuality) -> u32 {
        let watch = self.next_watch.fetch_add(1, Ordering::Relaxed);
        note(format!("watch {watch}: asking {peer:?} for {target:?}"));
        lock(&self.viewers).insert(
            watch,
            Viewer {
                peer,
                target,
                reply: None,
                pointer: None,
            },
        );
        let ask = match target {
            Target::Screen(screen) => Session::WatchStart {
                watch,
                screen,
                quality,
            },
            Target::Window(window) => Session::WatchStartWindow {
                watch,
                window,
                quality,
            },
        };
        if !self.node.send(&peer, ask) {
            lock(&self.viewers).remove(&watch);
            (self.sink)(
                watch,
                ViewerUpdate::Ended("That computer isn't connected.".into()),
            );
        }
        watch
    }

    /// Tells keyboard and mouse sharing who is watching this computer, now and
    /// whenever that changes, so it takes input from their Watch windows.
    pub fn tell_watched_to(&self, sink: WatchedSink) {
        *lock(&self.watched_sink) = Some(sink);
        self.tell_watched();
    }

    fn tell_watched(&self) {
        let watched = lock(&self.sources)
            .iter()
            .map(|((peer, watch), (_, target))| WatchedBy {
                peer: *peer,
                watch: *watch,
                target: match *target {
                    Target::Screen(screen) => WatchedTarget::Screen(screen),
                    Target::Window(window) => WatchedTarget::Window(window),
                },
            })
            .collect();
        if let Some(sink) = lock(&self.watched_sink).as_ref() {
            sink(watched);
        }
    }

    /// Whether pictures of `peer` are coming or asked for.
    pub fn watching(&self, peer: &DeviceId) -> bool {
        lock(&self.viewers).values().any(|v| v.peer == *peer)
    }

    /// Whether pictures of `target` on `peer` are coming or asked for.
    pub fn watching_target(&self, peer: &DeviceId, target: Target) -> bool {
        lock(&self.viewers)
            .values()
            .any(|v| v.peer == *peer && v.target == target)
    }

    /// Asks `peer` which of its windows can be watched; the answer turns up
    /// in [`Self::windows_of`].
    pub fn ask_for_windows(&self, peer: &DeviceId) {
        self.node.send(peer, Session::WatchListRequest);
    }

    /// The windows `peer` last said could be watched, or `None` before it has
    /// said.
    pub fn windows_of(&self, peer: &DeviceId) -> Option<Vec<WindowInfo>> {
        lock(&self.windows).get(peer).cloned()
    }

    /// Where the watched computer's own pointer is on the picture for
    /// `watch`, along its width and height (0.0 to 1.0). `None` while it is
    /// off the picture or hidden, before that computer has said, and once it
    /// has gone quiet: a computer too old to say never does.
    pub fn pointer(&self, watch: u32) -> Option<(f64, f64)> {
        let (pointer, heard) = lock(&self.viewers).get(&watch)?.pointer?;
        (pointer.shown && heard.elapsed() < POINTER_FORGOTTEN)
            .then_some((f64::from(pointer.x), f64::from(pointer.y)))
    }

    /// Whether `peer` is told where this computer's pointer is on the
    /// pictures it watches: only a version that knows
    /// [`Session::WatchPointer`].
    fn knows_watch_pointer(&self, peer: &DeviceId) -> bool {
        self.node
            .connections()
            .iter()
            .any(|c| c.id == *peer && c.protocol >= deskmesh_proto::WATCH_POINTER_PROTOCOL)
    }

    pub fn is_live(&self, watch: u32) -> bool {
        lock(&self.viewers).contains_key(&watch)
    }

    pub fn stop(&self, watch: u32) {
        if let Some(viewer) = lock(&self.viewers).remove(&watch) {
            self.node.send(&viewer.peer, Session::WatchStop { watch });
        }
    }

    pub fn set_quality(&self, watch: u32, quality: WatchQuality) {
        if let Some(reply) = lock(&self.viewers)
            .get(&watch)
            .and_then(|v| v.reply.as_ref())
        {
            let _ = reply.send(VideoDown::Quality(quality));
        }
    }

    /// Takes the network events that are about Watch; hands back the rest.
    pub fn on_event(self: &Arc<Self>, event: NodeEvent) -> Option<NodeEvent> {
        match event {
            NodeEvent::Session {
                id,
                msg:
                    Session::WatchStart {
                        watch,
                        screen,
                        quality,
                    },
            } => self.start_source(id, watch, Target::Screen(screen), quality),
            NodeEvent::Session {
                id,
                msg:
                    Session::WatchStartWindow {
                        watch,
                        window,
                        quality,
                    },
            } => self.start_source(id, watch, Target::Window(window), quality),
            NodeEvent::Session {
                id,
                msg: Session::WatchListRequest,
            } => self.send_window_list(id),
            NodeEvent::Session {
                id,
                msg: Session::WatchList { windows },
            } => {
                let mut known = lock(&self.windows);
                // The Watch page asks every few seconds; only changes are news.
                if known.get(&id).map(Vec::len) != Some(windows.len()) {
                    note(format!("watch: {id:?} listed {} window(s)", windows.len()));
                }
                known.insert(id, windows);
            }
            NodeEvent::Session {
                id,
                msg: Session::WatchStop { watch },
            } => {
                let stopped = lock(&self.sources).remove(&(id, watch));
                if let Some((stop, _)) = stopped {
                    stop.notify_one();
                    self.tell_watched();
                }
            }
            NodeEvent::Session {
                id,
                msg: Session::WatchEnded { watch, reason },
            } => {
                let ours = lock(&self.viewers)
                    .get(&watch)
                    .is_some_and(|v| v.peer == id);
                if ours {
                    note(format!("watch {watch}: {id:?} ended it: {reason}"));
                    lock(&self.viewers).remove(&watch);
                    (self.sink)(watch, ViewerUpdate::Ended(reason));
                }
            }
            NodeEvent::Session {
                id,
                msg: Session::WatchPointer { watch, x, y, shown },
            } => {
                if let Some(viewer) = lock(&self.viewers).get_mut(&watch).filter(|v| v.peer == id) {
                    let pointer = Pointer {
                        x: x.clamp(0.0, 1.0),
                        y: y.clamp(0.0, 1.0),
                        shown,
                    };
                    viewer.pointer = Some((pointer, Instant::now()));
                }
            }
            NodeEvent::Video { id, watch, link } => self.start_viewer(id, watch, link),
            NodeEvent::Disconnected { id, name, reason } => {
                self.peer_gone(id, &name);
                return Some(NodeEvent::Disconnected { id, name, reason });
            }
            other => return Some(other),
        }
        None
    }

    fn peer_gone(&self, id: DeviceId, name: &str) {
        let ended: Vec<u32> = {
            let mut viewers = lock(&self.viewers);
            let ended = viewers
                .iter()
                .filter(|(_, v)| v.peer == id)
                .map(|(w, _)| *w)
                .collect::<Vec<_>>();
            for watch in &ended {
                viewers.remove(watch);
            }
            ended
        };
        for watch in ended {
            (self.sink)(watch, ViewerUpdate::Ended(format!("{name} disconnected.")));
        }
        lock(&self.sources).retain(|(peer, _), (stop, _)| {
            if *peer == id {
                stop.notify_one();
            }
            *peer != id
        });
        self.tell_watched();
        lock(&self.windows).remove(&id);
    }

    // The watched side.

    /// Answers [`Session::WatchListRequest`]. Listing can take macOS a moment,
    /// so it happens off the network's threads.
    fn send_window_list(self: &Arc<Self>, id: DeviceId) {
        if !lock(&self.listing).insert(id) {
            return;
        }
        let hub = Arc::clone(self);
        tokio::spawn(async move {
            let listed = tokio::task::spawn_blocking(deskmesh_watch::list_windows).await;
            lock(&hub.listing).remove(&id);
            let windows = match listed {
                Ok(Ok(windows)) => windows_to_send(windows),
                // Says nothing rather than an empty list, which would read as
                // "no windows open".
                Ok(Err(e)) => {
                    note(format!("watch: couldn't list windows for {id:?}: {e}"));
                    return;
                }
                Err(e) => {
                    note(format!("watch: listing windows for {id:?} failed: {e}"));
                    return;
                }
            };
            if changed_count(id, windows.len()) {
                note(format!("watch: sent {id:?} {} window(s)", windows.len()));
            }
            hub.node.send(&id, Session::WatchList { windows });
        });
    }

    fn start_source(
        self: &Arc<Self>,
        id: DeviceId,
        watch: u32,
        target: Target,
        quality: WatchQuality,
    ) {
        note(format!("watch {watch}: {id:?} asked for {target:?}"));
        let stop = Arc::new(Notify::new());
        lock(&self.sources).insert((id, watch), (Arc::clone(&stop), target));
        self.tell_watched();
        let hub = Arc::clone(self);
        tokio::spawn(async move {
            let result = hub.run_source(id, watch, target, quality, &stop).await;
            // Only this run's own entry: the watcher may have asked again
            // under the same number since.
            let ended = {
                let mut sources = lock(&hub.sources);
                let ours = sources
                    .get(&(id, watch))
                    .is_some_and(|(s, _)| Arc::ptr_eq(s, &stop));
                ours && sources.remove(&(id, watch)).is_some()
            };
            if ended {
                hub.tell_watched();
            }
            match result {
                Ok(()) => note(format!("watch {watch}: stopped for {id:?}")),
                Err(reason) => {
                    note(format!("watch {watch}: ended for {id:?}: {reason}"));
                    hub.node.send(&id, Session::WatchEnded { watch, reason });
                }
            }
        });
    }

    async fn run_source(
        &self,
        id: DeviceId,
        watch: u32,
        target: Target,
        quality: WatchQuality,
        stop: &Notify,
    ) -> Result<(), String> {
        let watched = target;
        let (target, scale) =
            capture_target(&self.screens, target).ok_or("That screen isn't connected any more.")?;
        let pump = Arc::new(Pump::new(quality));
        let mut capture = Some(start_capture(target, scale, quality, &pump).await?);
        note(format!("watch {watch}: capturing {target:?}"));
        let mut out = self
            .node
            .open_video(id, watch)
            .await
            .map_err(|e| format!("Couldn't open a connection for the pictures: {e}"))?;
        let mut reply_stream = out.replies().ok_or("no replies")?;
        // Read whole replies on their own: a read cut short when a picture
        // goes out first would lose half a message and misread the rest.
        let (reply_tx, mut replies) = mpsc::channel::<VideoDown>(64);
        let reader = tokio::spawn(async move {
            while let Ok(reply) = reply_stream.next().await {
                if reply_tx.send(reply).await.is_err() {
                    break;
                }
            }
        });
        let window = match target {
            CaptureTarget::Window(id) => Some(id),
            CaptureTarget::Screen { .. } => None,
        };
        let pointer_stop = Arc::new(AtomicBool::new(false));
        if self.knows_watch_pointer(&id)
            && let Some(area) = pointer_area(&self.screens, watched)
        {
            let (node, stop) = (self.node.clone(), Arc::clone(&pointer_stop));
            // Asking the system where things are may take it a moment, so
            // this keeps off the network's threads. Without a thread, the
            // watcher just doesn't hear of the pointer.
            let _ = std::thread::Builder::new()
                .name("watch-pointer".into())
                .spawn(move || tell_pointer(&node, id, watch, area, &stop));
        }

        let (frames, mut encoded) = mpsc::channel::<Result<VideoFrame, String>>(1);
        let encoder_pump = Arc::clone(&pump);
        let encoder = match std::thread::Builder::new()
            .name("watch-encoder".into())
            .spawn(move || encode_pictures(&encoder_pump, &frames))
        {
            Ok(encoder) => encoder,
            Err(e) => {
                pointer_stop.store(true, Ordering::Relaxed);
                reader.abort();
                return Err(e.to_string());
            }
        };

        // Where the system says why pictures stopped coming, or a watched
        // window is gone (its capture just goes quiet on macOS and Windows),
        // the watcher is told rather than left looking at the last picture.
        let mut check = tokio::time::interval(CHECK_ENDED_EVERY);
        check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let result = loop {
            tokio::select! {
                _ = check.tick() => {
                    if let Some(reason) = capture.as_ref().and_then(Capture::ended) {
                        break Err(reason);
                    }
                    if window.is_some_and(deskmesh_watch::window_closed) {
                        break Err("That window was closed.".into());
                    }
                }
                frame = encoded.recv() => match frame {
                    Some(Ok(frame)) => if let Err(e) = out.send(&frame).await {
                        break Err(format!("The pictures stopped: {e}"));
                    },
                    Some(Err(e)) => break Err(e),
                    None => break Ok(()),
                },
                reply = replies.recv() => match reply {
                    Some(VideoDown::Got { frame }) => pump.got(frame),
                    Some(VideoDown::Keyframe) => pump.keyframe.store(true, Ordering::Relaxed),
                    Some(VideoDown::Quality(new)) => {
                        let old = pump.set_quality(new);
                        let looks_different = (old.max_width, old.max_height, old.fps, old.show_pointer)
                            != (new.max_width, new.max_height, new.fps, new.show_pointer);
                        if looks_different {
                            drop(capture.take());
                            match start_capture(target, scale, new, &pump).await {
                                Ok(started) => capture = Some(started),
                                Err(e) => break Err(e),
                            }
                        }
                    }
                    // The watcher closed the window or went away.
                    None => break Ok(()),
                },
                () = stop.notified() => break Ok(()),
            }
        };
        pointer_stop.store(true, Ordering::Relaxed);
        reader.abort();
        drop(capture);
        pump.stop();
        // An encoder waiting to hand over a picture is let go, or it would
        // wait for ever and the join below with it.
        drop(encoded);
        out.close();
        let _ = tokio::task::spawn_blocking(move || encoder.join()).await;
        result
    }

    // The watching side.

    fn start_viewer(&self, id: DeviceId, watch: u32, link: VideoLink) {
        let (mut input, mut reply) = link.split();
        let (replies, mut to_send) = mpsc::unbounded_channel();
        {
            let mut viewers = lock(&self.viewers);
            match viewers.get_mut(&watch) {
                Some(viewer) if viewer.peer == id => viewer.reply = Some(replies.clone()),
                _ => {
                    input.close();
                    return;
                }
            }
        }
        let sink = Arc::clone(&self.sink);
        let (to_decode, decode_queue) =
            std::sync::mpsc::sync_channel::<VideoFrame>(IN_FLIGHT as usize + 1);
        let decoder_replies = replies.clone();
        let decoder_sink = Arc::clone(&sink);
        let decoder = std::thread::Builder::new()
            .name("watch-decoder".into())
            .spawn(move || decode_pictures(watch, &decode_queue, &decoder_replies, &decoder_sink));
        if decoder.is_err() {
            input.close();
            return;
        }
        tokio::spawn(async move {
            while let Some(msg) = to_send.recv().await {
                if reply.send(&msg).await.is_err() {
                    break;
                }
            }
        });
        tokio::spawn(async move {
            let (mut frames, mut bytes, mut since) = (0u32, 0usize, Instant::now());
            while let Ok(frame) = input.next().await {
                frames += 1;
                bytes += frame.data.len();
                if to_decode.try_send(frame).is_err() {
                    // Behind already: this picture is lost, so the next whole
                    // one is needed.
                    let _ = replies.send(VideoDown::Keyframe);
                }
                if since.elapsed() >= STATS_EVERY {
                    let seconds = since.elapsed().as_secs_f32();
                    sink(
                        watch,
                        ViewerUpdate::Stats {
                            fps: frames as f32 / seconds,
                            kbps: (bytes as f32 * 8.0 / 1000.0 / seconds) as u32,
                            round_trip: input.round_trip(),
                        },
                    );
                    (frames, bytes, since) = (0, 0, Instant::now());
                }
            }
        });
    }
}

/// Between the capture, the encoder and the network on the watched side.
struct Pump {
    latest: Mutex<Option<Picture>>,
    wake: Condvar,
    /// The newest picture the watcher said it showed.
    acked: AtomicU32,
    keyframe: AtomicBool,
    stopped: AtomicBool,
    quality: Mutex<WatchQuality>,
}

impl Pump {
    fn new(quality: WatchQuality) -> Self {
        Self {
            latest: Mutex::new(None),
            wake: Condvar::new(),
            acked: AtomicU32::new(0),
            keyframe: AtomicBool::new(true),
            stopped: AtomicBool::new(false),
            quality: Mutex::new(quality),
        }
    }

    fn put(&self, picture: Picture) {
        *lock(&self.latest) = Some(picture);
        self.wake.notify_one();
    }

    fn got(&self, frame: u32) {
        self.acked.fetch_max(frame, Ordering::Relaxed);
        self.wake.notify_one();
    }

    fn set_quality(&self, quality: WatchQuality) -> WatchQuality {
        let old = std::mem::replace(&mut *lock(&self.quality), quality);
        self.keyframe.store(true, Ordering::Relaxed);
        self.wake.notify_one();
        old
    }

    fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
        self.wake.notify_one();
    }

    /// The newest picture, once there is one and room for it on the way.
    fn next(&self, sent: u32) -> Option<Picture> {
        let mut latest = lock(&self.latest);
        loop {
            if self.stopped.load(Ordering::Relaxed) {
                return None;
            }
            let room = sent.wrapping_sub(self.acked.load(Ordering::Relaxed)) < IN_FLIGHT;
            if room && let Some(picture) = latest.take() {
                return Some(picture);
            }
            latest = self
                .wake
                .wait_timeout(latest, Duration::from_millis(250))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

fn settings_for(quality: WatchQuality) -> Settings {
    Settings {
        bitrate: quality.kbps.clamp(300, 50_000) * 1000,
        fps: f32::from(quality.fps.clamp(1, 60)),
    }
}

/// What to capture for `target`, and at what scale. A window may sit on any
/// screen, so it takes the sharpest one's scale; a picture too big for that
/// is made smaller anyway.
fn capture_target(screens: &[Screen], target: Target) -> Option<(CaptureTarget, f64)> {
    match target {
        Target::Screen(i) => screens
            .get(i as usize)
            .map(|s| (CaptureTarget::Screen { origin: (s.x, s.y) }, s.scale)),
        Target::Window(id) => Some((
            CaptureTarget::Window(id),
            screens.iter().map(|s| s.scale).fold(1.0, f64::max),
        )),
    }
}

/// What the watched pointer is measured against: a screen's place, which
/// stays put, or a window, which may move.
#[derive(Debug, Clone, Copy, PartialEq)]
enum PointerArea {
    /// x, y, width and height in desktop coordinates.
    Fixed((f64, f64, f64, f64)),
    Window(u64),
}

fn pointer_area(screens: &[Screen], target: Target) -> Option<PointerArea> {
    match target {
        Target::Screen(i) => screens
            .get(i as usize)
            .map(|s| PointerArea::Fixed((s.x, s.y, s.width, s.height))),
        Target::Window(id) => Some(PointerArea::Window(id)),
    }
}

/// Where `pointer` is on `area` (x, y, width and height, in the same desktop
/// coordinates), along its width and height and kept to 0.0 to 1.0, and
/// whether it's on it at all. The right and bottom edges belong to whatever
/// is next.
fn pointer_fraction(area: (f64, f64, f64, f64), pointer: (f64, f64)) -> Pointer {
    let (left, top, width, height) = area;
    if !(width > 0.0 && height > 0.0) {
        return Pointer {
            x: 0.0,
            y: 0.0,
            shown: false,
        };
    }
    let x = (pointer.0 - left) / width;
    let y = (pointer.1 - top) / height;
    Pointer {
        x: x.clamp(0.0, 1.0) as f32,
        y: y.clamp(0.0, 1.0) as f32,
        shown: (0.0..1.0).contains(&x) && (0.0..1.0).contains(&y),
    }
}

/// Decides when the watcher is told where the pointer is: when it moves, when
/// it comes onto the picture or leaves it, and now and then while it is still.
#[derive(Default)]
struct PointerTeller {
    told: Option<(Pointer, Instant)>,
}

impl PointerTeller {
    /// What to tell now the pointer is `seen`, if anything. `None` seen means
    /// the system can't say; a pointer last told as shown is then told gone.
    fn next(&mut self, now: Instant, seen: Option<Pointer>) -> Option<Pointer> {
        let seen = match (seen, self.told) {
            (Some(seen), _) => seen,
            (None, Some((last, _))) if last.shown => Pointer {
                shown: false,
                ..last
            },
            (None, _) => return None,
        };
        let tell = match self.told {
            None => true,
            Some((last, at)) => {
                last.shown != seen.shown
                    || (seen.shown
                        && ((last.x - seen.x).abs() > POINTER_STEP
                            || (last.y - seen.y).abs() > POINTER_STEP
                            || now.duration_since(at) >= POINTER_STILL_EVERY))
            }
        };
        tell.then(|| {
            self.told = Some((seen, now));
            seen
        })
    }
}

/// Tells `peer` where this computer's pointer is on the picture for `watch`,
/// until `stop`. Where the system never says (Wayland), nothing is sent.
fn tell_pointer(node: &Node, peer: DeviceId, watch: u32, area: PointerArea, stop: &AtomicBool) {
    let mut teller = PointerTeller::default();
    let (mut frame, mut looks) = (None, 0u32);
    let mut ever_known = false;
    while !stop.load(Ordering::Relaxed) {
        let area = match area {
            PointerArea::Fixed(area) => Some(area),
            PointerArea::Window(id) => {
                if looks.is_multiple_of(FRAME_EVERY) {
                    frame = deskmesh_watch::window_frame(id);
                }
                frame
            }
        };
        looks = looks.wrapping_add(1);
        let at = deskmesh_platform::pointer_now();
        ever_known |= at.is_some();
        // A window minimized or hidden shows no pointer.
        let seen = at.map(|at| {
            area.map_or(
                Pointer {
                    x: 0.0,
                    y: 0.0,
                    shown: false,
                },
                |area| pointer_fraction(area, at),
            )
        });
        if let Some(Pointer { x, y, shown }) = teller.next(Instant::now(), seen)
            && !node.send(&peer, Session::WatchPointer { watch, x, y, shown })
        {
            break;
        }
        std::thread::sleep(if ever_known {
            POINTER_EVERY
        } else {
            POINTER_UNKNOWN_EVERY
        });
    }
}

/// The list as it goes to the watcher: a sensible length, titles cut short.
fn windows_to_send(windows: Vec<ShareableWindow>) -> Vec<WindowInfo> {
    windows
        .into_iter()
        .take(MOST_WINDOWS)
        .map(|w| WindowInfo {
            id: w.id,
            app: w.app.chars().take(LONGEST_TITLE).collect(),
            title: w.title.chars().take(LONGEST_TITLE).collect(),
            width: w.width,
            height: w.height,
        })
        .collect()
}

async fn start_capture(
    target: CaptureTarget,
    scale: f64,
    quality: WatchQuality,
    pump: &Arc<Pump>,
) -> Result<Capture, String> {
    let options = CaptureOptions {
        target,
        scale,
        max_size: (
            usize::from(quality.max_width),
            usize::from(quality.max_height),
        ),
        fps: u32::from(quality.fps.clamp(1, 60)),
        show_pointer: quality.show_pointer,
    };
    let pump = Arc::clone(pump);
    // macOS may take a moment to answer, and asks the user the first time.
    tokio::task::spawn_blocking(move || {
        Capture::start(&options, Box::new(move |picture| pump.put(picture)))
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

fn encode_pictures(pump: &Pump, frames: &mpsc::Sender<Result<VideoFrame, String>>) {
    let mut encoder = match VideoEncoder::new(settings_for(*lock(&pump.quality))) {
        Ok(encoder) => encoder,
        Err(e) => {
            let _ = frames.blocking_send(Err(e.to_string()));
            return;
        }
    };
    let mut sent = 0u32;
    while let Some(picture) = pump.next(sent) {
        let settings = settings_for(*lock(&pump.quality));
        if let Err(e) = encoder.set(settings) {
            let _ = frames.blocking_send(Err(e.to_string()));
            return;
        }
        let keyframe = pump.keyframe.swap(false, Ordering::Relaxed);
        match encoder.encode(&picture, keyframe) {
            Ok(Some(encoded)) => {
                sent = sent.wrapping_add(1);
                let frame = VideoFrame {
                    number: sent,
                    keyframe: encoded.keyframe,
                    data: encoded.data,
                };
                if frames.blocking_send(Ok(frame)).is_err() {
                    return;
                }
            }
            Ok(None) => {}
            Err(e) => {
                let _ = frames.blocking_send(Err(e.to_string()));
                return;
            }
        }
    }
}

fn decode_pictures(
    watch: u32,
    queue: &std::sync::mpsc::Receiver<VideoFrame>,
    replies: &mpsc::UnboundedSender<VideoDown>,
    sink: &ViewerSink,
) {
    let Ok(mut decoder) = VideoDecoder::new() else {
        sink(
            watch,
            ViewerUpdate::Ended("Pictures can't be shown on this computer.".into()),
        );
        return;
    };
    // Until a whole picture comes, the ones after it can't be shown.
    let mut need_whole = true;
    while let Ok(frame) = queue.recv() {
        let _ = replies.send(VideoDown::Got {
            frame: frame.number,
        });
        if need_whole && !frame.keyframe {
            continue;
        }
        match decoder.decode(&frame.data) {
            Ok(Some(rgb)) => {
                need_whole = false;
                let buffer = SharedPixelBuffer::<Rgb8Pixel>::clone_from_slice(
                    &rgb.pixels,
                    rgb.width as u32,
                    rgb.height as u32,
                );
                sink(watch, ViewerUpdate::Picture(buffer));
            }
            Ok(None) => {}
            Err(_) => {
                need_whole = true;
                let _ = replies.send(VideoDown::Keyframe);
            }
        }
    }
}

/// Whether the number of windows listed for `id` differs from last time, so
/// the log tells of changes only, not of every list the Watch page asks for.
fn changed_count(id: DeviceId, count: usize) -> bool {
    static SENT: Mutex<Option<HashMap<DeviceId, usize>>> = Mutex::new(None);
    let mut sent = SENT.lock().unwrap_or_else(PoisonError::into_inner);
    sent.get_or_insert_with(HashMap::new).insert(id, count) != Some(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(x: f64, scale: f64) -> Screen {
        Screen {
            x,
            y: 0.0,
            width: 1920.0,
            height: 1080.0,
            scale,
            primary: x == 0.0,
        }
    }

    #[test]
    fn a_screen_is_captured_by_its_place_and_a_window_at_the_sharpest_scale() {
        let screens = [screen(0.0, 1.0), screen(1920.0, 2.0)];
        assert_eq!(
            capture_target(&screens, Target::Screen(1)),
            Some((
                CaptureTarget::Screen {
                    origin: (1920.0, 0.0)
                },
                2.0
            ))
        );
        assert_eq!(capture_target(&screens, Target::Screen(2)), None);
        assert_eq!(
            capture_target(&screens, Target::Window(42)),
            Some((CaptureTarget::Window(42), 2.0))
        );
    }

    #[test]
    fn the_window_list_stays_a_sensible_size() {
        let windows = (0..100)
            .map(|id| ShareableWindow {
                id,
                app: "Notes".into(),
                title: "x".repeat(500),
                width: 800,
                height: 600,
            })
            .collect();
        let sent = windows_to_send(windows);
        assert_eq!(sent.len(), MOST_WINDOWS);
        assert_eq!(sent[0].title.chars().count(), LONGEST_TITLE);
        assert_eq!(sent[0].app, "Notes");
    }

    fn at(x: f32, y: f32, shown: bool) -> Pointer {
        Pointer { x, y, shown }
    }

    #[test]
    fn the_pointer_is_measured_from_the_watched_screens_own_corner() {
        let screens = [screen(0.0, 1.0), screen(1920.0, 2.0)];
        let Some(PointerArea::Fixed(area)) = pointer_area(&screens, Target::Screen(1)) else {
            panic!("a screen stays put");
        };
        assert_eq!(
            pointer_fraction(area, (1920.0 + 480.0, 270.0)),
            at(0.25, 0.25, true)
        );
        assert_eq!(pointer_fraction(area, (1920.0, 0.0)), at(0.0, 0.0, true));
        // On the screen beside it: off this picture, kept to its edge.
        assert_eq!(pointer_fraction(area, (960.0, 540.0)), at(0.0, 0.5, false));
        // The right edge is the next screen's.
        assert_eq!(pointer_fraction(area, (3840.0, 540.0)), at(1.0, 0.5, false));
        assert_eq!(pointer_area(&screens, Target::Screen(2)), None);
    }

    #[test]
    fn the_pointer_is_measured_on_a_window_where_it_is_now() {
        assert_eq!(
            pointer_area(&[], Target::Window(42)),
            Some(PointerArea::Window(42))
        );
        // A window at -200,100 on a screen left of the main one, 800 by 400.
        let frame = (-200.0, 100.0, 800.0, 400.0);
        assert_eq!(pointer_fraction(frame, (200.0, 400.0)), at(0.5, 0.75, true));
        assert_eq!(pointer_fraction(frame, (700.0, 50.0)), at(1.0, 0.0, false));
        assert_eq!(
            pointer_fraction((0.0, 0.0, 0.0, 10.0), (0.0, 0.0)),
            at(0.0, 0.0, false),
            "a window with no size shows no pointer"
        );
    }

    #[test]
    fn the_same_spot_reads_the_same_whatever_the_screens_scale() {
        // Points on a Retina screen and pixels on an ordinary one: the screen
        // and the pointer are in the same units either way.
        let sharp = screen(0.0, 2.0);
        let plain = screen(0.0, 1.0);
        for s in [sharp, plain] {
            assert_eq!(
                pointer_fraction((s.x, s.y, s.width, s.height), (1440.0, 810.0)),
                at(0.75, 0.75, true)
            );
        }
    }

    #[test]
    fn the_pointer_is_told_when_it_moves_or_leaves_and_now_and_then_when_still() {
        let start = Instant::now();
        let mut teller = PointerTeller::default();
        assert_eq!(teller.next(start, None), None, "never known: nothing");
        let here = at(0.5, 0.5, true);
        assert_eq!(teller.next(start, Some(here)), Some(here));
        let soon = start + Duration::from_millis(33);
        assert_eq!(teller.next(soon, Some(here)), None, "not moved");
        let moved = at(0.6, 0.5, true);
        assert_eq!(teller.next(soon, Some(moved)), Some(moved));
        let later = soon + POINTER_STILL_EVERY;
        assert_eq!(teller.next(later, Some(moved)), Some(moved), "still there");
        let off = at(1.0, 0.5, false);
        assert_eq!(teller.next(later, Some(off)), Some(off));
        let further = at(1.0, 0.2, false);
        assert_eq!(
            teller.next(later + POINTER_STILL_EVERY, Some(further)),
            None,
            "moves off the picture don't matter"
        );
        teller.next(later, Some(here));
        assert_eq!(
            teller.next(later, None),
            Some(at(0.5, 0.5, false)),
            "lost track of it: gone"
        );
        assert_eq!(teller.next(later, None), None);
    }

    fn test_node(name: &str) -> (Node, std::path::PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("deskmesh-watch-test-{name}-{}", std::process::id()));
        let (node, _events) = Node::start(deskmesh_net::NodeConfig {
            dir: dir.clone(),
            port: 0,
            device: deskmesh_proto::DeviceInfo {
                name: "This computer".into(),
                os: "macOS".into(),
                app_version: String::new(),
                screens: Vec::new(),
            },
            discovery: false,
        })
        .unwrap();
        (node, dir)
    }

    #[tokio::test]
    async fn the_watched_pointer_is_kept_for_its_watch() {
        let (node, dir) = test_node("pointer");
        let hub = WatchHub::new(node.clone(), Vec::new(), Arc::new(|_, _| {}));
        let other = DeviceId::of_certificate(b"the other computer");
        let stranger = DeviceId::of_certificate(b"someone else");
        lock(&hub.viewers).insert(
            5,
            Viewer {
                peer: other,
                target: Target::Screen(0),
                reply: None,
                pointer: None,
            },
        );
        assert_eq!(hub.pointer(5), None, "nothing said yet");
        let said = |id, x, y, shown| {
            hub.on_event(NodeEvent::Session {
                id,
                msg: Session::WatchPointer {
                    watch: 5,
                    x,
                    y,
                    shown,
                },
            })
        };
        assert!(said(other, 0.25, 0.5, true).is_none(), "Watch takes it");
        assert_eq!(hub.pointer(5), Some((0.25, 0.5)));
        said(stranger, 0.75, 0.75, true);
        assert_eq!(hub.pointer(5), Some((0.25, 0.5)), "only its own computer");
        said(other, 1.0, 0.5, false);
        assert_eq!(hub.pointer(5), None, "off the picture");
        said(other, 0.5, 0.5, true);
        assert_eq!(hub.pointer(6), None, "no such watch");
        if let Some(viewer) = lock(&hub.viewers).get_mut(&5) {
            let heard = viewer.pointer.as_mut().unwrap();
            heard.1 = Instant::now()
                .checked_sub(POINTER_FORGOTTEN)
                .unwrap_or(heard.1);
        }
        assert_eq!(hub.pointer(5), None, "gone quiet");
        node.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_window_list_is_kept_until_its_computer_goes() {
        let dir = std::env::temp_dir().join(format!("deskmesh-watch-test-{}", std::process::id()));
        let (node, _events) = Node::start(deskmesh_net::NodeConfig {
            dir: dir.clone(),
            port: 0,
            device: deskmesh_proto::DeviceInfo {
                name: "This computer".into(),
                os: "macOS".into(),
                app_version: String::new(),
                screens: Vec::new(),
            },
            discovery: false,
        })
        .unwrap();
        let hub = WatchHub::new(node.clone(), Vec::new(), Arc::new(|_, _| {}));
        let other = DeviceId::of_certificate(b"the other computer");
        assert_eq!(hub.windows_of(&other), None, "nothing said yet");
        let windows = vec![WindowInfo {
            id: 7,
            app: "Mail".into(),
            title: "Inbox".into(),
            width: 900,
            height: 700,
        }];
        let taken = hub.on_event(NodeEvent::Session {
            id: other,
            msg: Session::WatchList {
                windows: windows.clone(),
            },
        });
        assert!(taken.is_none(), "Watch takes its own messages");
        assert_eq!(hub.windows_of(&other), Some(windows));
        let leave = hub.on_event(NodeEvent::Session {
            id: other,
            msg: Session::Leave,
        });
        assert!(leave.is_some(), "and hands back the rest");
        let gone = hub.on_event(NodeEvent::Disconnected {
            id: other,
            name: "Other".into(),
            reason: "test".into(),
        });
        assert!(gone.is_some(), "others need to hear of it too");
        assert_eq!(hub.windows_of(&other), None);
        node.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }
}
