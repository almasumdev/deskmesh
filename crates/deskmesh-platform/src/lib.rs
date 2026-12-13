//! Operating-system backends: capturing and injecting keyboard and mouse
//! input, reading and watching the clipboard, and describing screens.
//!
//! Each OS lives in its own module. The rest of DeskMesh only sees the
//! platform-neutral interface exported from here.

use std::fmt;
use std::sync::Mutex;

#[cfg(any(target_os = "macos", test))]
mod clicks;
mod clipboard;
mod hold;
pub use clipboard::{Clipboard, ClipboardChange, ClipboardContent};
pub use hold::keep_in_memory;

#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "macos")]
use mac as imp;

#[cfg(windows)]
mod win;
#[cfg(windows)]
use win as imp;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as imp;

#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
mod unsupported;
#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
use unsupported as imp;

pub use imp::{Capture, Injector};
#[cfg(target_os = "macos")]
pub use mac::double_click_interval;

type NoteSink = Box<dyn Fn(&str) + Send + Sync>;
static NOTES: std::sync::OnceLock<NoteSink> = std::sync::OnceLock::new();

/// Where the backends' own notes go: trouble with the desktop that the user
/// never sees, kept for working out later what happened. Until this is set
/// they go to standard error, which nobody reads when the app starts at login.
pub fn on_note(sink: impl Fn(&str) + Send + Sync + 'static) {
    let _ = NOTES.set(Box::new(sink));
}

/// Writes a line to the app's log (or standard error before it has one).
pub fn note(message: impl fmt::Display) {
    let message = message.to_string();
    match NOTES.get() {
        Some(sink) => sink(&message),
        None => eprintln!("{message}"),
    }
}

/// Sends the network library's warnings to the log, such as a packet the
/// system refused to send. The same warning goes in at most once a minute.
pub fn note_network_warnings() {
    struct Network(Mutex<std::collections::HashMap<String, std::time::Instant>>);
    impl log::Log for Network {
        fn enabled(&self, meta: &log::Metadata) -> bool {
            meta.level() <= log::Level::Warn
                && (meta.target().starts_with("quinn") || meta.target().starts_with("deskmesh"))
        }
        fn log(&self, record: &log::Record) {
            if !self.enabled(record.metadata()) {
                return;
            }
            let line = format!("network: {}", record.args());
            let mut seen = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            seen.retain(|_, at| at.elapsed() < std::time::Duration::from_secs(60));
            if seen.contains_key(&line) {
                return;
            }
            seen.insert(line.clone(), std::time::Instant::now());
            drop(seen);
            note(line);
        }
        fn flush(&self) {}
    }
    let logger = Box::leak(Box::new(Network(Mutex::new(Default::default()))));
    if log::set_logger(logger).is_ok() {
        log::set_max_level(log::LevelFilter::Warn);
    }
}

/// The operating system this build targets.
pub fn os_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "macOS"
    } else if cfg!(target_os = "windows") {
        "Windows"
    } else if cfg!(target_os = "linux") {
        "Linux"
    } else {
        "unknown"
    }
}

/// One physical display.
///
/// Position and size are in the OS's global desktop coordinates: points on
/// macOS, physical pixels on Windows. `scale` converts points to pixels on
/// macOS and pixels to 96-DPI units on Windows. X11 works in pixels, and scale
/// is 1.
#[derive(Debug, Clone, PartialEq)]
pub struct ScreenInfo {
    pub id: u32,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub scale: f64,
    pub primary: bool,
    /// How wide the picture really is, in millimetres, when the display says
    /// and the answer is believable. With this, the same hand movement can
    /// cover the same distance on every screen.
    pub width_mm: Option<f64>,
}

/// A display's stated width, if it gives a believable sharpness for the number
/// of pixels across it. Televisions, projectors and virtual machines often
/// state nothing, or nonsense.
#[cfg_attr(
    not(any(target_os = "macos", windows, target_os = "linux")),
    allow(dead_code)
)]
pub(crate) fn believable_width_mm(pixels_across: f64, width_mm: f64) -> Option<f64> {
    if !(width_mm.is_finite() && width_mm > 0.0 && pixels_across > 0.0) {
        return None;
    }
    let per_inch = pixels_across / (width_mm / 25.4);
    (50.0..=400.0).contains(&per_inch).then_some(width_mm)
}

/// OS permissions DeskMesh needs. Always granted on Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Permissions {
    /// Needed to inject input and to block local input while controlling
    /// another computer (macOS "Accessibility").
    pub accessibility: bool,
    /// Needed to read the keyboard and mouse (macOS "Input Monitoring").
    pub input_monitoring: bool,
}

impl Permissions {
    pub fn all_granted(&self) -> bool {
        self.accessibility && self.input_monitoring
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

/// An input event as seen by this OS, before translation to the wire format.
///
/// `Key::code` is the OS-native physical key code: the virtual key code on
/// macOS, the scan code on Windows (with `0xE000` added for extended keys), the
/// keycode on X11.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RawEvent {
    /// Pointer moved. `x`/`y` is the position the OS reports, `dx`/`dy` the
    /// movement since the previous event.
    Motion {
        x: f64,
        y: f64,
        dx: f64,
        dy: f64,
    },
    Button {
        button: MouseButton,
        pressed: bool,
        /// Which click in a row this is. Only macOS reports it; Windows apps
        /// work it out from timing, so there it is always 1.
        clicks: i64,
    },
    /// Scroll in wheel notches (lines). Positive `dy` scrolls up, positive
    /// `dx` scrolls right.
    Scroll {
        dx: f64,
        dy: f64,
    },
    Key {
        code: u32,
        pressed: bool,
    },
}

/// Where a captured event came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// A real keyboard or mouse.
    Device,
    /// Generated by another program (remote desktop, automation, another
    /// keyboard and mouse sharing tool).
    OtherApp,
    /// Injected by DeskMesh itself. Only reported by
    /// `Capture::start_including_injected`.
    DeskMesh,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlatformError {
    /// This OS is not supported yet.
    Unsupported,
    /// The OS refused because a permission is missing. Says which one.
    PermissionDenied(&'static str),
    /// Any other OS error.
    Os(String),
}

impl fmt::Display for PlatformError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => write!(f, "this operating system is not supported yet"),
            Self::PermissionDenied(what) => write!(f, "permission missing: {what}"),
            Self::Os(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for PlatformError {}

pub type Result<T> = std::result::Result<T, PlatformError>;

/// Lists the connected displays.
pub fn screens() -> Result<Vec<ScreenInfo>> {
    imp::screens()
}

/// Reports which input permissions this process currently has.
pub fn permissions() -> Permissions {
    imp::permissions()
}

/// Asks the OS to show its permission prompts for anything still missing.
pub fn request_permissions() {
    imp::request_permissions()
}

/// Asks the OS for the Accessibility permission and shows where to turn it on.
pub fn request_accessibility() {
    imp::request_accessibility()
}

/// Asks the OS for the Input Monitoring permission and shows where to turn it on.
pub fn request_input_monitoring() {
    imp::request_input_monitoring()
}

/// Something on this computer currently stopping keyboard and mouse sharing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Obstacle {
    /// Windows: the active window runs as administrator, and Windows drops
    /// input sent to it from a normal program.
    AdminWindow,
    /// macOS: a password field turned on Secure Input, which hides key
    /// presses from DeskMesh.
    SecureInput,
    /// Wayland: the desktop said no when asked to allow sharing.
    DesktopRefused,
    /// Windows: a sign-in screen or administrator prompt is showing, which no
    /// program can send input to or read input from.
    SecureScreen,
    /// Wayland: the desktop isn't taking input from DeskMesh right now. It ends
    /// that when the screen locks, and it takes a moment to set up after
    /// starting or unlocking.
    NotReady,
}

/// Whether local input is only reported at screen edges and while forwarding.
pub fn reports_only_edge_arrivals() -> bool {
    imp::reports_only_edge_arrivals()
}

pub fn input_obstacle() -> Option<Obstacle> {
    imp::input_obstacle()
}

/// Closes the console window Windows opens for an app started outside a
/// terminal. Does nothing elsewhere.
pub fn hide_own_console() {
    imp::hide_own_console()
}

/// Stops the raw keyboard input the window toolkit signs up for at startup.
/// While a window of ours is in front, Windows then skips our own low-level
/// keyboard hook, and typing never reaches the other computer. Call it once the
/// event loop is running. Does nothing elsewhere.
#[cfg(windows)]
pub fn stop_raw_keyboard_input() {
    imp::stop_raw_keyboard_input()
}

#[cfg(not(windows))]
pub fn stop_raw_keyboard_input() {}

/// Shows the normal pointer again if DeskMesh hid it (Windows hides it
/// system-wide while forwarding).
pub fn restore_cursor() {
    imp::restore_cursor()
}

/// Waits for process `pid` to end, then shows the normal pointer again, in
/// case that process was killed while it had the pointer hidden. Windows runs
/// this in a small helper process. Does nothing elsewhere.
pub fn cursor_guard(pid: u32) {
    imp::cursor_guard(pid)
}

/// Keeps DeskMesh quick to respond while it runs in the background. A Mac would
/// otherwise put it into App Nap between uses, which delays its timers and
/// network handling. Does nothing elsewhere.
pub fn stay_responsive() {
    imp::stay_responsive()
}

/// Brings this app's window in front of other apps' windows, for when it is
/// opened from the menu bar or tray. Only a Mac needs telling. Call it from the
/// main thread.
pub fn bring_to_front() {
    #[cfg(target_os = "macos")]
    mac::bring_to_front();
}

/// Puts the thread that calls it ahead of ordinary work. For the threads the
/// pointer and keys pass through: on a computer that is busy or short of memory
/// they would otherwise wait their turn, and the pointer would lag. Does
/// nothing on Linux, which only lets privileged programs do this.
pub fn prioritize_this_thread() {
    imp::prioritize_this_thread()
}

/// Puts the thread that calls it behind ordinary work, for slow jobs that must
/// not compete with the pointer.
pub fn deprioritize_this_thread() {
    imp::deprioritize_this_thread()
}

/// If this computer is short of memory right now, a word for how badly. Only a
/// Mac says.
pub fn memory_pressure() -> Option<&'static str> {
    imp::memory_pressure()
}

/// Runs `cleanup`, and waits for it, when the app is being ended from outside
/// its own code: Windows shutting down, restarting or signing out, and a Mac
/// quitting the app or doing any of those. Then the other computers hear at once
/// that this one is going, rather than stay held by it until it stops. It may
/// also run when the app ends by itself, so `cleanup` has to cope with having
/// nothing left to do. Linux asks with a signal, which the app handles.
pub fn on_session_end(cleanup: impl Fn() + Send + Sync + 'static) {
    imp::on_session_end(cleanup)
}

/// Whether the system has this key down, by its native code as in
/// [`RawEvent::Key`]. `None` where the system can't be asked. Only keys whose
/// presses the system saw itself can be asked about: not ones held back from it
/// while another computer is being controlled.
pub fn key_is_down(code: u32) -> Option<bool> {
    imp::key_is_down(code)
}

/// Whether the system has any mouse button down. `None` where it can't be asked.
pub fn any_button_down() -> Option<bool> {
    imp::any_button_down()
}

/// Current pointer position in global desktop coordinates.
pub fn pointer_position() -> Result<(f64, f64)> {
    imp::pointer_position()
}

/// Where the pointer really is now, in the same desktop coordinates as
/// [`ScreenInfo`] and a watched window's frame (points on macOS, physical
/// pixels on Windows, the root window's on X11). Cheap enough to ask 30 times
/// a second. `None` where the system won't say: on Wayland, which never tells
/// programs, rather than the last place DeskMesh put it.
pub fn pointer_now() -> Option<(f64, f64)> {
    imp::pointer_now()
}

/// The window in front at a point of the desktop, by the id the system gives
/// it: the top-level window's handle on Windows, its window number on macOS.
/// `None` where that can't be asked.
#[cfg(any(target_os = "macos", windows))]
pub fn window_at(x: f64, y: f64) -> Option<u64> {
    imp::window_at(x, y)
}

#[cfg(not(any(target_os = "macos", windows)))]
pub fn window_at(_x: f64, _y: f64) -> Option<u64> {
    None
}

#[cfg(target_os = "macos")]
pub use mac::window_number;

#[cfg(test)]
mod tests {
    use super::believable_width_mm;

    #[test]
    fn a_display_is_only_believed_when_its_size_makes_sense() {
        // 24 inches, 1920 across: 92 pixels an inch.
        assert_eq!(believable_width_mm(1920.0, 531.0), Some(531.0));
        // A laptop at 220 pixels an inch.
        assert!(believable_width_mm(2880.0, 331.0).is_some());
        // Nothing stated, and a television saying it is 16 mm wide.
        assert_eq!(believable_width_mm(1920.0, 0.0), None);
        assert_eq!(believable_width_mm(1920.0, 16.0), None);
        // A projector claiming a wall.
        assert_eq!(believable_width_mm(1920.0, 3000.0), None);
    }
}
