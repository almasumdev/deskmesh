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
        lock(&self.viewers).insert(
            watch,
            Viewer {
                peer,
                target,
                reply: None,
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

    /// Whether the window for `watch` may send input from itself: the
    /// computer it shows takes that.
    pub fn takes_view_input(&self, watch: u32) -> bool {
        lock(&self.viewers)
            .get(&watch)
            .is_some_and(|v| self.node.takes_view_input(&v.peer))
    }

    /// The system of the computer the window for `watch` shows.
    pub fn peer_os(&self, watch: u32) -> Option<deskmesh_core::Os> {
        let peer = lock(&self.viewers).get(&watch).map(|v| v.peer)?;
        self.node
            .connections()
            .into_iter()
            .find(|c| c.id == peer)
            .map(|c| deskmesh_core::Os::from_name(&c.device.os))
    }

    /// Sends input from the window for `watch` to the computer it shows,
    /// if that computer takes it. Only [`Session::is_view_input`] messages
    /// for that same watch go.
    pub fn send_view_input(&self, msg: Session) -> bool {
        let Some(watch) = msg.view_input_watch() else {
            return false;
        };
        let Some(peer) = lock(&self.viewers).get(&watch).map(|v| v.peer) else {
            return false;
        };
        self.node.takes_view_input(&peer) && self.node.send(&peer, msg)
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

    /// Whether the pointer can go into a picture of one of `peer`'s windows:
    /// only a version that knows [`Session::EnterWindowView`] can put it there.
    pub fn can_point_into_windows(&self, peer: &DeviceId) -> bool {
        self.node
            .connections()
            .iter()
            .any(|c| c.id == *peer && c.protocol >= deskmesh_proto::WINDOW_VIEW_PROTOCOL)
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
                lock(&self.windows).insert(id, windows);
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
                    lock(&self.viewers).remove(&watch);
                    (self.sink)(watch, ViewerUpdate::Ended(reason));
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
                _ => return,
            };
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
            if let Err(reason) = result {
                hub.node.send(&id, Session::WatchEnded { watch, reason });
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
        let (target, scale) =
            capture_target(&self.screens, target).ok_or("That screen isn't connected any more.")?;
        let pump = Arc::new(Pump::new(quality));
        let mut capture = Some(start_capture(target, scale, quality, &pump).await?);
        let mut out = self
            .node
            .open_video(id, watch)
            .await
            .map_err(|e| format!("Couldn't open a connection for the pictures: {e}"))?;
        let mut replies = out.replies().ok_or("no replies")?;
        let window = match target {
            CaptureTarget::Window(id) => Some(id),
            CaptureTarget::Screen { .. } => None,
        };

        let (frames, mut encoded) = mpsc::channel::<Result<VideoFrame, String>>(1);
        let encoder_pump = Arc::clone(&pump);
        let encoder = std::thread::Builder::new()
            .name("watch-encoder".into())
            .spawn(move || encode_pictures(&encoder_pump, &frames))
            .map_err(|e| e.to_string())?;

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
                reply = replies.next() => match reply {
                    Ok(VideoDown::Got { frame }) => pump.got(frame),
                    Ok(VideoDown::Keyframe) => pump.keyframe.store(true, Ordering::Relaxed),
                    Ok(VideoDown::Quality(new)) => {
                        let old = pump.set_quality(new);
                        let looks_different = (old.max_width, old.max_height, old.fps, old.show_pointer)
                            != (new.max_width, new.max_height, new.fps, new.show_pointer);
                        if looks_different {
                            drop(capture.take());
                            capture = Some(start_capture(target, scale, new, &pump).await?);
                        }
                    }
                    // The watcher closed the window or went away.
                    Err(_) => break Ok(()),
                },
                () = stop.notified() => break Ok(()),
            }
        };
        drop(capture);
        pump.stop();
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
