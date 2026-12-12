//! Watch: seeing another computer's screen in a window here, and letting other
//! computers see this one's.
//!
//! The watcher asks with [`Session::WatchStart`]; the watched computer opens
//! a connection of its own and sends compressed pictures on it. It keeps at
//! most [`IN_FLIGHT`] pictures on the way: on a slow network the watcher gets
//! fewer pictures, never late ones, and the pointer's packets never wait
//! behind a pile of video.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use deskmesh_net::{DeviceId, Node, NodeEvent, VideoFrame, VideoLink};
use deskmesh_proto::{Screen, Session, VideoDown, WatchQuality};
use deskmesh_watch::{Capture, CaptureOptions, Picture, Settings, VideoDecoder, VideoEncoder};
use slint::{Rgb8Pixel, SharedPixelBuffer};
use tokio::sync::{Notify, mpsc};

/// Pictures sent but not yet shown on the other side.
const IN_FLIGHT: u32 = 2;
/// How often the watcher hears how it's going.
const STATS_EVERY: Duration = Duration::from_secs(1);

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
    sources: Mutex<HashMap<(DeviceId, u32), Arc<Notify>>>,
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
        })
    }

    /// Starts watching `screen` of `peer`; pictures go to the sink under the
    /// number this returns.
    pub fn watch(&self, peer: DeviceId, screen: u32, quality: WatchQuality) -> u32 {
        let watch = self.next_watch.fetch_add(1, Ordering::Relaxed);
        lock(&self.viewers).insert(watch, Viewer { peer, reply: None });
        if !self.node.send(
            &peer,
            Session::WatchStart {
                watch,
                screen,
                quality,
            },
        ) {
            lock(&self.viewers).remove(&watch);
            (self.sink)(
                watch,
                ViewerUpdate::Ended("That computer isn't connected.".into()),
            );
        }
        watch
    }

    /// Whether pictures of `peer` are coming or asked for.
    pub fn watching(&self, peer: &DeviceId) -> bool {
        lock(&self.viewers).values().any(|v| v.peer == *peer)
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
            } => self.start_source(id, watch, screen, quality),
            NodeEvent::Session {
                id,
                msg: Session::WatchStop { watch },
            } => {
                if let Some(stop) = lock(&self.sources).remove(&(id, watch)) {
                    stop.notify_one();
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
        lock(&self.sources).retain(|(peer, _), stop| {
            if *peer == id {
                stop.notify_one();
            }
            *peer != id
        });
    }

    // The watched side.

    fn start_source(
        self: &Arc<Self>,
        id: DeviceId,
        watch: u32,
        screen: u32,
        quality: WatchQuality,
    ) {
        let stop = Arc::new(Notify::new());
        lock(&self.sources).insert((id, watch), Arc::clone(&stop));
        let hub = Arc::clone(self);
        tokio::spawn(async move {
            let result = hub.run_source(id, watch, screen, quality, &stop).await;
            lock(&hub.sources).remove(&(id, watch));
            if let Err(reason) = result {
                hub.node.send(&id, Session::WatchEnded { watch, reason });
            }
        });
    }

    async fn run_source(
        &self,
        id: DeviceId,
        watch: u32,
        screen: u32,
        quality: WatchQuality,
        stop: &Notify,
    ) -> Result<(), String> {
        let screen = self
            .screens
            .get(screen as usize)
            .cloned()
            .ok_or("That screen isn't connected any more.")?;
        let pump = Arc::new(Pump::new(quality));
        let mut capture = Some(start_capture(&screen, quality, &pump).await?);
        let mut out = self
            .node
            .open_video(id, watch)
            .await
            .map_err(|e| format!("Couldn't open a connection for the pictures: {e}"))?;
        let mut replies = out.replies().ok_or("no replies")?;

        let (frames, mut encoded) = mpsc::channel::<Result<VideoFrame, String>>(1);
        let encoder_pump = Arc::clone(&pump);
        let encoder = std::thread::Builder::new()
            .name("watch-encoder".into())
            .spawn(move || encode_pictures(&encoder_pump, &frames))
            .map_err(|e| e.to_string())?;

        let result = loop {
            tokio::select! {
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
                            capture = Some(start_capture(&screen, new, &pump).await?);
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

async fn start_capture(
    screen: &Screen,
    quality: WatchQuality,
    pump: &Arc<Pump>,
) -> Result<Capture, String> {
    let options = CaptureOptions {
        screen_origin: (screen.x, screen.y),
        scale: screen.scale,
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
