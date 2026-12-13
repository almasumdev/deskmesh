//! Screen and window pictures on Linux. Wayland and X11 sessions work very
//! differently:
//!
//! - Wayland: programs can't read the screen themselves. The desktop's portal
//!   asks the user which screens, or which window, to share, then sends
//!   pictures over PipeWire. Its "remember this" answer is kept, so it asks
//!   only once. Programs can't list the windows either, so the window list
//!   offers one entry, [`PICK_WINDOW`], and the desktop's dialog does the rest.
//! - X11: any program may read the screen, so pictures are copied from the
//!   root window at the asked rate, through shared memory where the X server
//!   offers it. A single window is copied from its own off-screen picture
//!   (Composite), so windows in front of it don't get in the way.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::{CaptureOptions, CaptureTarget, OnFrame, ShareableWindow, fit_within};
use crate::{Picture, Result, WatchError};

/// The one window a Wayland session lists: watching it has the desktop ask
/// there which window to show. X11 never numbers a window 0.
pub const PICK_WINDOW: u64 = 0;

/// Wayland sessions also answer on an X11 connection for older apps, but that
/// only sees those apps' windows, not the screen.
fn wayland_session() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
        || std::env::var("XDG_SESSION_TYPE").is_ok_and(|s| s.eq_ignore_ascii_case("wayland"))
}

/// Why a capture stopped by itself, set once by its thread.
#[derive(Clone, Default)]
struct Ended(Arc<Mutex<Option<String>>>);

impl Ended {
    fn set(&self, reason: impl Into<String>) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert_with(|| reason.into());
    }

    fn get(&self) -> Option<String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// Held only to be dropped: that's what stops it.
pub enum Capture {
    Wayland { capture: wayland::Capture },
    X11 { capture: x11::Capture },
}

impl Capture {
    pub fn start(options: &CaptureOptions, on_frame: OnFrame) -> Result<Self> {
        if wayland_session() {
            wayland::Capture::start(options, on_frame).map(|capture| Self::Wayland { capture })
        } else {
            x11::Capture::start(options, on_frame).map(|capture| Self::X11 { capture })
        }
    }

    /// Why the pictures stopped by themselves, as when the window closed or
    /// the desktop stopped sharing. `None` while they still come.
    pub fn ended(&self) -> Option<String> {
        match self {
            Self::Wayland { capture } => capture.ended.get(),
            Self::X11 { capture } => capture.ended.get(),
        }
    }
}

/// The windows that can be watched. On Wayland, only [`PICK_WINDOW`], where
/// the desktop offers to share windows at all.
pub fn list_windows() -> Result<Vec<ShareableWindow>> {
    if wayland_session() {
        return Ok(if wayland::offers_windows() {
            vec![pick_window()]
        } else {
            Vec::new()
        });
    }
    Ok(super::offered_windows(
        x11::candidates()?,
        std::process::id(),
    ))
}

/// The list entry that has the Wayland desktop ask which window to show.
fn pick_window() -> ShareableWindow {
    ShareableWindow {
        id: PICK_WINDOW,
        app: "Chosen on that computer".into(),
        title: "Pick a window…".into(),
        width: 0,
        height: 0,
    }
}

/// Where a window is now, as x, y, width and height on the root window (the
/// coordinates `deskmesh_proto::Screen` uses on X11): the part a capture of
/// it shows. `None` once it's closed, and always on Wayland, where programs
/// can't know where windows are.
pub fn window_frame(id: u64) -> Option<(f64, f64, f64, f64)> {
    if wayland_session() {
        None
    } else {
        x11::window_frame(id)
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

    /// The part of this picture inside `crop`, without copying: the same
    /// rows, starting further in. The crop is cut to the picture; `None` if
    /// nothing of it is left.
    fn cropped(self, crop: Crop) -> Option<Self> {
        // Start and length along one side, cut to `0..limit`.
        let cut = |start: i32, len: u32, limit: usize| -> Option<(usize, usize)> {
            let end = i64::from(start) + i64::from(len);
            let (start, end) = (i64::from(start).max(0), end.min(limit as i64));
            if end > start {
                Some((start as usize, (end - start) as usize))
            } else {
                None
            }
        };
        let (left, width) = cut(crop.left, crop.width, self.width)?;
        let (top, height) = cut(crop.top, crop.height, self.height)?;
        let bytes = self.bytes.get(top * self.stride + left * 4..)?;
        let frame = Self {
            bytes,
            width,
            height,
            ..self
        };
        frame.is_whole().then_some(frame)
    }
}

/// The part of a picture that holds what was shared, in pixels from its top
/// left. A desktop can send one window in a picture bigger than the window
/// and say where in it the window is.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Crop {
    left: i32,
    top: i32,
    width: u32,
    height: u32,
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
    use spa::buffer::meta::MetaVideoCrop;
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

    /// What the desktop offers to share: screens, windows or both. Something
    /// stands; nothing is asked again after a while.
    fn source_types() -> BitFlags<SourceType> {
        static KNOWN: Mutex<Option<(BitFlags<SourceType>, Instant)>> = Mutex::new(None);
        let mut known = KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((types, at)) = *known
            && (!types.is_empty() || at.elapsed() < ASK_AGAIN_AFTER)
        {
            return types;
        }
        let types = wait_for(Duration::from_secs(5), async {
            say_who_this_is().await;
            let portal = Screencast::new().await.map_err(portal_error)?;
            portal.available_source_types().await.map_err(portal_error)
        })
        .unwrap_or_default();
        *known = Some((types, Instant::now()));
        types
    }

    /// Whether the desktop offers to share whole screens.
    pub fn available() -> bool {
        source_types().contains(SourceType::Monitor)
    }

    /// Whether the desktop offers to share single windows.
    pub fn offers_windows() -> bool {
        source_types().contains(SourceType::Window)
    }

    /// What to ask the desktop for.
    #[derive(Debug, Clone, Copy)]
    enum Wanted {
        /// The screen with its top left here.
        Screen((f64, f64)),
        /// Whichever window the user picks.
        Window,
    }

    impl Wanted {
        fn token_file(self) -> PathBuf {
            match self {
                Self::Screen(_) => token_file(),
                Self::Window => window_token_file(),
            }
        }
    }

    /// A file in the same folder as the rest of DeskMesh's settings, found
    /// the same way.
    fn settings_file(name: &str) -> PathBuf {
        let env = |name| std::env::var_os(name).map(PathBuf::from);
        let folder = env("DESKMESH_CONFIG_DIR").unwrap_or_else(|| {
            env("XDG_CONFIG_HOME")
                .or_else(|| env("HOME").map(|home| home.join(".config")))
                .map_or_else(|| PathBuf::from("deskmesh-config"), |c| c.join("deskmesh"))
        });
        folder.join(name)
    }

    /// The app the desktop's portal sees this copy as, when that isn't DeskMesh
    /// itself, from the systemd unit it runs in: "" for DeskMesh (or when it
    /// can't be told), else a short name for that unit. GNOME takes a remembered
    /// answer only from the app it was given to, so a copy started from another
    /// app's terminal keeps its answer in a file of its own instead of
    /// overwriting the app's, and neither asks again every time.
    fn portal_identity(cgroup: &str) -> String {
        let unit = cgroup
            .lines()
            .find_map(|line| line.strip_prefix("0::"))
            .and_then(|path| path.rsplit('/').next())
            .unwrap_or("");
        if unit.is_empty() || unit.to_ascii_lowercase().contains("deskmesh") {
            return String::new();
        }
        let unit = unit.trim_end_matches(".scope").trim_end_matches(".service");
        let unit = unit.split('@').next().unwrap_or(unit);
        // Leave out the number or id that changes with every start.
        let name: Vec<&str> = unit
            .split('-')
            .take_while(|part| !part.bytes().any(|b| b.is_ascii_digit()))
            .collect();
        name.join("-")
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            .take(48)
            .collect()
    }

    /// `name`, or `name-<identity>` for a copy the portal sees as another app.
    fn per_identity(name: &str) -> String {
        static IDENTITY: OnceLock<String> = OnceLock::new();
        let identity = IDENTITY.get_or_init(|| {
            portal_identity(&std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default())
        });
        if identity.is_empty() {
            name.to_owned()
        } else {
            format!("{name}-{identity}")
        }
    }

    /// Where the desktop's "remember this" answer for screens is kept.
    pub fn token_file() -> PathBuf {
        settings_file(&per_identity("wayland-screen-cast-token"))
    }

    /// The same for the window picked last, kept apart so that watching a
    /// window doesn't forget which screens were shared, or the other way.
    fn window_token_file() -> PathBuf {
        settings_file(&per_identity("wayland-window-cast-token"))
    }

    fn save_token(file: PathBuf, token: &str) {
        if let Some(folder) = file.parent() {
            let _ = std::fs::create_dir_all(folder);
        }
        let _ = std::fs::write(file, token);
    }

    /// A screen or window the desktop agreed to share, and where to get its
    /// pictures.
    struct Shared {
        session: Session<Screencast>,
        node: u32,
        remote: OwnedFd,
    }

    /// Asks the desktop for what's wanted. With a remembered answer that
    /// doesn't include it, asks the user again.
    async fn share(wanted: Wanted, show_pointer: bool) -> Result<Shared> {
        say_who_this_is().await;
        let portal = Screencast::new().await.map_err(portal_error)?;
        let file = wanted.token_file();
        let token = std::fs::read_to_string(&file).ok();
        if token.is_some() {
            if let Some(shared) = try_share(&portal, wanted, show_pointer, token.as_deref()).await?
            {
                return Ok(shared);
            }
            let _ = std::fs::remove_file(&file);
        }
        try_share(&portal, wanted, show_pointer, None)
            .await?
            .ok_or_else(|| {
                WatchError(match wanted {
                    Wanted::Screen(_) => "the desktop shared no screen".into(),
                    Wanted::Window => "the desktop shared no window".into(),
                })
            })
    }

    /// One session with the desktop. `None` if a remembered answer was used
    /// and it doesn't include what's wanted.
    async fn try_share(
        portal: &Screencast,
        wanted: Wanted,
        show_pointer: bool,
        token: Option<&str>,
    ) -> Result<Option<Shared>> {
        let session = portal
            .create_session(Default::default())
            .await
            .map_err(portal_error)?;
        // Several screens may be chosen at once, so a later Watch of another
        // screen needn't ask again. A window is one at a time.
        let mut sources = match wanted {
            Wanted::Screen(_) => SelectSourcesOptions::default()
                .set_sources(BitFlags::from(SourceType::Monitor))
                .set_multiple(true),
            Wanted::Window => SelectSourcesOptions::default()
                .set_sources(BitFlags::from(SourceType::Window))
                .set_multiple(false),
        };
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
            save_token(wanted.token_file(), token);
        }
        let positions: Vec<_> = streams.streams().iter().map(|s| s.position()).collect();
        let picked = match wanted {
            Wanted::Screen(origin) => pick_stream(&positions, origin)
                // The user just chose, and what they chose is what to show.
                .or_else(|| (token.is_none() && !positions.is_empty()).then_some(0)),
            Wanted::Window => (!positions.is_empty()).then_some(0),
        };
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
        pub(super) ended: Ended,
    }

    impl Capture {
        pub fn start(options: &CaptureOptions, on_frame: OnFrame) -> Result<Self> {
            let wanted = match options.target {
                CaptureTarget::Screen { origin } => Wanted::Screen(origin),
                CaptureTarget::Window(PICK_WINDOW) => Wanted::Window,
                CaptureTarget::Window(_) => {
                    return Err(WatchError(
                        "that window was closed (on this desktop, the window is picked here)"
                            .into(),
                    ));
                }
            };
            let show_pointer = options.show_pointer;
            let (reply, answer) = mpsc::channel();
            runtime()?.spawn(async move {
                let shared = share(wanted, show_pointer).await;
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
            let ended = Ended::default();
            let receiving = Receiving {
                max_size: options.max_size,
                fps: options.fps,
                on_frame,
                ready,
                ended: ended.clone(),
                what: match wanted {
                    Wanted::Screen(_) => "screen",
                    Wanted::Window => "window",
                },
            };
            let thread = std::thread::Builder::new()
                .name("deskmesh-watch-pipewire".into())
                .spawn(move || receive(remote, node, receiving, stopped));
            let mut capture = Self {
                stop,
                thread: None,
                session: Some(session),
                ended,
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
        /// Told why, when the pictures stop without being asked to.
        ended: Ended,
        /// "screen" or "window", to say what stopped.
        what: &'static str,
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
        let (ended, what) = (receiving.ended.clone(), receiving.what);
        match receive_until_stopped(remote, node, receiving, stopped) {
            Err(e) => {
                ended.set(e.0.clone());
                let _ = ready.send(Err(e));
            }
            // Also after being told to stop, when nobody asks any more.
            Ok(()) => ended.set(format!("Sharing the {what} was stopped on that computer.")),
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
            .param_changed(|stream, pictures, id, param| {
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
                // Says where in each picture the content is, which a desktop
                // only tells those who ask. Without it, a window can come as
                // a picture the size of the screen, the rest left black.
                if let Some(crop) = crop_meta_param()
                    && let Some(crop) = Pod::from_bytes(&crop)
                {
                    let _ = stream.update_params(&mut [crop]);
                }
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
                let crop = buffer
                    .find_meta::<MetaVideoCrop>()
                    .map(MetaVideoCrop::meta_region)
                    .filter(|region| region.is_valid())
                    .map(|region| {
                        let (at, size) = (region.position(), region.size());
                        Crop {
                            left: at.x,
                            top: at.y,
                            width: size.width,
                            height: size.height,
                        }
                    });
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
                // Only the part the desktop marks, when it marks one. Its size
                // can change from one picture to the next, as when the window
                // is resized; the encoder starts afresh at a new size.
                let frame = crop.and_then(|crop| frame.cropped(crop)).unwrap_or(frame);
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

    /// Asks for the part of each picture that holds the content
    /// (`SPA_META_VideoCrop`), which a desktop may send in a bigger picture.
    fn crop_meta_param() -> Option<Vec<u8>> {
        let object = spa::pod::Object {
            type_: SpaTypes::ObjectParamMeta.as_raw(),
            id: ParamType::Meta.as_raw(),
            properties: vec![
                spa::pod::Property::new(
                    spa::sys::SPA_PARAM_META_type,
                    spa::pod::Value::Id(spa::utils::Id(spa::sys::SPA_META_VideoCrop)),
                ),
                spa::pod::Property::new(
                    spa::sys::SPA_PARAM_META_size,
                    spa::pod::Value::Int(
                        i32::try_from(std::mem::size_of::<spa::sys::spa_meta_region>()).ok()?,
                    ),
                ),
            ],
        };
        spa::pod::serialize::PodSerializer::serialize(
            std::io::Cursor::new(Vec::new()),
            &spa::pod::Value::Object(object),
        )
        .ok()
        .map(|(cursor, _)| cursor.into_inner())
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
        fn each_app_identity_keeps_its_own_remembered_answer() {
            let deskmesh = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-gnome-app.deskmesh.DeskMesh-4242.scope\n";
            assert_eq!(portal_identity(deskmesh), "");
            assert_eq!(portal_identity(""), "");
            let code = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/snap.code.code-2f6e81c4-77aa-4b1e.scope\n";
            assert_eq!(portal_identity(code), "snap.code.code");
            let terminal = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-gnome-org.gnome.Terminal-9876.scope";
            assert_eq!(portal_identity(terminal), "app-gnome-org.gnome.Terminal");
            // The same app started again gets the same name.
            let again = terminal.replace("9876", "12");
            assert_eq!(portal_identity(&again), portal_identity(terminal));
        }

        #[test]
        fn the_crop_is_asked_for() {
            let bytes = crop_meta_param().expect("serialized");
            let pod = Pod::from_bytes(&bytes).expect("a pod");
            assert!(pod.is_object());
            let (_, value) = spa::pod::deserialize::PodDeserializer::deserialize_any_from(&bytes)
                .expect("readable");
            let spa::pod::Value::Object(object) = value else {
                panic!("not an object");
            };
            assert_eq!(object.type_, SpaTypes::ObjectParamMeta.as_raw());
            assert_eq!(object.id, ParamType::Meta.as_raw());
            assert_eq!(
                object.properties[0].value,
                spa::pod::Value::Id(spa::utils::Id(spa::sys::SPA_META_VideoCrop))
            );
            assert_eq!(object.properties[1].value, spa::pod::Value::Int(16));
        }

        #[test]
        fn the_token_lives_with_the_other_settings() {
            let name = |file: PathBuf| file.file_name().unwrap().to_string_lossy().into_owned();
            assert!(name(token_file()).starts_with("wayland-screen-cast-token"));
            assert!(name(Wanted::Window.token_file()).starts_with("wayland-window-cast-token"));
            assert_eq!(token_file().parent(), window_token_file().parent());
        }
    }
}

/// X11: copies of the root window, or of one window, at the asked rate, on a
/// thread.
mod x11 {
    use std::os::fd::AsRawFd;
    use std::ptr::NonNull;
    use std::sync::mpsc;
    use std::thread::JoinHandle;

    use x11rb::connection::{Connection, RequestConnection};
    use x11rb::errors::{ConnectionError, ReplyError};
    use x11rb::protocol::composite::{self, ConnectionExt as _};
    use x11rb::protocol::randr::ConnectionExt as _;
    use x11rb::protocol::shm::{self, ConnectionExt as _};
    use x11rb::protocol::xfixes::{self, ConnectionExt as _};
    use x11rb::protocol::xproto::{
        self, AtomEnum, ConnectionExt as _, ImageFormat, ImageOrder, MapState, WindowClass,
    };
    use x11rb::rust_connection::RustConnection;

    use super::*;
    use crate::capture::Candidate;

    x11rb::atom_manager! {
        Atoms: AtomsCookie {
            _NET_CLIENT_LIST,
            _NET_WM_NAME,
            _NET_WM_PID,
            _NET_WM_STATE,
            _NET_WM_STATE_HIDDEN,
            _NET_WM_WINDOW_TYPE,
            _NET_WM_WINDOW_TYPE_NORMAL,
            _NET_WM_WINDOW_TYPE_DIALOG,
            _GTK_FRAME_EXTENTS,
            UTF8_STRING,
        }
    }

    const CLOSED: &str = "That window was closed.";
    const SERVER_GONE: &str = "The X server stopped answering.";
    /// How often a watched window's frame and margins are worked out again:
    /// a window manager may give it a new frame, and an app may change its
    /// margins, as when it's maximized.
    const LOOK_AGAIN: Duration = Duration::from_secs(1);

    fn connect() -> Result<(RustConnection, usize)> {
        x11rb::connect(None).map_err(|e| WatchError(format!("couldn't reach the X server: {e}")))
    }

    pub fn available() -> bool {
        x11rb::connect(None).is_ok_and(|(conn, screen)| pixel_order(&conn, screen).is_some())
    }

    /// Part of a window or pixmap: a screen of the root window, or the part
    /// of a window's own picture that is shown.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct Area {
        x: i16,
        y: i16,
        width: u16,
        height: u16,
    }

    impl Area {
        fn bytes(self) -> usize {
            usize::from(self.width) * usize::from(self.height) * 4
        }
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

    /// How pixels of this visual and depth are laid out, if as four bytes
    /// each.
    fn visual_order(
        conn: &RustConnection,
        screen: usize,
        visual: xproto::Visualid,
        depth: u8,
    ) -> Option<Order> {
        let setup = conn.setup();
        let root = setup.roots.get(screen)?;
        let format = setup.pixmap_formats.iter().find(|f| f.depth == depth)?;
        if format.bits_per_pixel != 32 {
            return None;
        }
        let visual = root
            .allowed_depths
            .iter()
            .filter(|d| d.depth == depth)
            .flat_map(|d| &d.visuals)
            .find(|v| v.visual_id == visual)?;
        order_for(
            setup.image_byte_order == ImageOrder::LSB_FIRST,
            visual.red_mask,
            visual.blue_mask,
        )
    }

    /// How the screen's pixels are laid out, if as four bytes each.
    fn pixel_order(conn: &RustConnection, screen: usize) -> Option<Order> {
        let root = conn.setup().roots.get(screen)?;
        visual_order(conn, screen, root.root_visual, root.root_depth)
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

    /// Whether the pointer can be drawn in: XFixes answers nothing before
    /// it's told which version is spoken.
    fn pointer_available(conn: &RustConnection) -> bool {
        conn.extension_information(xfixes::X11_EXTENSION_NAME)
            .is_ok_and(|info| info.is_some())
            && conn
                .xfixes_query_version(4, 0)
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .is_some()
    }

    // Windows.

    /// Why a window can't be followed any more.
    #[derive(Debug)]
    enum Lost {
        /// It was closed.
        Window,
        /// Its frame went, though the window may still be there: the window
        /// manager may have given it a new one.
        Frame,
        /// The X server went away.
        Connection,
    }

    impl From<ReplyError> for Lost {
        fn from(error: ReplyError) -> Self {
            match error {
                ReplyError::X11Error(_) => Self::Window,
                ReplyError::ConnectionError(_) => Self::Connection,
            }
        }
    }

    impl From<ConnectionError> for Lost {
        fn from(_: ConnectionError) -> Self {
            Self::Connection
        }
    }

    fn property(
        conn: &RustConnection,
        window: xproto::Window,
        property: impl Into<xproto::Atom>,
        kind: impl Into<xproto::Atom>,
    ) -> Option<xproto::GetPropertyReply> {
        conn.get_property(false, window, property, kind, 0, 4096)
            .ok()?
            .reply()
            .ok()
    }

    /// A property of 32-bit values: windows, atoms or numbers.
    fn numbers(
        conn: &RustConnection,
        window: xproto::Window,
        name: impl Into<xproto::Atom>,
        kind: impl Into<xproto::Atom>,
    ) -> Vec<u32> {
        property(conn, window, name, kind)
            .and_then(|reply| reply.value32().map(Iterator::collect))
            .unwrap_or_default()
    }

    /// Bytes as Latin-1, which the older text properties mostly are.
    fn latin1(bytes: &[u8]) -> String {
        bytes.iter().map(|&b| char::from(b)).collect()
    }

    /// The window's title: `_NET_WM_NAME`, or the older `WM_NAME`.
    fn title_of(conn: &RustConnection, atoms: &Atoms, window: xproto::Window) -> String {
        let text = |reply: Option<xproto::GetPropertyReply>| {
            reply.filter(|r| r.format == 8 && !r.value.is_empty())
        };
        if let Some(name) = text(property(
            conn,
            window,
            atoms._NET_WM_NAME,
            atoms.UTF8_STRING,
        )) {
            return String::from_utf8_lossy(&name.value).into_owned();
        }
        text(property(conn, window, AtomEnum::WM_NAME, AtomEnum::ANY))
            .map(|name| {
                if name.type_ == atoms.UTF8_STRING {
                    String::from_utf8_lossy(&name.value).into_owned()
                } else {
                    latin1(&name.value)
                }
            })
            .unwrap_or_default()
    }

    /// The app's name from `WM_CLASS`, which holds two: the program's, then
    /// its class, like "xterm" and "XTerm". The class reads better.
    pub(super) fn class_name(value: &[u8]) -> String {
        let mut names = value.split(|&b| b == 0).filter(|name| !name.is_empty());
        let (program, class) = (names.next(), names.next());
        class.or(program).map(latin1).unwrap_or_default()
    }

    /// The app windows: the window manager's list, or, with no window
    /// manager, whatever sits on the root window.
    fn clients(conn: &RustConnection, root: xproto::Window, atoms: &Atoms) -> Vec<xproto::Window> {
        let listed = numbers(conn, root, atoms._NET_CLIENT_LIST, AtomEnum::WINDOW);
        if !listed.is_empty() {
            return listed;
        }
        conn.query_tree(root)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|tree| tree.children)
            .unwrap_or_default()
    }

    /// The window holding `window` as a child of the root: the window
    /// manager's frame with its title bar, or the window itself without one.
    fn top_level(
        conn: &RustConnection,
        root: xproto::Window,
        window: xproto::Window,
    ) -> std::result::Result<xproto::Window, Lost> {
        let mut at = window;
        for _ in 0..32 {
            let tree = conn.query_tree(at)?.reply()?;
            if tree.parent == root || tree.parent == x11rb::NONE {
                break;
            }
            at = tree.parent;
        }
        Ok(at)
    }

    /// Left, right, top and bottom: the see-through margin where an app that
    /// draws its own title bar (GTK) draws its shadow. Not worth sending.
    fn margin_of(conn: &RustConnection, atoms: &Atoms, window: xproto::Window) -> [u16; 4] {
        match *numbers(conn, window, atoms._GTK_FRAME_EXTENTS, AtomEnum::CARDINAL).as_slice() {
            [left, right, top, bottom] => [left, right, top, bottom].map(|n| n.min(512) as u16),
            _ => [0; 4],
        }
    }

    /// Where a window can be seen now.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct Seen {
        /// The part shown, in the frame's own picture, its border included.
        in_frame: Area,
        /// That part's top left on the root window.
        left: i32,
        top: i32,
    }

    impl Seen {
        /// The same part as it appears on the root window, cut to the root's
        /// size; `None` if it's all off the screen.
        fn on_root(self, root_size: (u16, u16)) -> Option<Area> {
            let (width, height) = (i32::from(root_size.0), i32::from(root_size.1));
            let (left, top) = (self.left.max(0), self.top.max(0));
            let right = (self.left + i32::from(self.in_frame.width)).min(width);
            let bottom = (self.top + i32::from(self.in_frame.height)).min(height);
            (right > left && bottom > top).then(|| Area {
                x: left as i16,
                y: top as i16,
                width: (right - left) as u16,
                height: (bottom - top) as u16,
            })
        }
    }

    /// One app window being followed: which frame holds it, and how to read
    /// that frame's picture.
    #[derive(Debug, Clone, Copy)]
    struct Tracked {
        client: xproto::Window,
        frame: xproto::Window,
        margin: [u16; 4],
        /// How the frame's own picture is laid out; `None` if Watch can't
        /// read it, and the screen is copied instead.
        order: Option<Order>,
        found: Instant,
    }

    impl Tracked {
        fn find(
            conn: &RustConnection,
            screen: usize,
            atoms: &Atoms,
            client: xproto::Window,
        ) -> std::result::Result<Self, Lost> {
            let root = conn.setup().roots[screen].root;
            let frame = top_level(conn, root, client)?;
            // A window manager's frame has no margin of its own; it shows
            // the app's window whole.
            let margin = if frame == client {
                margin_of(conn, atoms, client)
            } else {
                [0; 4]
            };
            let attributes = conn.get_window_attributes(frame)?;
            let geometry = conn.get_geometry(frame)?;
            let (visual, depth) = (attributes.reply()?.visual, geometry.reply()?.depth);
            Ok(Self {
                client,
                frame,
                margin,
                order: visual_order(conn, screen, visual, depth),
                found: Instant::now(),
            })
        }

        /// Where the window can be seen now; `None` while it's minimized or
        /// on another desktop.
        fn now(
            &self,
            conn: &RustConnection,
            root: xproto::Window,
        ) -> std::result::Result<Option<Seen>, Lost> {
            let client = conn.get_window_attributes(self.client)?;
            let geometry = conn.get_geometry(self.frame)?;
            let place = conn.translate_coordinates(self.frame, root, 0, 0)?;
            // The app's window gone means closed; only its frame gone means
            // it may have a new one.
            let client = client.reply()?;
            let (Ok(geometry), Ok(place)) = (geometry.reply(), place.reply()) else {
                return Err(Lost::Frame);
            };
            if client.map_state != MapState::VIEWABLE {
                return Ok(None);
            }
            let [left, right, top, bottom] = self.margin.map(u32::from);
            let border = u32::from(geometry.border_width);
            let width = u32::from(geometry.width).saturating_sub(left + right);
            let height = u32::from(geometry.height).saturating_sub(top + bottom);
            if width == 0 || height == 0 {
                return Ok(None);
            }
            let fit = |n: u32| i16::try_from(n).unwrap_or(i16::MAX);
            Ok(Some(Seen {
                in_frame: Area {
                    x: fit(border + left),
                    y: fit(border + top),
                    width: width.min(u32::from(u16::MAX)) as u16,
                    height: height.min(u32::from(u16::MAX)) as u16,
                },
                left: i32::from(place.dst_x) + left as i32,
                top: i32::from(place.dst_y) + top as i32,
            }))
        }
    }

    /// Every top-level window, for [`super::super::offered_windows`] to
    /// choose from.
    pub fn candidates() -> Result<Vec<Candidate>> {
        let (conn, screen) = connect()?;
        let root = conn.setup().roots[screen].root;
        let atoms = Atoms::new(&conn)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .ok_or_else(|| WatchError("couldn't ask the X server about windows".into()))?;
        Ok(clients(&conn, root, &atoms)
            .into_iter()
            .filter_map(|window| candidate(&conn, screen, &atoms, window))
            .collect())
    }

    fn candidate(
        conn: &RustConnection,
        screen: usize,
        atoms: &Atoms,
        window: xproto::Window,
    ) -> Option<Candidate> {
        let root = conn.setup().roots[screen].root;
        let attributes = conn.get_window_attributes(window).ok()?.reply().ok()?;
        let seen = Tracked::find(conn, screen, atoms, window)
            .ok()?
            .now(conn, root)
            .ok()?;
        let types = numbers(conn, window, atoms._NET_WM_WINDOW_TYPE, AtomEnum::ATOM);
        let ordinary = !attributes.override_redirect
            && attributes.class != WindowClass::INPUT_ONLY
            && (types.is_empty()
                || types.iter().any(|&t| {
                    t == atoms._NET_WM_WINDOW_TYPE_NORMAL || t == atoms._NET_WM_WINDOW_TYPE_DIALOG
                }));
        let state = numbers(conn, window, atoms._NET_WM_STATE, AtomEnum::ATOM);
        let size = seen.map_or((0, 0), |s| (s.in_frame.width, s.in_frame.height));
        Some(Candidate {
            window: ShareableWindow {
                id: u64::from(window),
                app: property(conn, window, AtomEnum::WM_CLASS, AtomEnum::STRING)
                    .map(|reply| class_name(&reply.value))
                    .unwrap_or_default(),
                title: title_of(conn, atoms, window),
                width: u32::from(size.0),
                height: u32::from(size.1),
            },
            process: numbers(conn, window, atoms._NET_WM_PID, AtomEnum::CARDINAL)
                .first()
                .copied()
                .unwrap_or(0),
            layer: if ordinary { 0 } else { 1 },
            visible: seen.is_some() && !state.contains(&atoms._NET_WM_STATE_HIDDEN),
        })
    }

    /// Where a window is shown now, on the root window. One connection is
    /// kept for asking this often, and made again if the server went.
    pub fn window_frame(id: u64) -> Option<(f64, f64, f64, f64)> {
        static HELD: Mutex<Option<(RustConnection, usize, Atoms)>> = Mutex::new(None);
        let client = xproto::Window::try_from(id).ok().filter(|&w| w != 0)?;
        let mut held = HELD.lock().unwrap_or_else(PoisonError::into_inner);
        if held.is_none() {
            let (conn, screen) = connect().ok()?;
            let atoms = Atoms::new(&conn).ok()?.reply().ok()?;
            *held = Some((conn, screen, atoms));
        }
        let (conn, screen, atoms) = held.as_ref()?;
        let root = conn.setup().roots[*screen].root;
        match Tracked::find(conn, *screen, atoms, client).and_then(|t| t.now(conn, root)) {
            Ok(seen) => seen.map(|s| {
                (
                    f64::from(s.left),
                    f64::from(s.top),
                    f64::from(s.in_frame.width),
                    f64::from(s.in_frame.height),
                )
            }),
            Err(Lost::Connection) => {
                *held = None;
                None
            }
            Err(_) => None,
        }
    }

    // Capturing.

    pub struct Capture {
        /// Dropped to stop the thread.
        stop: Option<mpsc::Sender<()>>,
        thread: Option<JoinHandle<()>>,
        pub(super) ended: Ended,
    }

    impl Capture {
        pub fn start(options: &CaptureOptions, on_frame: OnFrame) -> Result<Self> {
            let (conn, screen) = connect()?;
            let root = conn.setup().roots[screen].root;
            let pointer = options.show_pointer && pointer_available(&conn);
            let every = Duration::from_secs_f64(1.0 / f64::from(options.fps.max(1)));
            let ended = Ended::default();
            let (stop, stopped) = mpsc::channel();
            let work: Box<dyn FnOnce() + Send> = match options.target {
                CaptureTarget::Screen { origin } => {
                    let order = pixel_order(&conn, screen).ok_or_else(unreadable)?;
                    let area = area_at(&conn, root, origin)?;
                    let copying = Copying {
                        conn,
                        root,
                        area,
                        order,
                        max_size: options.max_size,
                        every,
                        pointer,
                    };
                    let ended = ended.clone();
                    Box::new(move || copy(copying, on_frame, &stopped, &ended))
                }
                CaptureTarget::Window(id) => {
                    let window = WindowCopying::new(conn, screen, id)?;
                    let looks = Looks {
                        max_size: options.max_size,
                        every,
                        pointer,
                    };
                    let ended = ended.clone();
                    Box::new(move || copy_window(window, looks, on_frame, &stopped, &ended))
                }
            };
            let thread = std::thread::Builder::new()
                .name("deskmesh-watch-x11".into())
                .spawn(work)
                .map_err(|e| WatchError(format!("couldn't start watching: {e}")))?;
            Ok(Self {
                stop: Some(stop),
                thread: Some(thread),
                ended,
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

    fn unreadable() -> WatchError {
        WatchError("this screen's colours aren't laid out in a way Watch can read".into())
    }

    /// Waits until the next picture is due. False once the capture is
    /// dropped.
    fn wait(next: &mut Instant, every: Duration, stopped: &mpsc::Receiver<()>) -> bool {
        match stopped.recv_timeout(next.saturating_duration_since(Instant::now())) {
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            _ => return false,
        }
        *next = (*next + every).max(Instant::now());
        true
    }

    /// The pointer's picture and place, if it's to be drawn.
    fn pointer_now(conn: &RustConnection, wanted: bool) -> Option<xfixes::GetCursorImageReply> {
        wanted
            .then(|| conn.xfixes_get_cursor_image().ok()?.reply().ok())
            .flatten()
    }

    /// Draws the pointer, if any, into a picture whose top left is at
    /// `left`, `top` on the root window.
    fn draw_pointer_at(
        bytes: &mut [u8],
        size: (usize, usize),
        order: Order,
        cursor: Option<&xfixes::GetCursorImageReply>,
        (left, top): (i32, i32),
    ) {
        if let Some(c) = cursor {
            let pointer = Pointer {
                pixels: &c.cursor_image,
                width: usize::from(c.width),
                height: usize::from(c.height),
                left: i32::from(c.x) - i32::from(c.xhot) - left,
                top: i32::from(c.y) - i32::from(c.yhot) - top,
            };
            draw_pointer(bytes, size.0, size.1, order, &pointer);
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
    fn copy(copying: Copying, mut on_frame: OnFrame, stopped: &mpsc::Receiver<()>, ended: &Ended) {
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
        let mut source = Source::new(&conn, area.bytes());
        let (mut bytes, mut last, mut scratch) = (Vec::new(), Vec::new(), Vec::new());
        let mut last_pointer = None;
        let mut next = Instant::now();
        while wait(&mut next, every, stopped) {
            if source.read(&conn, root, area, &mut bytes).is_err() {
                // Shared memory can fail where plain copies work, as over a
                // network. A plain copy failing means the screen is gone.
                if matches!(source, Source::Shared(_)) {
                    source = Source::Plain;
                    continue;
                }
                ended.set("That screen can't be read any more.");
                return;
            }
            let cursor = pointer_now(&conn, pointer);
            let place = cursor.as_ref().map(|c| (c.x, c.y, c.cursor_serial));
            if bytes == last && place == last_pointer {
                continue;
            }
            last.clone_from(&bytes);
            last_pointer = place;
            draw_pointer_at(
                &mut bytes,
                (width, height),
                order,
                cursor.as_ref(),
                (i32::from(area.x), i32::from(area.y)),
            );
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

    /// How a capture should look, whatever it's of.
    struct Looks {
        max_size: (usize, usize),
        every: Duration,
        pointer: bool,
    }

    /// One copy of a window's picture.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct Grabbed {
        width: usize,
        height: usize,
        order: Order,
        /// Its top left on the root window.
        left: i32,
        top: i32,
    }

    /// Copies one window: from its own off-screen picture where the server
    /// has Composite, so windows in front of it don't matter, else from the
    /// screen where it shows.
    struct WindowCopying {
        conn: RustConnection,
        screen: usize,
        atoms: Atoms,
        client: xproto::Window,
        /// `None` until worked out again.
        tracked: Option<Tracked>,
        /// Composite is there, and this is the name its pictures get.
        composite: Option<xproto::Pixmap>,
        /// The frame asked to be kept off-screen.
        redirected: Option<xproto::Window>,
        /// How the root window's pixels are laid out, for copies from it.
        root_order: Option<Order>,
        source: Source,
    }

    impl WindowCopying {
        fn new(conn: RustConnection, screen: usize, id: u64) -> Result<Self> {
            let closed = || WatchError("that window was closed".into());
            let client = xproto::Window::try_from(id)
                .ok()
                .filter(|&w| w != 0)
                .ok_or_else(closed)?;
            let atoms = Atoms::new(&conn)
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .ok_or_else(|| WatchError("couldn't ask the X server about windows".into()))?;
            let tracked =
                Tracked::find(&conn, screen, &atoms, client).map_err(|lost| match lost {
                    Lost::Connection => WatchError(SERVER_GONE.into()),
                    Lost::Window | Lost::Frame => closed(),
                })?;
            // Composite answers nothing before it's told which version is
            // spoken. Naming a window's picture came with version 0.2.
            let composite = conn
                .extension_information(composite::X11_EXTENSION_NAME)
                .is_ok_and(|info| info.is_some())
                && conn
                    .composite_query_version(0, 4)
                    .ok()
                    .and_then(|cookie| cookie.reply().ok())
                    .is_some_and(|v| (v.major_version, v.minor_version) >= (0, 2));
            let composite = if composite {
                conn.generate_id().ok()
            } else {
                None
            };
            let root_order = pixel_order(&conn, screen);
            if tracked.order.is_none() && root_order.is_none() {
                return Err(unreadable());
            }
            Ok(Self {
                conn,
                screen,
                atoms,
                client,
                tracked: Some(tracked),
                composite,
                redirected: None,
                root_order,
                source: Source::Plain,
            })
        }

        /// Copies the window's picture into `out` as it is now. `None` while
        /// it can't be seen, as when minimized.
        fn grab(&mut self, out: &mut Vec<u8>) -> std::result::Result<Option<Grabbed>, Lost> {
            let tracked = match self.tracked {
                Some(t) if t.found.elapsed() < LOOK_AGAIN => t,
                _ => {
                    let found = Tracked::find(&self.conn, self.screen, &self.atoms, self.client);
                    // Not even its frame is there any more: it's closed.
                    let found = found.map_err(|lost| match lost {
                        Lost::Frame => Lost::Window,
                        other => other,
                    })?;
                    *self.tracked.insert(found)
                }
            };
            let root = self.conn.setup().roots[self.screen].root;
            let seen = match tracked.now(&self.conn, root) {
                Ok(Some(seen)) => seen,
                Ok(None) => return Ok(None),
                Err(Lost::Frame) => {
                    self.tracked = None;
                    return Ok(None);
                }
                Err(lost) => return Err(lost),
            };
            if let (Some(pixmap), Some(order)) = (self.composite, tracked.order)
                && self.read_own_picture(tracked.frame, pixmap, seen.in_frame, out)
            {
                return Ok(Some(Grabbed {
                    width: usize::from(seen.in_frame.width),
                    height: usize::from(seen.in_frame.height),
                    order,
                    left: seen.left,
                    top: seen.top,
                }));
            }
            // Without Composite: what of it is on the screen, windows in
            // front included.
            let root_screen = &self.conn.setup().roots[self.screen];
            let size = (root_screen.width_in_pixels, root_screen.height_in_pixels);
            let (Some(order), Some(area)) = (self.root_order, seen.on_root(size)) else {
                return Ok(None);
            };
            if !self.source.fits(area.bytes()) {
                self.source.release(&self.conn);
                self.source = Source::new(&self.conn, area.bytes());
            }
            if self.source.read(&self.conn, root, area, out).is_err() {
                if matches!(self.source, Source::Shared(_)) {
                    self.source.release(&self.conn);
                    self.source = Source::Plain;
                    return Ok(None);
                }
                return Err(Lost::Connection);
            }
            Ok(Some(Grabbed {
                width: usize::from(area.width),
                height: usize::from(area.height),
                order,
                left: i32::from(area.x),
                top: i32::from(area.y),
            }))
        }

        /// Copies the part of the frame's own picture that is shown. False
        /// if the server wouldn't, and the screen should be copied instead.
        fn read_own_picture(
            &mut self,
            frame: xproto::Window,
            pixmap: xproto::Pixmap,
            area: Area,
            out: &mut Vec<u8>,
        ) -> bool {
            let conn = &self.conn;
            if self.redirected != Some(frame) {
                // Kept off-screen, and so whole, only while this connection
                // lasts: closing it hands the window back as it was.
                let redirected = conn
                    .composite_redirect_window(frame, composite::Redirect::AUTOMATIC)
                    .ok()
                    .and_then(|cookie| cookie.check().ok());
                if redirected.is_none() {
                    return false;
                }
                self.redirected = Some(frame);
            }
            // A new name each time: a window made bigger gets a new picture.
            let named = conn
                .composite_name_window_pixmap(frame, pixmap)
                .ok()
                .and_then(|cookie| cookie.check().ok());
            if named.is_none() {
                return false;
            }
            if !self.source.fits(area.bytes()) {
                self.source.release(conn);
                self.source = Source::new(conn, area.bytes());
            }
            let mut read = self.source.read(conn, pixmap, area, out);
            if read.is_err() && matches!(self.source, Source::Shared(_)) {
                self.source.release(conn);
                self.source = Source::Plain;
                read = self.source.read(conn, pixmap, area, out);
            }
            if let Ok(cookie) = conn.free_pixmap(pixmap) {
                cookie.ignore_error();
            }
            read.is_ok()
        }
    }

    /// The thread for one window: like [`copy`], until the window closes.
    fn copy_window(
        mut window: WindowCopying,
        looks: Looks,
        mut on_frame: OnFrame,
        stopped: &mpsc::Receiver<()>,
        ended: &Ended,
    ) {
        let (mut bytes, mut last, mut scratch) = (Vec::new(), Vec::new(), Vec::new());
        let mut last_seen = None;
        let mut next = Instant::now();
        while wait(&mut next, looks.every, stopped) {
            let grabbed = match window.grab(&mut bytes) {
                Ok(Some(grabbed)) => grabbed,
                // Minimized or on another desktop: the last picture stays.
                Ok(None) => continue,
                Err(Lost::Connection) => {
                    ended.set(SERVER_GONE);
                    return;
                }
                Err(Lost::Window | Lost::Frame) => {
                    ended.set(CLOSED);
                    return;
                }
            };
            let cursor = pointer_now(&window.conn, looks.pointer);
            let seen = (
                grabbed,
                cursor.as_ref().map(|c| (c.x, c.y, c.cursor_serial)),
            );
            if bytes == last && last_seen == Some(seen) {
                continue;
            }
            last.clone_from(&bytes);
            last_seen = Some(seen);
            let size = (grabbed.width, grabbed.height);
            draw_pointer_at(
                &mut bytes,
                size,
                grabbed.order,
                cursor.as_ref(),
                (grabbed.left, grabbed.top),
            );
            let frame = Frame {
                bytes: &bytes,
                width: size.0,
                height: size.1,
                stride: size.0 * 4,
                order: grabbed.order,
            };
            if let Some(picture) = picture_from(frame, looks.max_size, &mut scratch) {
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
        /// Shared memory of `len` bytes where the server offers it.
        fn new(conn: &RustConnection, len: usize) -> Self {
            SharedImage::new(conn, len).map_or(Self::Plain, Self::Shared)
        }

        /// Whether a copy of `len` bytes fits.
        fn fits(&self, len: usize) -> bool {
            match self {
                Self::Shared(shared) => shared.len >= len,
                Self::Plain => true,
            }
        }

        /// Lets the server forget the shared memory before it's replaced.
        fn release(&self, conn: &RustConnection) {
            if let Self::Shared(shared) = self
                && let Ok(cookie) = conn.shm_detach(shared.segment)
            {
                cookie.ignore_error();
            }
        }

        fn read(
            &self,
            conn: &RustConnection,
            drawable: xproto::Drawable,
            area: Area,
            out: &mut Vec<u8>,
        ) -> std::result::Result<(), Box<dyn std::error::Error>> {
            match self {
                Self::Shared(shared) => {
                    conn.shm_get_image(
                        drawable,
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
                    out.extend_from_slice(shared.bytes(area.bytes()));
                }
                Self::Plain => {
                    *out = conn
                        .get_image(
                            ImageFormat::Z_PIXMAP,
                            drawable,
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

    // SAFETY: the mapping is only read, and only by whoever owns this.
    unsafe impl Send for SharedImage {}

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
                if let Ok(cookie) = conn.shm_detach(segment) {
                    cookie.ignore_error();
                }
                return None;
            }
            Some(Self {
                segment,
                memory: NonNull::new(memory)?,
                len,
            })
        }

        /// The first `len` bytes, or all there are.
        fn bytes(&self, len: usize) -> &[u8] {
            // SAFETY: mapped for `self.len` bytes until drop. The server has
            // finished writing, as its answer to the request came.
            unsafe {
                std::slice::from_raw_parts(self.memory.as_ptr().cast::<u8>(), len.min(self.len))
            }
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
        use x11rb::wrapper::ConnectionExt as _;

        use super::*;

        #[test]
        fn the_class_names_the_app() {
            assert_eq!(class_name(b"xterm\0XTerm\0"), "XTerm");
            assert_eq!(class_name(b"xmessage\0"), "xmessage");
            assert_eq!(class_name(b""), "");
        }

        #[test]
        fn a_window_partly_off_the_screen_is_cut_to_it() {
            let seen = Seen {
                in_frame: Area {
                    x: 0,
                    y: 0,
                    width: 400,
                    height: 300,
                },
                left: -100,
                top: 900,
            };
            assert_eq!(
                seen.on_root((1920, 1080)),
                Some(Area {
                    x: 0,
                    y: 900,
                    width: 300,
                    height: 180
                })
            );
            let gone = Seen { left: 2000, ..seen };
            assert_eq!(gone.on_root((1920, 1080)), None);
        }

        /// Needs an X server; CI runs it under Xvfb.
        #[test]
        #[ignore = "needs an X11 display"]
        fn copies_an_x11_screen() {
            let (frames, came) = mpsc::sync_channel(4);
            let options = CaptureOptions {
                target: CaptureTarget::Screen { origin: (0.0, 0.0) },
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

        /// A plain window filled with one colour, shown at once.
        fn show_window(
            conn: &RustConnection,
            screen: usize,
            place: (i16, i16, u16, u16),
            colour: u32,
            title: &[u8],
        ) -> xproto::Window {
            let root = &conn.setup().roots[screen];
            let window = conn.generate_id().expect("an id");
            conn.create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                window,
                root.root,
                place.0,
                place.1,
                place.2,
                place.3,
                0,
                WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &xproto::CreateWindowAux::new().background_pixel(colour),
            )
            .expect("sent")
            .check()
            .expect("made");
            conn.change_property8(
                xproto::PropMode::REPLACE,
                window,
                AtomEnum::WM_NAME,
                AtomEnum::STRING,
                title,
            )
            .expect("sent");
            conn.change_property8(
                xproto::PropMode::REPLACE,
                window,
                AtomEnum::WM_CLASS,
                AtomEnum::STRING,
                b"deskmesh-test\0DeskMeshTest\0",
            )
            .expect("sent");
            conn.map_window(window).expect("sent");
            conn.sync().expect("shown");
            window
        }

        /// The colour at the middle of a grabbed picture, as 0xRRGGBB.
        fn middle(bytes: &[u8], grabbed: Grabbed) -> u32 {
            let at = ((grabbed.height / 2) * grabbed.width + grabbed.width / 2) * 4;
            let o = grabbed.order;
            u32::from(bytes[at + o.r]) << 16
                | u32::from(bytes[at + o.g]) << 8
                | u32::from(bytes[at + o.b])
        }

        const RED: u32 = 0x00c0_2020;
        const BLUE: u32 = 0x0020_20c0;

        /// Lists, places and copies one window, also behind another one and
        /// after it's made bigger, and notices when it's closed.
        #[test]
        #[ignore = "needs an X11 display"]
        fn copies_one_x11_window_until_it_closes() {
            let (conn, screen) = x11rb::connect(None).expect("an X server");
            let window = show_window(&conn, screen, (140, 90, 320, 200), RED, b"Red test window");
            let id = u64::from(window);

            let listed = crate::capture::list_windows().expect("a list");
            let found = listed.iter().find(|w| w.id == id).expect("listed");
            assert_eq!(
                (found.app.as_str(), found.title.as_str()),
                ("DeskMeshTest", "Red test window")
            );
            assert_eq!((found.width, found.height), (320, 200));
            assert_eq!(
                super::super::window_frame(id),
                Some((140.0, 90.0, 320.0, 200.0))
            );

            let (copier, _) = x11rb::connect(None).expect("an X server");
            let mut copying = WindowCopying::new(copier, screen, id).expect("found");
            let composite = copying.composite;
            let mut bytes = Vec::new();
            let grabbed = copying.grab(&mut bytes).expect("there").expect("seen");
            assert_eq!((grabbed.width, grabbed.height), (320, 200));
            assert_eq!((grabbed.left, grabbed.top), (140, 90));
            assert_eq!(middle(&bytes, grabbed), RED);

            // From the screen, as without Composite.
            copying.composite = None;
            let grabbed = copying.grab(&mut bytes).expect("there").expect("seen");
            assert_eq!(middle(&bytes, grabbed), RED);
            copying.composite = composite;

            // Another window in front.
            let cover = show_window(&conn, screen, (100, 50, 400, 300), BLUE, b"Blue cover");
            let grabbed = copying.grab(&mut bytes).expect("there").expect("seen");
            if composite.is_some() {
                assert_eq!(
                    middle(&bytes, grabbed),
                    RED,
                    "the window, not the one in front"
                );
            }
            conn.destroy_window(cover).expect("sent");

            // Made bigger.
            conn.configure_window(
                window,
                &xproto::ConfigureWindowAux::new().width(400).height(260),
            )
            .expect("sent");
            conn.sync().expect("done");
            let grabbed = copying.grab(&mut bytes).expect("there").expect("seen");
            assert_eq!((grabbed.width, grabbed.height), (400, 260));
            assert_eq!(bytes.len(), 400 * 260 * 4);
            assert_eq!(middle(&bytes, grabbed), RED);

            conn.destroy_window(window).expect("sent");
            conn.sync().expect("done");
            assert!(matches!(copying.grab(&mut bytes), Err(Lost::Window)));
            assert_eq!(super::super::window_frame(id), None);
        }

        /// The whole way: pictures of a window come, and the capture says so
        /// when the window closes.
        #[test]
        #[ignore = "needs an X11 display"]
        fn a_window_capture_ends_when_the_window_closes() {
            let (conn, screen) = x11rb::connect(None).expect("an X server");
            let window = show_window(&conn, screen, (600, 400, 256, 144), BLUE, b"Closing soon");
            let (frames, came) = mpsc::sync_channel(4);
            let options = CaptureOptions {
                target: CaptureTarget::Window(u64::from(window)),
                scale: 1.0,
                max_size: (1920, 1080),
                fps: 20,
                show_pointer: true,
            };
            let capture = super::super::Capture::start(
                &options,
                Box::new(move |picture| {
                    let _ = frames.try_send(picture.size());
                }),
            )
            .expect("capture starts");
            let size = came
                .recv_timeout(Duration::from_secs(5))
                .expect("a picture comes");
            assert_eq!(size, (256, 144));
            assert_eq!(capture.ended(), None);
            conn.destroy_window(window).expect("sent");
            conn.sync().expect("done");
            let start = Instant::now();
            while capture.ended().is_none() && start.elapsed() < Duration::from_secs(5) {
                std::thread::sleep(Duration::from_millis(20));
            }
            assert_eq!(capture.ended().as_deref(), Some(CLOSED));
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

    /// An 8 × 6 picture with `pad` bytes after each row (but the last): black,
    /// but red in the 4 × 2 block whose top left is at 2, 1.
    fn window_in_black(order: Order, pad: usize) -> Vec<u8> {
        let stride = 8 * 4 + pad;
        let mut bytes = vec![0xAB; stride * 5 + 8 * 4];
        for y in 0..6 {
            for x in 0..8 {
                let at = y * stride + x * 4;
                bytes[at..at + 4].fill(0);
                if (2..6).contains(&x) && (1..3).contains(&y) {
                    bytes[at + order.r] = 200;
                }
            }
        }
        bytes
    }

    fn frame_of(bytes: &[u8], pad: usize, order: Order) -> Frame<'_> {
        Frame {
            bytes,
            width: 8,
            height: 6,
            stride: 8 * 4 + pad,
            order,
        }
    }

    #[test]
    fn a_crop_keeps_only_the_marked_part() {
        let crop = Crop {
            left: 2,
            top: 1,
            width: 4,
            height: 2,
        };
        for order in [BGRX, RGBX, XRGB, XBGR] {
            for pad in [0, 12] {
                let bytes = window_in_black(order, pad);
                let frame = frame_of(&bytes, pad, order);
                let cropped = frame.cropped(crop).expect("inside");
                assert_eq!((cropped.width, cropped.height), (4, 2), "{order:?}");
                // The same rows, so the same stride, padding and all.
                assert_eq!(cropped.stride, 8 * 4 + pad);
                assert_eq!(cropped.order, order);
                let mut out = Vec::new();
                shrink_to_bgra(cropped, (4, 2), &mut out);
                for pixel in out.as_chunks::<4>().0 {
                    assert_eq!(pixel, &[0, 0, 200, 255], "{order:?} pad {pad}");
                }
                let picture =
                    picture_from(cropped, (1920, 1080), &mut Vec::new()).expect("a picture");
                assert_eq!(picture.size(), (4, 2), "{order:?} pad {pad}");
            }
        }
    }

    #[test]
    fn a_crop_is_cut_to_the_picture() {
        let bytes = window_in_black(BGRX, 12);
        let frame = frame_of(&bytes, 12, BGRX);
        let cut = |left, top, width, height| {
            frame
                .cropped(Crop {
                    left,
                    top,
                    width,
                    height,
                })
                .map(|f| (f.width, f.height))
        };
        // The whole picture, and more than it.
        assert_eq!(cut(0, 0, 8, 6), Some((8, 6)));
        assert_eq!(cut(-2, -1, 100, 100), Some((8, 6)));
        assert_eq!(cut(i32::MIN, i32::MIN, u32::MAX, u32::MAX), Some((8, 6)));
        // Hanging over an edge.
        assert_eq!(cut(-2, -1, 5, 4), Some((3, 3)));
        // Over the bottom right corner, where the last row has no padding.
        assert_eq!(cut(6, 4, 10, 10), Some((2, 2)));
        let corner = frame
            .cropped(Crop {
                left: 6,
                top: 4,
                width: 2,
                height: 2,
            })
            .expect("inside");
        assert_eq!(corner.bytes.len(), corner.stride + 2 * 4);
        // Nothing left of it.
        assert_eq!(cut(8, 0, 2, 2), None);
        assert_eq!(cut(0, 6, 2, 2), None);
        assert_eq!(cut(-5, -5, 3, 3), None);
        assert_eq!(cut(0, 0, 0, 6), None);
        assert_eq!(cut(0, 0, 8, 0), None);
        assert_eq!(cut(i32::MAX, 0, u32::MAX, 1), None);
    }

    #[test]
    fn a_crop_of_a_short_frame_is_refused() {
        let bytes = window_in_black(BGRX, 0);
        let frame = frame_of(&bytes[..bytes.len() - 4], 0, BGRX);
        let crop = Crop {
            left: 4,
            top: 4,
            width: 4,
            height: 2,
        };
        assert!(frame.cropped(crop).is_none());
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
