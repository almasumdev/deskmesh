//! Screen and window pictures on Windows, from Windows Graphics Capture
//! (Windows 10 1903 and newer). No permission is needed.

use std::time::Duration;

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, HMONITOR, MONITORINFO};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetWindowRect, IsIconic, IsWindow, IsWindowVisible,
};
use windows_capture::capture::{CaptureControl, Context, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::monitor::Monitor;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    GraphicsCaptureItemType, MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};
use windows_capture::window::Window;

use super::{Candidate, CaptureOptions, CaptureTarget, OnFrame, ShareableWindow, fit_within};
use crate::{Picture, Result, WatchError};

struct Handler {
    on_frame: OnFrame,
    max_size: (usize, usize),
    /// Reused for each picture's bytes without row padding.
    bytes: Vec<u8>,
}

impl GraphicsCaptureApiHandler for Handler {
    type Flags = (OnFrame, (usize, usize));
    type Error = String;

    fn new(ctx: Context<Self::Flags>) -> std::result::Result<Self, Self::Error> {
        let (on_frame, max_size) = ctx.flags;
        Ok(Self {
            on_frame,
            max_size,
            bytes: Vec::new(),
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        _control: InternalCaptureControl,
    ) -> std::result::Result<(), Self::Error> {
        let buffer = frame.buffer().map_err(|e| e.to_string())?;
        let (width, height) = (buffer.width() as usize, buffer.height() as usize);
        let bgra = buffer.as_nopadding_buffer(&mut self.bytes);
        let (fit_w, _) = fit_within(width, height, self.max_size);
        let picture = if fit_w < width * 3 / 4 {
            let (half, w, h) = halve(bgra, width, height);
            Picture::from_bgra(&half, w, h, w * 4)
        } else {
            Picture::from_bgra(bgra, width, height, width * 4)
        };
        if let Ok(picture) = picture {
            (self.on_frame)(picture);
        }
        Ok(())
    }
}

/// Half the size each way, each pixel the average of four.
fn halve(bgra: &[u8], width: usize, height: usize) -> (Vec<u8>, usize, usize) {
    let (w, h) = (width / 2, height / 2);
    let mut out = vec![0u8; w * h * 4];
    for row in 0..h {
        for col in 0..w {
            let at = |dy: usize, dx: usize| ((row * 2 + dy) * width + col * 2 + dx) * 4;
            for c in 0..4 {
                let sum: u32 = [at(0, 0), at(0, 1), at(1, 0), at(1, 1)]
                    .iter()
                    .map(|&i| u32::from(bgra[i + c]))
                    .sum();
                out[(row * w + col) * 4 + c] = (sum / 4) as u8;
            }
        }
    }
    (out, w, h)
}

fn origin_of(monitor: &Monitor) -> Option<(f64, f64)> {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: a monitor handle Windows listed, and a correctly sized struct.
    let ok = unsafe { GetMonitorInfoW(HMONITOR(monitor.as_raw_hmonitor()), &mut info) };
    ok.as_bool().then(|| {
        (
            f64::from(info.rcMonitor.left),
            f64::from(info.rcMonitor.top),
        )
    })
}

pub struct Capture {
    control: Option<CaptureControl<Handler, String>>,
}

impl Capture {
    pub fn start(options: &CaptureOptions, on_frame: OnFrame) -> Result<Self> {
        let control = match options.target {
            CaptureTarget::Screen { origin: (x, y) } => {
                let monitor = Monitor::enumerate()
                    .map_err(|e| WatchError(format!("couldn't list the screens: {e}")))?
                    .into_iter()
                    .find(|m| {
                        origin_of(m).is_some_and(|(left, top)| {
                            (left - x).abs() < 1.0 && (top - y).abs() < 1.0
                        })
                    })
                    .ok_or_else(|| WatchError("that screen isn't connected any more".into()))?;
                start_on(monitor, options, on_frame, SecondaryWindowSettings::Default)
            }
            CaptureTarget::Window(id) => {
                let window = Window::enumerate()
                    .map_err(|e| WatchError(format!("couldn't list the windows: {e}")))?
                    .into_iter()
                    .find(|w| w.as_raw_hwnd() as usize as u64 == id)
                    .ok_or_else(|| WatchError("that window was closed".into()))?;
                // Its menus and dialogs belong in the picture too.
                start_on(window, options, on_frame, SecondaryWindowSettings::Include)
            }
        }?;
        Ok(Self {
            control: Some(control),
        })
    }
}

fn start_on<T>(
    item: T,
    options: &CaptureOptions,
    on_frame: OnFrame,
    secondary: SecondaryWindowSettings,
) -> Result<CaptureControl<Handler, String>>
where
    T: TryInto<GraphicsCaptureItemType> + Send + 'static,
{
    let settings = Settings::new(
        item,
        if options.show_pointer {
            CursorCaptureSettings::WithCursor
        } else {
            CursorCaptureSettings::WithoutCursor
        },
        // Windows 11 draws a yellow frame round whatever is captured, which
        // the person at that computer doesn't need while being watched.
        DrawBorderSettings::WithoutBorder,
        secondary,
        MinimumUpdateIntervalSettings::Custom(Duration::from_secs_f64(
            1.0 / f64::from(options.fps.max(1)),
        )),
        DirtyRegionSettings::Default,
        ColorFormat::Bgra8,
        (on_frame, options.max_size),
    );
    Handler::start_free_threaded(settings)
        .map_err(|e| WatchError(format!("couldn't start watching: {e}")))
}

/// Every top-level window Windows would let us capture, for
/// [`super::offered_windows`] to choose from.
pub fn candidates() -> Result<Vec<Candidate>> {
    let windows =
        Window::enumerate().map_err(|e| WatchError(format!("couldn't list the windows: {e}")))?;
    Ok(windows
        .into_iter()
        .map(|w| {
            let hwnd = HWND(w.as_raw_hwnd());
            let (width, height) = (w.width().unwrap_or(0), w.height().unwrap_or(0));
            // SAFETY: a window handle Windows just listed; at worst it has
            // closed since, and the call says no.
            let minimized = unsafe { IsIconic(hwnd) }.as_bool();
            Candidate {
                window: ShareableWindow {
                    id: hwnd.0 as usize as u64,
                    app: w
                        .process_name()
                        .map(|name| app_name(&name))
                        .unwrap_or_default(),
                    title: w.title().unwrap_or_default(),
                    width: u32::try_from(width).unwrap_or(0),
                    height: u32::try_from(height).unwrap_or(0),
                },
                process: w.process_id().unwrap_or(0),
                layer: if is_desktop(hwnd) { 1 } else { 0 },
                visible: !minimized && !is_cloaked(hwnd),
            }
        })
        .collect())
}

/// "Code.exe" becomes "Code".
fn app_name(program: &str) -> String {
    let cut = program.len().saturating_sub(4);
    match program.get(cut..) {
        Some(ext) if ext.eq_ignore_ascii_case(".exe") => program[..cut].to_string(),
        _ => program.to_string(),
    }
}

/// Windows hides some windows without making them invisible: those of apps
/// waiting in the background and those on another virtual desktop.
fn is_cloaked(hwnd: HWND) -> bool {
    let mut cloaked = 0u32;
    // SAFETY: a correctly sized value for this attribute.
    let asked = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast(),
            size_of::<u32>() as u32,
        )
    };
    asked.is_ok() && cloaked != 0
}

/// The desktop itself, which is a window too.
fn is_desktop(hwnd: HWND) -> bool {
    let mut class = [0u16; 32];
    // SAFETY: writes at most the buffer's length.
    let len = unsafe { GetClassNameW(hwnd, &mut class) };
    let class = String::from_utf16_lossy(&class[..usize::try_from(len).unwrap_or(0)]);
    class == "Progman" || class == "WorkerW"
}

impl Drop for Capture {
    fn drop(&mut self) {
        if let Some(control) = self.control.take() {
            let _ = control.stop();
        }
    }
}

fn hwnd_of(id: u64) -> Option<HWND> {
    let raw = usize::try_from(id).ok().filter(|&raw| raw != 0)?;
    Some(HWND(raw as *mut std::ffi::c_void))
}

/// Where a window is now, in physical pixels of the whole desktop, as the
/// pointer's own place is given: what can be seen of it, without the invisible
/// borders Windows puts round it for resizing. `None` once it is closed,
/// minimized, hidden or on another virtual desktop.
pub fn window_frame(id: u64) -> Option<(f64, f64, f64, f64)> {
    let hwnd = hwnd_of(id)?;
    // SAFETY: plain questions about a window; a handle that has closed since
    // just gets "no".
    let shown = unsafe {
        IsWindow(Some(hwnd)).as_bool()
            && IsWindowVisible(hwnd).as_bool()
            && !IsIconic(hwnd).as_bool()
    };
    if !shown || is_cloaked(hwnd) {
        return None;
    }
    let mut rect = RECT::default();
    // SAFETY: a correctly sized value for this attribute. It is always in
    // physical pixels, whatever this program's own scaling.
    let framed = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut rect).cast(),
            size_of::<RECT>() as u32,
        )
    };
    if framed.is_err() {
        // Without the desktop's compositor, the window's own rectangle, asked
        // in physical pixels for this thread whatever the program's scaling.
        // SAFETY: the thread's scaling is put back straight after.
        unsafe {
            let before = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let asked = GetWindowRect(hwnd, &mut rect);
            if !before.is_invalid() {
                SetThreadDpiAwarenessContext(before);
            }
            asked.ok()?;
        }
    }
    let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
    (width > 0 && height > 0).then(|| {
        (
            f64::from(rect.left),
            f64::from(rect.top),
            f64::from(width),
            f64::from(height),
        )
    })
}

/// Whether a window is gone for good.
pub fn window_closed(id: u64) -> bool {
    // SAFETY: a plain question about a window handle.
    hwnd_of(id).is_none_or(|hwnd| !unsafe { IsWindow(Some(hwnd)) }.as_bool())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn programs_are_named_without_exe() {
        assert_eq!(app_name("Code.exe"), "Code");
        assert_eq!(app_name("EXCEL.EXE"), "EXCEL");
        assert_eq!(app_name("explorer"), "explorer");
    }
}
