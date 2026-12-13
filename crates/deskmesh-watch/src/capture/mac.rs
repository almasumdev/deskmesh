//! Screen and window pictures on macOS, from ScreenCaptureKit. It needs the
//! Screen Recording permission, which macOS asks the user for once.

use std::ptr::NonNull;
use std::sync::Mutex;
use std::sync::mpsc;
use std::time::Duration;

use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AllocAnyThread, DefinedClass, define_class, msg_send, sel};
use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFString, CGRect};
use objc2_core_graphics::{
    CGPreflightScreenCaptureAccess, CGRectMakeWithDictionaryRepresentation,
    CGRequestScreenCaptureAccess, CGWindowID, CGWindowListCopyWindowInfo, CGWindowListOption,
    kCGWindowBounds, kCGWindowIsOnscreen, kCGWindowNumber,
};
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::{
    kCVImageBufferYCbCrMatrix_ITU_R_601_4, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};
use objc2_foundation::{NSArray, NSError};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCShareableContent, SCStream, SCStreamConfiguration,
    SCStreamOutput, SCStreamOutputType, SCWindow,
};

use super::{Candidate, CaptureOptions, CaptureTarget, OnFrame, ShareableWindow, fit_within};
use crate::{Picture, Result, WatchError};

/// How long macOS gets to list the screens or start capturing.
const ANSWER_WITHIN: Duration = Duration::from_secs(5);

const NEEDS_PERMISSION: &str = "DeskMesh needs the Screen Recording permission to be watched. \
    Turn it on in System Settings, Privacy & Security, Screen Recording, then try again.";

struct Ivars {
    on_frame: Mutex<OnFrame>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "DeskMeshWatchOutput"]
    #[ivars = Ivars]
    struct Output;

    unsafe impl NSObjectProtocol for Output {}

    unsafe impl SCStreamOutput for Output {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn stream_did_output(
            &self,
            _stream: &SCStream,
            sample: &CMSampleBuffer,
            kind: SCStreamOutputType,
        ) {
            if kind != SCStreamOutputType::Screen {
                return;
            }
            // Frames where nothing changed come without a picture.
            let Some(picture) = picture_of(sample) else {
                return;
            };
            if let Ok(mut on_frame) = self.ivars().on_frame.lock() {
                on_frame(picture);
            }
        }
    }
);

impl Output {
    fn new(on_frame: OnFrame) -> Retained<Self> {
        let this = Self::alloc().set_ivars(Ivars {
            on_frame: Mutex::new(on_frame),
        });
        // SAFETY: NSObject's init on a freshly allocated object.
        unsafe { msg_send![super(this), init] }
    }
}

fn picture_of(sample: &CMSampleBuffer) -> Option<Picture> {
    // SAFETY: a sample buffer ScreenCaptureKit handed over, still alive here.
    let buffer = unsafe { sample.image_buffer() }?;
    // Handed on as it is: the video hardware reads it without a copy.
    Picture::from_pixel_buffer(buffer).ok()
}

/// Only crosses threads inside a channel, once.
struct Handed<T>(T);
// SAFETY: ScreenCaptureKit's objects may be used from any thread.
unsafe impl<T> Send for Handed<T> {}

/// The screens and windows macOS lets this app capture. With `windows_only`,
/// just the windows on screen, leaving out the desktop's own.
fn shareable_content(windows_only: bool) -> Result<Retained<SCShareableContent>> {
    let (tx, rx) = mpsc::channel();
    let done = RcBlock::new(
        move |content: *mut SCShareableContent, _error: *mut NSError| {
            // SAFETY: a non-null object macOS hands over, retained to keep it.
            let content = unsafe { Retained::retain(content) };
            let _ = tx.send(Handed(content));
        },
    );
    // SAFETY: the block lives as long as macOS needs it, being reference counted.
    unsafe {
        if windows_only {
            SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
                true, true, &done,
            );
        } else {
            SCShareableContent::getShareableContentWithCompletionHandler(&done);
        }
    }
    match rx.recv_timeout(ANSWER_WITHIN) {
        Ok(Handed(Some(content))) => Ok(content),
        Ok(Handed(None)) => Err(WatchError(NEEDS_PERMISSION.into())),
        Err(_) => Err(WatchError("macOS didn't list the screens in time".into())),
    }
}

/// Every window on screen, for [`super::offered_windows`] to choose from.
/// Without the permission there's nothing, rather than a prompt: listing
/// happens every few seconds, and only watching should ask.
pub fn candidates() -> Result<Vec<Candidate>> {
    if !has_permission() {
        return Ok(Vec::new());
    }
    let content = shareable_content(true)?;
    // SAFETY: plain property reads on objects macOS made.
    unsafe {
        Ok(content
            .windows()
            .iter()
            .map(|w| {
                let frame = w.frame();
                let app = w.owningApplication();
                Candidate {
                    window: ShareableWindow {
                        id: u64::from(w.windowID()),
                        app: app
                            .as_ref()
                            .map(|a| a.applicationName().to_string())
                            .unwrap_or_default(),
                        title: w.title().map(|t| t.to_string()).unwrap_or_default(),
                        width: frame.size.width.max(0.0) as u32,
                        height: frame.size.height.max(0.0) as u32,
                    },
                    process: app
                        .as_ref()
                        .map_or(0, |a| u32::try_from(a.processID()).unwrap_or(0)),
                    layer: w.windowLayer() as i64,
                    visible: w.isOnScreen(),
                }
            })
            .collect())
    }
}

/// What a stream captures, and the picture size it makes.
fn filter_for(
    content: &SCShareableContent,
    options: &CaptureOptions,
) -> Result<(Retained<SCContentFilter>, (usize, usize))> {
    let scale = options.scale.max(1.0);
    let pixels = |width: f64, height: f64| {
        fit_within(
            (width * scale).round() as usize,
            (height * scale).round() as usize,
            options.max_size,
        )
    };
    // SAFETY: plain property reads on objects macOS made, and filters made
    // from them.
    unsafe {
        match options.target {
            CaptureTarget::Screen { origin: (x, y) } => {
                let display: Retained<SCDisplay> = content
                    .displays()
                    .iter()
                    .find(|d| {
                        let frame = d.frame();
                        (frame.origin.x - x).abs() < 1.0 && (frame.origin.y - y).abs() < 1.0
                    })
                    .ok_or_else(|| WatchError("that screen isn't connected any more".into()))?;
                let size = pixels(display.width() as f64, display.height() as f64);
                let filter = SCContentFilter::initWithDisplay_excludingWindows(
                    SCContentFilter::alloc(),
                    &display,
                    &NSArray::new(),
                );
                Ok((filter, size))
            }
            CaptureTarget::Window(id) => {
                let window: Retained<SCWindow> = content
                    .windows()
                    .iter()
                    .find(|w| u64::from(w.windowID()) == id)
                    .ok_or_else(|| WatchError("that window was closed".into()))?;
                let frame = window.frame();
                let size = pixels(frame.size.width, frame.size.height);
                let filter = SCContentFilter::initWithDesktopIndependentWindow(
                    SCContentFilter::alloc(),
                    &window,
                );
                Ok((filter, size))
            }
        }
    }
}

/// Whether this app may record the screen, without asking.
pub fn has_permission() -> bool {
    CGPreflightScreenCaptureAccess()
}

/// Whether this app may record the screen. Asks macOS to prompt the user
/// when not.
pub fn may_record() -> bool {
    CGPreflightScreenCaptureAccess() || CGRequestScreenCaptureAccess()
}

pub struct Capture {
    stream: Retained<SCStream>,
    _output: Retained<Output>,
    _queue: DispatchRetained<DispatchQueue>,
}

// SAFETY: ScreenCaptureKit's stream may be stopped from any thread.
unsafe impl Send for Capture {}

impl Capture {
    pub fn start(options: &CaptureOptions, on_frame: OnFrame) -> Result<Self> {
        if !may_record() {
            return Err(WatchError(NEEDS_PERMISSION.into()));
        }
        let window = matches!(options.target, CaptureTarget::Window(_));
        let content = shareable_content(window)?;
        let (filter, (width, height)) = filter_for(&content, options)?;

        // SAFETY: plain property reads and writes on objects made here.
        unsafe {
            let config = SCStreamConfiguration::new();
            config.setWidth(width);
            config.setHeight(height);
            config.setMinimumFrameInterval(CMTime::new(1, options.fps.max(1) as i32));
            config.setPixelFormat(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);
            config.setColorMatrix(kCVImageBufferYCbCrMatrix_ITU_R_601_4);
            config.setShowsCursor(options.show_pointer);
            config.setQueueDepth(4);
            // A window's shadow is only empty space to send, and a window made
            // smaller afterwards should still fill the picture. Both came in
            // macOS 14; older versions keep the shadow and the size.
            if window {
                if config.respondsToSelector(sel!(setIgnoreShadowsSingleWindow:)) {
                    config.setIgnoreShadowsSingleWindow(true);
                }
                if config.respondsToSelector(sel!(setScalesToFit:)) {
                    config.setScalesToFit(true);
                }
            }

            let stream = SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                &filter,
                &config,
                None,
            );
            let queue = DispatchQueue::new("tech.deskmesh.watch", None);
            let output = Output::new(on_frame);
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(
                    ProtocolObject::from_ref(&*output),
                    SCStreamOutputType::Screen,
                    Some(&queue),
                )
                .map_err(|e| {
                    WatchError(format!(
                        "couldn't start watching: {}",
                        e.localizedDescription()
                    ))
                })?;

            let (tx, rx) = mpsc::channel();
            let started = RcBlock::new(move |error: *mut NSError| {
                let message =
                    NonNull::new(error).map(|e| e.as_ref().localizedDescription().to_string());
                let _ = tx.send(message);
            });
            stream.startCaptureWithCompletionHandler(Some(&started));
            match rx.recv_timeout(ANSWER_WITHIN) {
                Ok(None) => {}
                Ok(Some(message)) => {
                    return Err(WatchError(format!("couldn't start watching: {message}")));
                }
                Err(_) => return Err(WatchError("macOS didn't start watching in time".into())),
            }
            Ok(Self {
                stream,
                _output: output,
                _queue: queue,
            })
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        // SAFETY: stopping a stream this owns; no answer is needed.
        unsafe { self.stream.stopCaptureWithCompletionHandler(None) };
    }
}

/// What macOS says about one window now: its bounds, and whether it is on
/// screen. `None` once it is closed.
fn window_bounds(id: u64) -> Option<(CGRect, bool)> {
    let number = CGWindowID::try_from(id).ok()?;
    let list = CGWindowListCopyWindowInfo(CGWindowListOption::OptionIncludingWindow, number)?;
    if list.count() < 1 {
        return None;
    }
    // SAFETY: the list holds dictionaries describing windows, alive as long as
    // the list; the keys are the system's own constants, with the kinds of
    // values macOS documents for them.
    unsafe {
        let about = list.value_at_index(0).cast::<CFDictionary>().as_ref()?;
        let value = |key: &CFString| about.value((key as *const CFString).cast());
        let listed = value(kCGWindowNumber).cast::<CFNumber>().as_ref()?;
        if listed.as_i64() != Some(i64::from(number)) {
            return None;
        }
        let bounds = value(kCGWindowBounds).cast::<CFDictionary>().as_ref()?;
        let mut rect = CGRect::ZERO;
        if !CGRectMakeWithDictionaryRepresentation(Some(bounds), &mut rect) {
            return None;
        }
        let on_screen = value(kCGWindowIsOnscreen)
            .cast::<CFBoolean>()
            .as_ref()
            .is_some_and(CFBoolean::as_bool);
        Some((rect, on_screen))
    }
}

/// Where a window is now, in the desktop's points with the top left of the
/// main screen at 0,0, as the pointer's own place is given. `None` once it is
/// closed, minimized, hidden or on another desktop.
pub fn window_frame(id: u64) -> Option<(f64, f64, f64, f64)> {
    let (rect, on_screen) = window_bounds(id)?;
    on_screen.then_some((
        rect.origin.x,
        rect.origin.y,
        rect.size.width,
        rect.size.height,
    ))
}

/// Whether a window is gone for good.
pub fn window_closed(id: u64) -> bool {
    window_bounds(id).is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_that_isn_t_there_has_no_frame() {
        for id in [0, u64::from(u32::MAX) - 1, u64::MAX] {
            assert_eq!(window_frame(id), None, "{id}");
            assert!(window_closed(id), "{id}");
        }
    }

    /// Only reads what macOS already knows; opens nothing. A machine with no
    /// windows on screen has nothing to check.
    #[test]
    fn a_window_on_screen_is_where_macos_lists_it() {
        let Some(list) = CGWindowListCopyWindowInfo(
            CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements,
            0,
        ) else {
            return;
        };
        for i in 0..list.count() {
            // SAFETY: as in `window_bounds`.
            let id = unsafe {
                let Some(about) = list.value_at_index(i).cast::<CFDictionary>().as_ref() else {
                    continue;
                };
                let key: *const CFString = kCGWindowNumber;
                let Some(number) = about.value(key.cast()).cast::<CFNumber>().as_ref() else {
                    continue;
                };
                number.as_i64().and_then(|n| u64::try_from(n).ok())
            };
            let Some(id) = id else { continue };
            let Some((_, _, width, height)) = window_frame(id) else {
                // It may have closed or moved off screen since.
                continue;
            };
            assert!(width >= 0.0 && height >= 0.0);
            assert!(!window_closed(id));
            return;
        }
    }
}
