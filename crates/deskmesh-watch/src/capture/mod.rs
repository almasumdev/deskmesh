//! Pictures of one screen or window as it changes, from the system's own
//! capture.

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
#[cfg(target_os = "linux")]
pub use linux::PICK_WINDOW;

use crate::Picture;
#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
use crate::WatchError;

/// Called with each new picture, on a thread of the system's choosing.
pub type OnFrame = Box<dyn FnMut(Picture) + Send>;

/// What to take pictures of.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CaptureTarget {
    /// A whole screen, by its top left in this system's desktop coordinates,
    /// as [`deskmesh_proto::Screen`] gives them.
    Screen { origin: (f64, f64) },
    /// One window, by the system's number for it, as [`list_windows`] gives it.
    Window(u64),
}

#[derive(Debug, Clone, PartialEq)]
pub struct CaptureOptions {
    pub target: CaptureTarget,
    /// The screen's pixels to a desktop unit (2 on a Retina Mac). For a
    /// window, the scale of the screens it may be on.
    pub scale: f64,
    /// Largest picture to send; a bigger screen is made smaller to fit.
    pub max_size: (usize, usize),
    /// Pictures a second, at most.
    pub fps: u32,
    /// Draw the pointer into the pictures.
    pub show_pointer: bool,
}

/// A window someone could watch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareableWindow {
    /// The system's number for it, for [`CaptureTarget::Window`].
    pub id: u64,
    /// The app it belongs to, like "Mail".
    pub app: String,
    pub title: String,
    /// Its size in pixels.
    pub width: u32,
    pub height: u32,
}

/// Captures until dropped.
pub struct Capture {
    #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
    _inner: imp::Capture,
}

impl Capture {
    pub fn start(options: &CaptureOptions, on_frame: OnFrame) -> crate::Result<Self> {
        #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
        {
            Ok(Self {
                _inner: imp::Capture::start(options, on_frame)?,
            })
        }
        #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
        {
            let _ = (options, on_frame);
            Err(WatchError(
                "Watching this computer isn't possible yet".into(),
            ))
        }
    }

    /// Why the pictures stopped by themselves, as when the window closed;
    /// `None` while they may still come. Where the system doesn't say, the
    /// pictures only stop.
    pub fn ended(&self) -> Option<String> {
        #[cfg(target_os = "linux")]
        {
            self._inner.ended()
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }
}

// Nothing to stop where capturing isn't possible yet; this keeps dropping a
// capture meaning the same everywhere.
#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
impl Drop for Capture {
    fn drop(&mut self) {}
}

/// The windows that can be watched now: ordinary app windows that can be
/// seen, sorted by app so the list doesn't jump about as windows are clicked.
/// Never asks for permission; without it the list is empty.
pub fn list_windows() -> crate::Result<Vec<ShareableWindow>> {
    #[cfg(any(target_os = "macos", windows))]
    {
        Ok(offered_windows(imp::candidates()?, std::process::id()))
    }
    #[cfg(target_os = "linux")]
    {
        linux::list_windows()
    }
    #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
    {
        Ok(Vec::new())
    }
}

/// Where a window is now, by the system's number for it as [`list_windows`]
/// gives it: x, y, width and height in this system's desktop coordinates, the
/// same as [`deskmesh_proto::Screen`]'s and the pointer's (points on macOS,
/// physical pixels on Windows). `None` when it is closed, minimized, hidden,
/// on another desktop, or where that can't be told. Cheap enough to ask a few
/// times a second.
pub fn window_frame(id: u64) -> Option<(f64, f64, f64, f64)> {
    #[cfg(any(target_os = "macos", windows, target_os = "linux"))]
    {
        imp::window_frame(id)
    }
    #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
    {
        let _ = id;
        None
    }
}

/// Whether a window is gone for good, so watching it has ended. Only `true`
/// where the system can say so: a window merely minimized or hidden is still
/// there.
pub fn window_closed(id: u64) -> bool {
    #[cfg(any(target_os = "macos", windows))]
    {
        imp::window_closed(id)
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = id;
        false
    }
}

/// Whether this computer can be watched at all, asking for permission where
/// the system wants that.
pub fn can_be_watched() -> bool {
    #[cfg(target_os = "macos")]
    {
        mac::may_record()
    }
    #[cfg(windows)]
    {
        true
    }
    #[cfg(target_os = "linux")]
    {
        linux::can_be_watched()
    }
    #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
    {
        false
    }
}

/// Whether this computer may be watched now, without asking for anything.
pub fn has_permission() -> bool {
    #[cfg(target_os = "macos")]
    {
        mac::has_permission()
    }
    #[cfg(target_os = "linux")]
    {
        linux::has_permission()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        cfg!(windows)
    }
}

/// A window as the system describes it, before deciding whether to offer it.
#[cfg_attr(
    not(any(target_os = "macos", windows, target_os = "linux")),
    allow(dead_code)
)]
#[derive(Debug, Clone)]
pub(crate) struct Candidate {
    pub window: ShareableWindow,
    /// The process it belongs to.
    pub process: u32,
    /// 0 for ordinary windows; menu bars, the Dock and pop-ups sit higher.
    pub layer: i64,
    /// Can be seen now: not minimized, hidden or on another desktop.
    pub visible: bool,
}

/// Anything smaller than this either way is a helper, not a window to watch.
const SMALLEST_WINDOW: u32 = 50;

/// The candidates worth offering: seen, ordinary, a real size, named, and not
/// DeskMesh's own (watching the window that shows the watching goes in circles).
#[cfg_attr(
    not(any(target_os = "macos", windows, target_os = "linux")),
    allow(dead_code)
)]
pub(crate) fn offered_windows(
    candidates: Vec<Candidate>,
    own_process: u32,
) -> Vec<ShareableWindow> {
    let mut offered: Vec<ShareableWindow> = candidates
        .into_iter()
        .filter(|c| {
            c.visible
                && c.layer == 0
                && c.process != own_process
                && c.window.width >= SMALLEST_WINDOW
                && c.window.height >= SMALLEST_WINDOW
                && !(c.window.title.trim().is_empty() && c.window.app.trim().is_empty())
        })
        .map(|c| c.window)
        .collect();
    offered.sort_by(|a, b| {
        (a.app.to_lowercase(), a.title.to_lowercase(), a.id).cmp(&(
            b.app.to_lowercase(),
            b.title.to_lowercase(),
            b.id,
        ))
    });
    offered
}

/// The biggest even size no larger than `limit` with the same shape.
#[cfg_attr(
    not(any(target_os = "macos", windows, target_os = "linux")),
    allow(dead_code)
)]
pub(crate) fn fit_within(width: usize, height: usize, limit: (usize, usize)) -> (usize, usize) {
    let (width, height) = (width.max(2), height.max(2));
    let shrink = (limit.0 as f64 / width as f64)
        .min(limit.1 as f64 / height as f64)
        .min(1.0);
    let even = |n: f64| ((n.round() as usize) & !1).max(2);
    (even(width as f64 * shrink), even(height as f64 * shrink))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_big_screen_shrinks_to_fit_keeping_its_shape() {
        assert_eq!(fit_within(5120, 2880, (1920, 1080)), (1920, 1080));
        assert_eq!(fit_within(3024, 1964, (1920, 1920)), (1920, 1246));
        assert_eq!(fit_within(1280, 721, (1920, 1080)), (1280, 720));
    }

    fn candidate(id: u64, app: &str, title: &str) -> Candidate {
        Candidate {
            window: ShareableWindow {
                id,
                app: app.into(),
                title: title.into(),
                width: 800,
                height: 600,
            },
            process: 100 + id as u32,
            layer: 0,
            visible: true,
        }
    }

    #[test]
    fn only_ordinary_windows_that_can_be_seen_are_offered() {
        let own = 999;
        let mut deskmesh = candidate(1, "DeskMesh", "Office PC");
        deskmesh.process = own;
        let mut menu_bar = candidate(2, "Window Server", "Menubar");
        menu_bar.layer = 25;
        let mut minimized = candidate(3, "Notes", "Shopping");
        minimized.visible = false;
        let mut tiny = candidate(4, "Finder", "");
        tiny.window.height = 20;
        let nameless = candidate(5, "", " ");
        let kept = offered_windows(
            vec![
                candidate(6, "Safari", "News"),
                deskmesh,
                menu_bar,
                minimized,
                tiny,
                nameless,
                candidate(7, "mail", "Inbox"),
                candidate(8, "Code", ""),
            ],
            own,
        );
        let names: Vec<(&str, &str)> = kept
            .iter()
            .map(|w| (w.app.as_str(), w.title.as_str()))
            .collect();
        assert_eq!(names, [("Code", ""), ("mail", "Inbox"), ("Safari", "News")]);
    }
}
