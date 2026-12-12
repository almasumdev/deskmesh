//! Pictures of one screen as it changes, from the system's own capture.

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

use crate::Picture;
#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
use crate::WatchError;

/// Called with each new picture, on a thread of the system's choosing.
pub type OnFrame = Box<dyn FnMut(Picture) + Send>;

#[derive(Debug, Clone, PartialEq)]
pub struct CaptureOptions {
    /// Top left of the screen to capture, in this system's desktop
    /// coordinates, as [`deskmesh_proto::Screen`] gives them.
    pub screen_origin: (f64, f64),
    /// The screen's pixels to a desktop unit (2 on a Retina Mac).
    pub scale: f64,
    /// Largest picture to send; a bigger screen is made smaller to fit.
    pub max_size: (usize, usize),
    /// Pictures a second, at most.
    pub fps: u32,
    /// Draw the pointer into the pictures.
    pub show_pointer: bool,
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
}
