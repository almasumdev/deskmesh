//! Screen pictures on Linux. Wayland and X11 sessions work very differently:
//!
//! - Wayland: programs can't read the screen themselves. The desktop's portal
//!   asks the user which screens to share, then sends pictures over PipeWire.
//!   Its "remember this" answer is kept, so it asks only once.
//! - X11: any program may read the screen, so pictures are copied from the
//!   root window at the asked rate, through shared memory where the X server
//!   offers it.

use std::time::{Duration, Instant};

use super::{CaptureOptions, OnFrame, fit_within};
use crate::{Picture, Result, WatchError};

/// Wayland sessions also answer on an X11 connection for older apps, but that
/// only sees those apps' windows, not the screen.
fn wayland_session() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
        || std::env::var("XDG_SESSION_TYPE").is_ok_and(|s| s.eq_ignore_ascii_case("wayland"))
}

/// Held only to be dropped: that's what stops it.
pub enum Capture {
    Wayland { _capture: wayland::Capture },
    X11 { _capture: x11::Capture },
}

impl Capture {
    pub fn start(options: &CaptureOptions, on_frame: OnFrame) -> Result<Self> {
        if screen_origin(options).is_none() {
            return Err(WatchError(
                "Watching a single window of a Linux computer isn't possible yet".into(),
            ));
        }
        if wayland_session() {
            wayland::Capture::start(options, on_frame).map(|c| Self::Wayland { _capture: c })
        } else {
            x11::Capture::start(options, on_frame).map(|c| Self::X11 { _capture: c })
        }
    }
}

/// The top left of the screen asked for, or `None` for a single window.
fn screen_origin(options: &CaptureOptions) -> Option<(f64, f64)> {
    match options.target {
        super::CaptureTarget::Screen { origin } => Some(origin),
        super::CaptureTarget::Window(_) => None,
    }
}

/// Whether this session offers a way to read the screen.
pub fn can_be_watched() -> bool {
    if wayland_session() {
        wayland::available()
    } else {
        x11::available()
    }
}

/// Whether watching can start without the desktop asking the user. On Wayland
/// that's once the user has said yes and the desktop gave a token for it.
pub fn has_permission() -> bool {
    if wayland_session() {
        wayland::token_file().exists()
    } else {
        x11::available()
    }
}

/// Where a window is now, in the desktop's coordinates. Single windows can't
/// be watched here yet, so never known.
pub fn window_frame(_id: u64) -> Option<(f64, f64, f64, f64)> {
    None
}

/// Where blue, green and red sit in each four-byte pixel. The fourth byte is
/// unused or alpha, and either way ignored: the screen is opaque.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Order {
    b: usize,
    g: usize,
    r: usize,
}

const BGRX: Order = Order { b: 0, g: 1, r: 2 };
const RGBX: Order = Order { r: 0, g: 1, b: 2 };
const XRGB: Order = Order { r: 1, g: 2, b: 3 };
const XBGR: Order = Order { b: 1, g: 2, r: 3 };

/// One captured picture as the system gave it.
#[derive(Clone, Copy)]
struct Frame<'a> {
    bytes: &'a [u8],
    width: usize,
    height: usize,
    /// Bytes from the start of one row to the next, padding included.
    stride: usize,
    order: Order,
}

impl Frame<'_> {
    fn is_whole(&self) -> bool {
        self.width > 0
            && self.height > 0
            && self.stride >= self.width * 4
            && self.bytes.len() >= self.stride * (self.height - 1) + self.width * 4
    }
}

/// Turns a captured picture into one for the encoder, no bigger than
/// `max_size`. `scratch` is reused between pictures to save allocating.
fn picture_from(frame: Frame, max_size: (usize, usize), scratch: &mut Vec<u8>) -> Option<Picture> {
    if !frame.is_whole() {
        return None;
    }
    let size = fit_within(frame.width, frame.height, max_size);
    if frame.order == BGRX && size == (frame.width & !1, frame.height & !1) {
        // Already what the encoder takes: no copy.
        return Picture::from_bgra(frame.bytes, frame.width, frame.height, frame.stride).ok();
    }
    shrink_to_bgra(frame, size, scratch);
    Picture::from_bgra(scratch, size.0, size.1, size.0 * 4).ok()
}

/// Copies a picture into packed blue, green, red, alpha bytes at `size`, each
/// new pixel the average of the ones it covers. At the same size it only puts
/// the colours in order.
fn shrink_to_bgra(frame: Frame, size: (usize, usize), out: &mut Vec<u8>) {
    let (width, height) = size;
    out.clear();
    out.resize(width * height * 4, 255);
    // The source columns or rows each new one covers, at least one each.
    let spans = |from: usize, to: usize| -> Vec<(usize, usize)> {
        (0..to)
            .map(|i| {
                let start = (i * from / to).min(from - 1);
                let end = ((i + 1) * from / to).clamp(start + 1, from);
                (start, end)
            })
            .collect()
    };
    let columns = spans(frame.width, width);
    let rows = spans(frame.height, height);
    let Order { b, g, r } = frame.order;
    for (row, &(top, bottom)) in rows.iter().enumerate() {
        for (column, &(left, right)) in columns.iter().enumerate() {
            let (mut blue, mut green, mut red) = (0u32, 0u32, 0u32);
            for y in top..bottom {
                let start = y * frame.stride;
                for pixel in frame.bytes[start + left * 4..start + right * 4]
                    .as_chunks::<4>()
                    .0
                {
                    blue += u32::from(pixel[b]);
                    green += u32::from(pixel[g]);
                    red += u32::from(pixel[r]);
                }
            }
            let count = ((bottom - top) * (right - left)) as u32;
            let at = (row * width + column) * 4;
            out[at] = (blue / count) as u8;
            out[at + 1] = (green / count) as u8;
            out[at + 2] = (red / count) as u8;
        }
    }
}

/// Lets through at most so many pictures a second, evenly spread, for a
/// source that sends more.
struct Pacer {
    every: Duration,
    /// When the next picture is due.
    next: Option<Instant>,
}

impl Pacer {
    fn new(fps: u32) -> Self {
        Self {
            every: Duration::from_secs_f64(1.0 / f64::from(fps.max(1))),
            next: None,
        }
    }

    /// Whether a picture that came at `now` should be kept.
    fn take(&mut self, now: Instant) -> bool {
        // A little early still counts, or timing jitter would turn 30 of 60
        // into 20.
        if let Some(next) = self.next
            && now + self.every / 4 < next
        {
            return false;
        }
        // After a quiet spell, count from now rather than catching up.
        let on_time = self.next.filter(|next| *next + self.every > now);
        self.next = Some(on_time.unwrap_or(now) + self.every);
        true
    }
}

/// Which of the shared screens is the one at `origin`. `None` if the desktop
/// placed them all elsewhere; without any places, the first is taken.
fn pick_stream(positions: &[Option<(i32, i32)>], origin: (f64, f64)) -> Option<usize> {
    let near = |(x, y): (i32, i32)| {
        (f64::from(x) - origin.0).abs() < 1.0 && (f64::from(y) - origin.1).abs() < 1.0
    };
    if let Some(index) = positions.iter().position(|p| p.is_some_and(near)) {
        return Some(index);
    }
    (!positions.is_empty() && positions.iter().all(Option::is_none)).then_some(0)
}

/// The pointer's picture, premultiplied alpha, red, green, blue in each `u32`
/// as X gives it, placed with its top left at `left`, `top` on the screen.
struct Pointer<'a> {
    pixels: &'a [u32],
    width: usize,
    height: usize,
    left: i32,
    top: i32,
}

/// Draws the pointer over a captured picture with no row padding.
fn draw_pointer(bytes: &mut [u8], width: usize, height: usize, order: Order, pointer: &Pointer) {
    let (screen_w, screen_h) = (width as i32, height as i32);
    for (row, line) in pointer.pixels.chunks(pointer.width.max(1)).enumerate() {
        let y = pointer.top + row as i32;
        if row >= pointer.height || !(0..screen_h).contains(&y) {
            continue;
        }
        for (column, &argb) in line.iter().enumerate() {
            let x = pointer.left + column as i32;
            let alpha = argb >> 24;
            if alpha == 0 || !(0..screen_w).contains(&x) {
                continue;
            }
            let at = (y as usize * width + x as usize) * 4;
            for (shift, index) in [(16, order.r), (8, order.g), (0, order.b)] {
                let over = (argb >> shift) & 0xff;
                let under = u32::from(bytes[at + index]);
                bytes[at + index] = (over + under * (255 - alpha) / 255).min(255) as u8;
            }
        }
    }
}

/// Wayland: the ScreenCast portal picks the screen, PipeWire brings the
/// pictures.
mod wayland {
    use std::os::fd::OwnedFd;
    use std::path::PathBuf;
    use std::sync::{Mutex, OnceLock, PoisonError, mpsc};
    use std::thread::JoinHandle;

    use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
    use ashpd::desktop::{PersistMode, ResponseError, Session};
    use ashpd::enumflags2::BitFlags;
    use pipewire as pw;
    use pw::spa;
    use pw::stream::{StreamFlags, StreamState};
    use spa::param::ParamType;
    use spa::param::format::{FormatProperties, MediaSubtype, MediaType};
    use spa::param::video::{VideoFormat, VideoInfoRaw};
    use spa::pod::Pod;
    use spa::utils::{Direction, Fraction, Rectangle, SpaTypes};

    use super::*;

    /// How long the user has to answer the desktop's question the first time.
    const ANSWER_WITHIN: Duration = Duration::from_secs(120);
    /// How long PipeWire gets to start sending once the screen is chosen.
    const STARTS_WITHIN: Duration = Duration::from_secs(10);
    /// How long a desktop that doesn't offer screen sharing is taken at its
    /// word: started at login, DeskMesh can ask before the portal is up.
    const ASK_AGAIN_AFTER: Duration = Duration::from_secs(10);

    const REFUSED: &str = "Sharing this screen was turned down on this computer.";

    fn portal_error(error: ashpd::Error) -> WatchError {
        if matches!(error, ashpd::Error::Response(ResponseError::Cancelled)) {
            WatchError(REFUSED.into())
        } else {
            WatchError(format!("the desktop couldn't share the screen: {error}"))
        }
    }

    fn pipewire_error(error: pw::Error) -> WatchError {
        WatchError(format!("couldn't receive the screen's pictures: {error}"))
    }

    /// The portal's async runtime. Kept for good: the desktop's D-Bus
    /// connection is shared with the rest of DeskMesh and needs a runtime
    /// that keeps running.
    fn runtime() -> Result<&'static tokio::runtime::Runtime> {
        static RUNTIME: OnceLock<Option<tokio::runtime::Runtime>> = OnceLock::new();
        RUNTIME
            .get_or_init(|| {
                tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(1)
                    .enable_all()
                    .thread_name("deskmesh-watch-portal")
                    .build()
                    .ok()
            })
            .as_ref()
            .ok_or_else(|| WatchError("couldn't start the screen sharing thread".into()))
    }

    /// Runs portal work and waits for the answer, from any thread.
    fn wait_for<T: Send + 'static>(
        timeout: Duration,
        work: impl Future<Output = Result<T>> + Send + 'static,
    ) -> Result<T> {
        let (reply, answer) = mpsc::channel();
        runtime()?.spawn(async move {
            let _ = reply.send(work.await);
        });
        answer
            .recv_timeout(timeout)
            .map_err(|_| WatchError("the desktop's portal didn't answer".into()))?
    }

    /// Tells the desktop which app this is, so its dialog names DeskMesh and
    /// its memory of the answer goes with DeskMesh. The rest of DeskMesh may
    /// have done this already, which is fine.
    async fn say_who_this_is() {
        if let Ok(id) = ashpd::AppID::try_from("app.deskmesh.DeskMesh") {
            let _ = ashpd::register_host_app(id).await;
        }
    }

    /// Whether the desktop offers to share whole screens. A yes stands; a no
    /// is asked again after a while.
    pub fn available() -> bool {
        static KNOWN: Mutex<Option<(bool, Instant)>> = Mutex::new(None);
        let mut known = KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((available, at)) = *known
            && (available || at.elapsed() < ASK_AGAIN_AFTER)
        {
            return available;
        }
        let available = wait_for(Duration::from_secs(5), async {
            say_who_this_is().await;
            let portal = Screencast::new().await.map_err(portal_error)?;
            let types = portal
                .available_source_types()
                .await
                .map_err(portal_error)?;
            Ok(types.contains(SourceType::Monitor))
        })
        .unwrap_or(false);
        *known = Some((available, Instant::now()));
        available
    }

    /// Where the desktop's "remember this" answer is kept. The same folder as
    /// the rest of DeskMesh's settings, found the same way.
    pub fn token_file() -> PathBuf {
        let env = |name| std::env::var_os(name).map(PathBuf::from);
        let folder = env("DESKMESH_CONFIG_DIR").unwrap_or_else(|| {
            env("XDG_CONFIG_HOME")
                .or_else(|| env("HOME").map(|home| home.join(".config")))
                .map_or_else(|| PathBuf::from("deskmesh-config"), |c| c.join("deskmesh"))
        });
        folder.join("wayland-screen-cast-token")
    }

    fn save_token(token: &str) {
        let file = token_file();
        if let Some(folder) = file.parent() {
            let _ = std::fs::create_dir_all(folder);
        }
        let _ = std::fs::write(file, token);
    }

    /// A screen the desktop agreed to share, and where to get its pictures.
    struct Shared {
        session: Session<Screencast>,
        node: u32,
        remote: OwnedFd,
    }

    /// Asks the desktop for the screen at `origin`. With a remembered answer
    /// that doesn't include that screen, asks the user again.
    async fn share(origin: (f64, f64), show_pointer: bool) -> Result<Shared> {
        say_who_this_is().await;
        let portal = Screencast::new().await.map_err(portal_error)?;
        let token = std::fs::read_to_string(token_file()).ok();
        if token.is_some() {
            if let Some(shared) = try_share(&portal, origin, show_pointer, token.as_deref()).await?
            {
                return Ok(shared);
            }
            let _ = std::fs::remove_file(token_file());
        }
        try_share(&portal, origin, show_pointer, None)
            .await?
            .ok_or_else(|| WatchError("the desktop shared no screen".into()))
    }

    /// One session with the desktop. `None` if a remembered answer was used
    /// and it doesn't include the screen at `origin`.
    async fn try_share(
        portal: &Screencast,
        origin: (f64, f64),
        show_pointer: bool,
        token: Option<&str>,
    ) -> Result<Option<Shared>> {
        let session = portal
            .create_session(Default::default())
            .await
            .map_err(portal_error)?;
        // Several screens may be chosen at once, so a later Watch of another
        // screen needn't ask again.
        let mut sources = SelectSourcesOptions::default()
            .set_sources(BitFlags::from(SourceType::Monitor))
            .set_multiple(true);
        let cursor = if show_pointer {
            CursorMode::Embedded
        } else {
            CursorMode::Hidden
        };
        // Asking for a mode the desktop doesn't have would end the session.
        if portal
            .available_cursor_modes()
            .await
            .is_ok_and(|modes| modes.contains(cursor))
        {
            sources = sources.set_cursor_mode(cursor);
        }
        // Remembering the answer came with version 4 of the portal.
        if portal.version() >= 4 {
            sources = sources
                .set_persist_mode(PersistMode::ExplicitlyRevoked)
                .set_restore_token(token);
        }
        portal
            .select_sources(&session, sources)
            .await
            .map_err(portal_error)?
            .response()
            .map_err(portal_error)?;
        // This is where the desktop asks the user, without a remembered answer.
        let streams = portal
            .start(&session, None, Default::default())
            .await
            .map_err(portal_error)?
            .response()
            .map_err(portal_error)?;
        if let Some(token) = streams.restore_token() {
            save_token(token);
        }
        let positions: Vec<_> = streams.streams().iter().map(|s| s.position()).collect();
        let picked = pick_stream(&positions, origin)
            // The user just chose, and what they chose is what to show.
            .or_else(|| (token.is_none() && !positions.is_empty()).then_some(0));
        let Some(index) = picked else {
            let _ = session.close().await;
            return Ok(None);
        };
        let node = streams.streams()[index].pipe_wire_node_id();
        let remote = portal
            .open_pipe_wire_remote(&session, Default::default())
            .await
            .map_err(portal_error)?;
        Ok(Some(Shared {
            session,
            node,
            remote,
        }))
    }

    pub struct Capture {
        stop: pw::channel::Sender<()>,
        thread: Option<JoinHandle<()>>,
        session: Option<Session<Screencast>>,
    }

    impl Capture {
        pub fn start(options: &CaptureOptions, on_frame: OnFrame) -> Result<Self> {
            let (origin, show_pointer) = (
                super::screen_origin(options).unwrap_or_default(),
                options.show_pointer,
            );
            let (reply, answer) = mpsc::channel();
            runtime()?.spawn(async move {
                let shared = share(origin, show_pointer).await;
                // Too late: nobody waits for this screen any more.
                if let Err(mpsc::SendError(Ok(late))) = reply.send(shared) {
                    let _ = late.session.close().await;
                }
            });
            let Shared {
                session,
                node,
                remote,
            } = answer
                .recv_timeout(ANSWER_WITHIN)
                .map_err(|_| WatchError("the desktop didn't answer in time".into()))??;
            let (stop, stopped) = pw::channel::channel();
            let (ready, started) = mpsc::channel();
            let receiving = Receiving {
                max_size: options.max_size,
                fps: options.fps,
                on_frame,
                ready,
            };
            let thread = std::thread::Builder::new()
                .name("deskmesh-watch-pipewire".into())
                .spawn(move || receive(remote, node, receiving, stopped));
            let mut capture = Self {
                stop,
                thread: None,
                session: Some(session),
            };
            capture.thread = Some(thread.map_err(|e| {
                WatchError(format!("couldn't start the screen sharing thread: {e}"))
            })?);
            match started.recv_timeout(STARTS_WITHIN) {
                Ok(Ok(())) => Ok(capture),
                Ok(Err(e)) => Err(e),
                Err(_) => Err(WatchError(
                    "the desktop didn't start sending pictures".into(),
                )),
            }
        }
    }

    impl Drop for Capture {
        fn drop(&mut self) {
            let _ = self.stop.send(());
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
            // Ends the desktop's "sharing your screen" notice too.
            if let Some(session) = self.session.take() {
                let _ = wait_for(Duration::from_secs(2), async move {
                    session.close().await.map_err(portal_error)
                });
            }
        }
    }

    /// What the PipeWire thread needs to know and say.
    struct Receiving {
        max_size: (usize, usize),
        fps: u32,
        on_frame: OnFrame,
        /// Told once pictures flow, or why they won't.
        ready: mpsc::Sender<Result<()>>,
    }

    /// The PipeWire thread: receives pictures until told to stop or the
    /// desktop stops sharing.
    fn receive(
        remote: OwnedFd,
        node: u32,
        receiving: Receiving,
        stopped: pw::channel::Receiver<()>,
    ) {
        let ready = receiving.ready.clone();
        if let Err(e) = receive_until_stopped(remote, node, receiving, stopped) {
            let _ = ready.send(Err(e));
        }
    }

    /// The stream's state between callbacks.
    struct Pictures {
        /// Pixel order, width and height, once agreed with the desktop.
        format: Option<(Order, usize, usize)>,
        pacer: Pacer,
        max_size: (usize, usize),
        on_frame: OnFrame,
        scratch: Vec<u8>,
        ready: Option<mpsc::Sender<Result<()>>>,
    }

    fn receive_until_stopped(
        remote: OwnedFd,
        node: u32,
        receiving: Receiving,
        stopped: pw::channel::Receiver<()>,
    ) -> Result<()> {
        let main_loop = pw::main_loop::MainLoopRc::new(None).map_err(pipewire_error)?;
        let context = pw::context::ContextRc::new(&main_loop, None).map_err(pipewire_error)?;
        let core = context
            .connect_fd_rc(remote, None)
            .map_err(pipewire_error)?;
        let quit = main_loop.downgrade();
        let _stop = stopped.attach(main_loop.loop_(), move |()| {
            if let Some(main_loop) = quit.upgrade() {
                main_loop.quit();
            }
        });
        let stream = pw::stream::StreamBox::new(
            &core,
            "DeskMesh Watch",
            pw::properties::properties! {
                *pw::keys::MEDIA_TYPE => "Video",
                *pw::keys::MEDIA_CATEGORY => "Capture",
                *pw::keys::MEDIA_ROLE => "Screen",
            },
        )
        .map_err(pipewire_error)?;
        let pictures = Pictures {
            format: None,
            pacer: Pacer::new(receiving.fps),
            max_size: receiving.max_size,
            on_frame: receiving.on_frame,
            scratch: Vec::new(),
            ready: Some(receiving.ready),
        };
        let quit = main_loop.downgrade();
        let _listener = stream
            .add_local_listener_with_user_data(pictures)
            .state_changed(move |_, pictures, _, state| {
                let ended = match state {
                    StreamState::Streaming => {
                        if let Some(ready) = pictures.ready.take() {
                            let _ = ready.send(Ok(()));
                        }
                        false
                    }
                    StreamState::Error(e) => {
                        if let Some(ready) = pictures.ready.take() {
                            let _ = ready.send(Err(WatchError(format!(
                                "couldn't receive the screen's pictures: {e}"
                            ))));
                        }
                        true
                    }
                    // The desktop stopped sharing, as when the user ends it
                    // from the desktop's own notice.
                    StreamState::Unconnected => true,
                    StreamState::Connecting | StreamState::Paused => false,
                };
                if ended && let Some(main_loop) = quit.upgrade() {
                    main_loop.quit();
                }
            })
            .param_changed(|_, pictures, id, param| {
                let Some(param) = param else { return };
                if id != ParamType::Format.as_raw() {
                    return;
                }
                let mut info = VideoInfoRaw::new();
                if info.parse(param).is_err() {
                    return;
                }
                let size = info.size();
                pictures.format = order_of(info.format())
                    .map(|order| (order, size.width as usize, size.height as usize));
            })
            .process(|stream, pictures| {
                // Only the newest picture matters; older ones go straight back.
                let mut newest = None;
                while let Some(buffer) = stream.dequeue_buffer() {
                    newest = Some(buffer);
                }
                let (Some(mut buffer), Some((order, width, height))) = (newest, pictures.format)
                else {
                    return;
                };
                let Some(data) = buffer.datas_mut().first_mut() else {
                    return;
                };
                let chunk = data.chunk();
                let (offset, size, stride) = (
                    chunk.offset() as usize,
                    chunk.size() as usize,
                    usize::try_from(chunk.stride()).unwrap_or(0),
                );
                // An empty chunk says only the pointer moved, without it drawn.
                if size == 0 || chunk.flags().contains(spa::buffer::ChunkFlags::CORRUPTED) {
                    return;
                }
                // Not in this program's memory, as with graphics card memory.
                let Some(bytes) = data.data() else { return };
                let end = offset.saturating_add(size).min(bytes.len());
                let Some(bytes) = bytes.get(offset..end) else {
                    return;
                };
                if !pictures.pacer.take(Instant::now()) {
                    return;
                }
                let frame = Frame {
                    bytes,
                    width,
                    height,
                    stride: if stride == 0 { width * 4 } else { stride },
                    order,
                };
                if let Some(picture) = picture_from(frame, pictures.max_size, &mut pictures.scratch)
                {
                    (pictures.on_frame)(picture);
                }
            })
            .register()
            .map_err(pipewire_error)?;
        let format = format_param(receiving.fps)
            .ok_or_else(|| WatchError("couldn't describe the pictures wanted".into()))?;
        let format = Pod::from_bytes(&format)
            .ok_or_else(|| WatchError("couldn't describe the pictures wanted".into()))?;
        stream
            .connect(
                Direction::Input,
                Some(node),
                StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
                &mut [format],
            )
            .map_err(pipewire_error)?;
        main_loop.run();
        Ok(())
    }

    /// The pixel order of a PipeWire video format, for the four-byte formats
    /// asked for.
    fn order_of(format: VideoFormat) -> Option<Order> {
        if format == VideoFormat::BGRx || format == VideoFormat::BGRA {
            Some(BGRX)
        } else if format == VideoFormat::RGBx || format == VideoFormat::RGBA {
            Some(RGBX)
        } else if format == VideoFormat::xRGB || format == VideoFormat::ARGB {
            Some(XRGB)
        } else if format == VideoFormat::xBGR || format == VideoFormat::ABGR {
            Some(XBGR)
        } else {
            None
        }
    }

    /// The pictures DeskMesh takes: four bytes a pixel in any order, of any
    /// size. Not asking for graphics card buffers means the desktop sends
    /// pictures in ordinary shared memory, which this program can read.
    fn format_param(fps: u32) -> Option<Vec<u8>> {
        let object = spa::pod::object!(
            SpaTypes::ObjectParamFormat,
            ParamType::EnumFormat,
            spa::pod::property!(FormatProperties::MediaType, Id, MediaType::Video),
            spa::pod::property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
            spa::pod::property!(
                FormatProperties::VideoFormat,
                Choice,
                Enum,
                Id,
                VideoFormat::BGRx,
                VideoFormat::BGRx,
                VideoFormat::BGRA,
                VideoFormat::RGBx,
                VideoFormat::RGBA,
                VideoFormat::xRGB,
                VideoFormat::ARGB,
                VideoFormat::xBGR,
                VideoFormat::ABGR,
            ),
            spa::pod::property!(
                FormatProperties::VideoSize,
                Choice,
                Range,
                Rectangle,
                Rectangle {
                    width: 1920,
                    height: 1080
                },
                Rectangle {
                    width: 1,
                    height: 1
                },
                Rectangle {
                    width: 16384,
                    height: 16384
                }
            ),
            spa::pod::property!(
                FormatProperties::VideoFramerate,
                Choice,
                Range,
                Fraction,
                Fraction {
                    num: fps.max(1),
                    denom: 1
                },
                Fraction { num: 0, denom: 1 },
                Fraction {
                    num: 1000,
                    denom: 1
                }
            ),
        );
        spa::pod::serialize::PodSerializer::serialize(
            std::io::Cursor::new(Vec::new()),
            &spa::pod::Value::Object(object),
        )
        .ok()
        .map(|(cursor, _)| cursor.into_inner())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn every_format_asked_for_has_an_order() {
            for format in [
                VideoFormat::BGRx,
                VideoFormat::BGRA,
                VideoFormat::RGBx,
                VideoFormat::RGBA,
                VideoFormat::xRGB,
                VideoFormat::ARGB,
                VideoFormat::xBGR,
                VideoFormat::ABGR,
            ] {
                assert!(order_of(format).is_some(), "{format:?}");
            }
            assert_eq!(order_of(VideoFormat::I420), None);
        }

        #[test]
        fn the_format_wanted_can_be_described() {
            let bytes = format_param(30).expect("serialized");
            assert!(Pod::from_bytes(&bytes).is_some());
        }

        #[test]
        fn the_token_lives_with_the_other_settings() {
            assert!(token_file().ends_with("wayland-screen-cast-token"));
        }
    }
}

/// X11: copies of the root window, at the asked rate, on a thread.
mod x11 {
    use std::os::fd::AsRawFd;
    use std::ptr::NonNull;
    use std::sync::mpsc;
    use std::thread::JoinHandle;

    use x11rb::connection::{Connection, RequestConnection};
    use x11rb::protocol::randr::ConnectionExt as _;
    use x11rb::protocol::shm::{self, ConnectionExt as _};
    use x11rb::protocol::xfixes::{self, ConnectionExt as _};
    use x11rb::protocol::xproto::{self, ConnectionExt as _, ImageFormat, ImageOrder};
    use x11rb::rust_connection::RustConnection;

    use super::*;

    pub fn available() -> bool {
        x11rb::connect(None).is_ok_and(|(conn, screen)| pixel_order(&conn, screen).is_some())
    }

    /// Part of the root window: one screen.
    #[derive(Debug, Clone, Copy)]
    struct Area {
        x: i16,
        y: i16,
        width: u16,
        height: u16,
    }

    /// The pixel order for an X server's image byte order and its colour
    /// masks. Only the usual 8 bits a colour, which is nearly everything.
    pub(super) fn order_for(lsb_first: bool, red_mask: u32, blue_mask: u32) -> Option<Order> {
        match (lsb_first, red_mask, blue_mask) {
            (true, 0x00ff_0000, 0xff) => Some(BGRX),
            (true, 0xff, 0x00ff_0000) => Some(RGBX),
            (false, 0x00ff_0000, 0xff) => Some(XRGB),
            (false, 0xff, 0x00ff_0000) => Some(XBGR),
            _ => None,
        }
    }

    /// How the screen's pixels are laid out, if as four bytes each.
    fn pixel_order(conn: &RustConnection, screen: usize) -> Option<Order> {
        let setup = conn.setup();
        let root = setup.roots.get(screen)?;
        let format = setup
            .pixmap_formats
            .iter()
            .find(|f| f.depth == root.root_depth)?;
        if format.bits_per_pixel != 32 {
            return None;
        }
        let visual = root
            .allowed_depths
            .iter()
            .flat_map(|d| &d.visuals)
            .find(|v| v.visual_id == root.root_visual)?;
        order_for(
            setup.image_byte_order == ImageOrder::LSB_FIRST,
            visual.red_mask,
            visual.blue_mask,
        )
    }

    /// The screen at `origin`, as `deskmesh_platform` lists them: RandR's
    /// monitors, or the whole root window when there are none.
    fn area_at(conn: &RustConnection, root: xproto::Window, origin: (f64, f64)) -> Result<Area> {
        let near = |x: i16, y: i16| {
            (f64::from(x) - origin.0).abs() < 1.0 && (f64::from(y) - origin.1).abs() < 1.0
        };
        let monitors = conn
            .randr_get_monitors(root, true)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| reply.monitors)
            .unwrap_or_default();
        if let Some(m) = monitors.iter().find(|m| near(m.x, m.y)) {
            return Ok(Area {
                x: m.x,
                y: m.y,
                width: m.width,
                height: m.height,
            });
        }
        let gone = || WatchError("that screen isn't connected any more".into());
        if !monitors.is_empty() || !near(0, 0) {
            return Err(gone());
        }
        let geometry = conn
            .get_geometry(root)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .ok_or_else(gone)?;
        Ok(Area {
            x: 0,
            y: 0,
            width: geometry.width,
            height: geometry.height,
        })
    }

    pub struct Capture {
        /// Dropped to stop the thread.
        stop: Option<mpsc::Sender<()>>,
        thread: Option<JoinHandle<()>>,
    }

    impl Capture {
        pub fn start(options: &CaptureOptions, on_frame: OnFrame) -> Result<Self> {
            let (conn, screen) = x11rb::connect(None)
                .map_err(|e| WatchError(format!("couldn't reach the X server: {e}")))?;
            let root = conn.setup().roots[screen].root;
            let order = pixel_order(&conn, screen).ok_or_else(|| {
                WatchError("this screen's colours aren't laid out in a way Watch can read".into())
            })?;
            let area = area_at(
                &conn,
                root,
                super::screen_origin(options).unwrap_or_default(),
            )?;
            // XFixes answers nothing before it's told which version is spoken.
            let pointer = options.show_pointer
                && conn
                    .extension_information(xfixes::X11_EXTENSION_NAME)
                    .is_ok_and(|info| info.is_some())
                && conn
                    .xfixes_query_version(4, 0)
                    .ok()
                    .and_then(|cookie| cookie.reply().ok())
                    .is_some();
            let copying = Copying {
                conn,
                root,
                area,
                order,
                max_size: options.max_size,
                every: Duration::from_secs_f64(1.0 / f64::from(options.fps.max(1))),
                pointer,
            };
            let (stop, stopped) = mpsc::channel();
            let thread = std::thread::Builder::new()
                .name("deskmesh-watch-x11".into())
                .spawn(move || copy(copying, on_frame, stopped))
                .map_err(|e| WatchError(format!("couldn't start watching: {e}")))?;
            Ok(Self {
                stop: Some(stop),
                thread: Some(thread),
            })
        }
    }

    impl Drop for Capture {
        fn drop(&mut self) {
            self.stop.take();
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    struct Copying {
        conn: RustConnection,
        root: xproto::Window,
        area: Area,
        order: Order,
        max_size: (usize, usize),
        every: Duration,
        pointer: bool,
    }

    /// The thread: a copy of the screen every so often, sent on only when
    /// something changed, until the capture is dropped or the X server goes.
    fn copy(copying: Copying, mut on_frame: OnFrame, stopped: mpsc::Receiver<()>) {
        let Copying {
            conn,
            root,
            area,
            order,
            max_size,
            every,
            pointer,
        } = copying;
        let (width, height) = (usize::from(area.width), usize::from(area.height));
        let mut source =
            SharedImage::new(&conn, width * height * 4).map_or(Source::Plain, Source::Shared);
        let (mut bytes, mut last, mut scratch) = (Vec::new(), Vec::new(), Vec::new());
        let mut last_pointer = None;
        let mut next = Instant::now();
        loop {
            match stopped.recv_timeout(next.saturating_duration_since(Instant::now())) {
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                _ => return,
            }
            next = (next + every).max(Instant::now());
            if source.read(&conn, root, area, &mut bytes).is_err() {
                // Shared memory can fail where plain copies work, as over a
                // network. A plain copy failing means the screen is gone.
                if matches!(source, Source::Shared(_)) {
                    source = Source::Plain;
                    continue;
                }
                return;
            }
            let cursor = pointer
                .then(|| conn.xfixes_get_cursor_image().ok()?.reply().ok())
                .flatten();
            let place = cursor.as_ref().map(|c| (c.x, c.y, c.cursor_serial));
            if bytes == last && place == last_pointer {
                continue;
            }
            last.clone_from(&bytes);
            last_pointer = place;
            if let Some(c) = &cursor {
                let pointer = Pointer {
                    pixels: &c.cursor_image,
                    width: usize::from(c.width),
                    height: usize::from(c.height),
                    left: i32::from(c.x) - i32::from(c.xhot) - i32::from(area.x),
                    top: i32::from(c.y) - i32::from(c.yhot) - i32::from(area.y),
                };
                draw_pointer(&mut bytes, width, height, order, &pointer);
            }
            let frame = Frame {
                bytes: &bytes,
                width,
                height,
                stride: width * 4,
                order,
            };
            if let Some(picture) = picture_from(frame, max_size, &mut scratch) {
                on_frame(picture);
            }
        }
    }

    enum Source {
        /// The X server writes straight into memory this program can read.
        Shared(SharedImage),
        /// Each copy comes over the connection.
        Plain,
    }

    impl Source {
        fn read(
            &self,
            conn: &RustConnection,
            root: xproto::Window,
            area: Area,
            out: &mut Vec<u8>,
        ) -> std::result::Result<(), Box<dyn std::error::Error>> {
            match self {
                Self::Shared(shared) => {
                    conn.shm_get_image(
                        root,
                        area.x,
                        area.y,
                        area.width,
                        area.height,
                        !0,
                        ImageFormat::Z_PIXMAP.into(),
                        shared.segment,
                        0,
                    )?
                    .reply()?;
                    out.clear();
                    out.extend_from_slice(shared.bytes());
                }
                Self::Plain => {
                    *out = conn
                        .get_image(
                            ImageFormat::Z_PIXMAP,
                            root,
                            area.x,
                            area.y,
                            area.width,
                            area.height,
                            !0,
                        )?
                        .reply()?
                        .data;
                }
            }
            Ok(())
        }
    }

    /// Memory shared with the X server, made by the server (MIT-SHM 1.2), so
    /// no System V shared memory is needed.
    struct SharedImage {
        segment: shm::Seg,
        memory: NonNull<libc::c_void>,
        len: usize,
    }

    impl SharedImage {
        fn new(conn: &RustConnection, len: usize) -> Option<Self> {
            conn.extension_information(shm::X11_EXTENSION_NAME)
                .ok()
                .flatten()?;
            let version = conn.shm_query_version().ok()?.reply().ok()?;
            if (version.major_version, version.minor_version) < (1, 2) {
                return None;
            }
            let segment = conn.generate_id().ok()?;
            let fd = conn
                .shm_create_segment(segment, u32::try_from(len).ok()?, false)
                .ok()?
                .reply()
                .ok()?
                .shm_fd;
            // SAFETY: a fresh read-only mapping of a file the X server made
            // `len` bytes long; nothing else in this program refers to it.
            let memory = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_READ,
                    libc::MAP_SHARED,
                    fd.as_raw_fd(),
                    0,
                )
            };
            if memory == libc::MAP_FAILED {
                let _ = conn.shm_detach(segment);
                return None;
            }
            Some(Self {
                segment,
                memory: NonNull::new(memory)?,
                len,
            })
        }

        fn bytes(&self) -> &[u8] {
            // SAFETY: mapped for `len` bytes until drop. The server has
            // finished writing, as its answer to the request came.
            unsafe { std::slice::from_raw_parts(self.memory.as_ptr().cast::<u8>(), self.len) }
        }
    }

    impl Drop for SharedImage {
        fn drop(&mut self) {
            // The server lets go of its side when the connection closes.
            // SAFETY: the mapping made in `new`, unmapped once.
            unsafe {
                libc::munmap(self.memory.as_ptr(), self.len);
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// Needs an X server; CI runs it under Xvfb.
        #[test]
        #[ignore = "needs an X11 display"]
        fn copies_an_x11_screen() {
            let (frames, came) = mpsc::sync_channel(4);
            let options = CaptureOptions {
                target: crate::capture::CaptureTarget::Screen { origin: (0.0, 0.0) },
                scale: 1.0,
                max_size: (1280, 720),
                fps: 10,
                show_pointer: true,
            };
            let capture = Capture::start(
                &options,
                Box::new(move |picture| {
                    let _ = frames.try_send(picture.size());
                }),
            )
            .expect("capture starts");
            let size = came
                .recv_timeout(Duration::from_secs(5))
                .expect("a picture comes");
            drop(capture);
            assert!(size.0 <= 1280 && size.1 <= 720, "{size:?}");
            assert!(size.0 > 0 && size.1 > 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A frame of `width` × `height` pixels, each `pixel`, with `pad` bytes
    /// after each row.
    fn filled(width: usize, height: usize, pad: usize, pixel: [u8; 4]) -> Vec<u8> {
        let mut row: Vec<u8> = pixel.repeat(width);
        row.extend(std::iter::repeat_n(0xAB, pad));
        row.repeat(height)
    }

    #[test]
    fn colours_are_put_in_order() {
        // Red, as each order would have it.
        let red = |order: Order| {
            let mut pixel = [0u8; 4];
            pixel[order.r] = 200;
            pixel
        };
        for order in [BGRX, RGBX, XRGB, XBGR] {
            let bytes = filled(4, 2, 0, red(order));
            let frame = Frame {
                bytes: &bytes,
                width: 4,
                height: 2,
                stride: 16,
                order,
            };
            let mut out = Vec::new();
            shrink_to_bgra(frame, (4, 2), &mut out);
            assert_eq!(&out[..4], &[0, 0, 200, 255], "{order:?}");
            assert_eq!(out.len(), 4 * 2 * 4);
        }
    }

    #[test]
    fn shrinking_averages_and_skips_row_padding() {
        // Two columns: black and white. Halving gives grey.
        let mut bytes = Vec::new();
        for _ in 0..2 {
            bytes.extend_from_slice(&[0, 0, 0, 0, 255, 255, 255, 0]);
            bytes.extend_from_slice(&[9; 8]);
        }
        let frame = Frame {
            bytes: &bytes,
            width: 2,
            height: 2,
            stride: 16,
            order: BGRX,
        };
        let mut out = Vec::new();
        shrink_to_bgra(frame, (1, 1), &mut out);
        assert_eq!(out, vec![127, 127, 127, 255]);
    }

    #[test]
    fn pictures_fit_the_largest_size() {
        let bytes = filled(2560, 1440, 64, [10, 20, 30, 0]);
        let mut scratch = Vec::new();
        let frame = Frame {
            bytes: &bytes,
            width: 2560,
            height: 1440,
            stride: 2560 * 4 + 64,
            order: RGBX,
        };
        let picture = picture_from(frame, (1920, 1080), &mut scratch).expect("a picture");
        assert_eq!(picture.size(), (1920, 1080));
        let frame = Frame {
            width: 1279,
            height: 721,
            stride: 1279 * 4,
            order: BGRX,
            ..frame
        };
        let picture = picture_from(frame, (1920, 1080), &mut scratch).expect("a picture");
        assert_eq!(picture.size(), (1278, 720));
    }

    #[test]
    fn a_short_frame_is_dropped() {
        let bytes = vec![0u8; 100];
        let frame = Frame {
            bytes: &bytes,
            width: 64,
            height: 64,
            stride: 256,
            order: BGRX,
        };
        assert!(picture_from(frame, (1920, 1080), &mut Vec::new()).is_none());
    }

    #[test]
    fn pacing_halves_a_faster_source_despite_jitter() {
        let start = Instant::now();
        let mut pacer = Pacer::new(30);
        let kept = (0..60u64)
            .filter(|&i| {
                // 60 a second, each up to 2 ms early or late.
                let jitter = [0i64, 2, -2, 1, -1][i as usize % 5];
                let at = (i as i64 * 16_667 + jitter * 1000) as u64;
                pacer.take(start + Duration::from_micros(at))
            })
            .count();
        assert_eq!(kept, 30);
    }

    #[test]
    fn pacing_keeps_everything_from_a_slower_source() {
        let start = Instant::now();
        let mut pacer = Pacer::new(30);
        assert!((0..10u64).all(|i| pacer.take(start + Duration::from_millis(i * 100))));
    }

    #[test]
    fn pacing_starts_afresh_after_a_quiet_spell() {
        let start = Instant::now();
        let mut pacer = Pacer::new(10);
        assert!(pacer.take(start));
        assert!(!pacer.take(start + Duration::from_millis(20)));
        // Nothing for a while, then a burst: the first goes, the rest wait.
        let later = start + Duration::from_secs(5);
        assert!(pacer.take(later));
        assert!(!pacer.take(later + Duration::from_millis(10)));
        assert!(pacer.take(later + Duration::from_millis(100)));
    }

    #[test]
    fn the_stream_at_the_screens_place_is_picked() {
        let streams = [Some((0, 0)), Some((1920, 0)), Some((-1280, 200))];
        assert_eq!(pick_stream(&streams, (1920.0, 0.0)), Some(1));
        assert_eq!(pick_stream(&streams, (-1280.0, 200.4)), Some(2));
        assert_eq!(pick_stream(&streams, (3840.0, 0.0)), None);
    }

    #[test]
    fn without_places_the_first_stream_is_picked() {
        assert_eq!(pick_stream(&[None, None], (1920.0, 0.0)), Some(0));
        assert_eq!(pick_stream(&[], (0.0, 0.0)), None);
    }

    #[test]
    fn x11_byte_orders() {
        assert_eq!(x11::order_for(true, 0xff0000, 0xff), Some(BGRX));
        assert_eq!(x11::order_for(true, 0xff, 0xff0000), Some(RGBX));
        assert_eq!(x11::order_for(false, 0xff0000, 0xff), Some(XRGB));
        assert_eq!(x11::order_for(false, 0xff, 0xff0000), Some(XBGR));
        // 16 bits a pixel.
        assert_eq!(x11::order_for(true, 0xf800, 0x1f), None);
    }

    #[test]
    fn the_pointer_is_drawn_over_the_screen_and_clipped() {
        let mut bytes = filled(4, 4, 0, [100, 100, 100, 0]);
        // 2 × 2: opaque white, half-transparent black (premultiplied), clear,
        // opaque red.
        let pixels = [0xffff_ffff, 0x8000_0000, 0x0000_0000, 0xffff_0000];
        let pointer = Pointer {
            pixels: &pixels,
            width: 2,
            height: 2,
            left: 3,
            top: -1,
        };
        draw_pointer(&mut bytes, 4, 4, BGRX, &pointer);
        // Only the bottom row of the pointer lands, at (3, 0), and its left
        // pixel is clear. The right one falls off the screen.
        assert_eq!(&bytes[12..16], &[100, 100, 100, 0]);
        let pointer = Pointer {
            left: 0,
            top: 0,
            ..pointer
        };
        draw_pointer(&mut bytes, 4, 4, BGRX, &pointer);
        assert_eq!(&bytes[0..3], &[255, 255, 255]);
        assert_eq!(&bytes[4..7], &[49, 49, 49]);
        assert_eq!(&bytes[16..19], &[100, 100, 100]);
        assert_eq!(&bytes[20..23], &[0, 0, 255]);
    }
}
