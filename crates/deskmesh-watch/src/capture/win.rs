//! Screen pictures on Windows, from Windows Graphics Capture (Windows 10 1903
//! and newer). No permission is needed.

use std::time::Duration;

use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, HMONITOR, MONITORINFO};
use windows_capture::capture::{CaptureControl, Context, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::monitor::Monitor;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};

use super::{CaptureOptions, OnFrame, fit_within};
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
        let (x, y) = options.screen_origin;
        let monitor = Monitor::enumerate()
            .map_err(|e| WatchError(format!("couldn't list the screens: {e}")))?
            .into_iter()
            .find(|m| {
                origin_of(m)
                    .is_some_and(|(left, top)| (left - x).abs() < 1.0 && (top - y).abs() < 1.0)
            })
            .ok_or_else(|| WatchError("that screen isn't connected any more".into()))?;
        let settings = Settings::new(
            monitor,
            if options.show_pointer {
                CursorCaptureSettings::WithCursor
            } else {
                CursorCaptureSettings::WithoutCursor
            },
            DrawBorderSettings::WithoutBorder,
            SecondaryWindowSettings::Default,
            MinimumUpdateIntervalSettings::Custom(Duration::from_secs_f64(
                1.0 / f64::from(options.fps.max(1)),
            )),
            DirtyRegionSettings::Default,
            ColorFormat::Bgra8,
            (on_frame, options.max_size),
        );
        let control = Handler::start_free_threaded(settings)
            .map_err(|e| WatchError(format!("couldn't start watching: {e}")))?;
        Ok(Self {
            control: Some(control),
        })
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        if let Some(control) = self.control.take() {
            let _ = control.stop();
        }
    }
}
