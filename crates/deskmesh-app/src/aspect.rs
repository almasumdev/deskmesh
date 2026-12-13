//! Keeps a window's picture area in the watched picture's shape.
//!
//! The Watch window draws the picture under a toolbar of fixed height, so the
//! part that has to keep the picture's width:height is the content area less
//! the bar. Because the bar doesn't grow with the window, the width:height of
//! the whole content area changes with its size, and no desktop has a setting
//! for exactly that. Each one gets the closest it allows:
//!
//! - Windows: the window is subclassed, and WM_SIZING corrects the rectangle
//!   while it's being dragged, from whichever edge or corner is pulled. Exact
//!   and live, so nothing else is needed there.
//! - macOS: NSWindow can only keep the whole content area at a fixed ratio. It
//!   is set to the right one for the current width: exact there, a few points
//!   off the further the drag goes. When the resize ends the window is snapped
//!   to the exact size and the ratio set again for the new width.
//! - X11: WM_NORMAL_HINTS gets the aspect and a base size of the bar's height,
//!   which ICCCM says comes off the size before the aspect is checked. A window
//!   manager that ignores the base is corrected by the snap.
//! - Wayland, which has no way to ask, and wherever the native way fails: only
//!   the snap. Once the size has stayed still for a moment, the height is set
//!   to match the width.
//!
//! The snap leaves maximized and full-screen windows alone.

use std::cell::RefCell;
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Weak};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use slint::winit_030::WinitWindowAccessor;
use slint::winit_030::winit;
use winit::dpi::PhysicalSize;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::WindowId;

/// How often the snap looks at the size.
const LOOK_EVERY: Duration = Duration::from_millis(50);
/// How long the size has to stay the same before resizing counts as stopped.
const SETTLED: Duration = Duration::from_millis(150);
/// Physical pixels a size may be off before the snap corrects it.
const SLACK: f64 = 2.0;

/// The shape to keep: the picture's width and height, and the bar's height in
/// logical pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Shape {
    picture: (u32, u32),
    bar: f32,
}

thread_local! {
    /// The snap timer of each window that has one.
    static SNAPS: RefCell<HashMap<WindowId, slint::Timer>> = RefCell::new(HashMap::new());
}

/// Keeps `window`'s content area, less `bar` logical pixels at the top, at
/// `width`:`height` while the user resizes it. Calling it again replaces the
/// shape; a `width` or `height` of 0 lets the window take any shape again.
///
/// The window has to be shown already: before that there's nothing to set.
pub fn lock_aspect(window: &slint::Window, width: u32, height: u32, bar: f32) {
    let Some(native) = winit_window(window) else {
        return;
    };
    let id = native.id();
    SNAPS.with(|snaps| snaps.borrow_mut().remove(&id));
    let shape = (width > 0 && height > 0).then_some(Shape {
        picture: (width, height),
        bar: if bar.is_finite() { bar.max(0.0) } else { 0.0 },
    });
    let exact = set_native(&native, shape);
    if let Some(shape) = shape
        && !exact
    {
        start_snap(&native, shape);
    }
}

/// The window's size in logical pixels for showing a `picture` under a `bar`,
/// `width` wide if that fits in `max` and smaller if it doesn't. A picture of
/// unknown size is taken to be 16:9.
// viewers.rs sizes the window with its own shaped_size; kept for the tests
// of the shape math until the two are folded together.
#[allow(dead_code)]
pub fn fit_size(picture: (u32, u32), bar: f32, max: (f32, f32), width: f32) -> (f32, f32) {
    let (pw, ph) = if picture.0 == 0 || picture.1 == 0 {
        (16.0, 9.0)
    } else {
        (picture.0 as f32, picture.1 as f32)
    };
    let room = (max.1 - bar).max(1.0);
    let w = width.min(max.0).min(room * pw / ph).max(1.0).round();
    (w, (bar + w * ph / pw).round())
}

/// The winit window behind a Slint window, as a handle that can be kept.
fn winit_window(window: &slint::Window) -> Option<Arc<winit::window::Window>> {
    // The future is ready at once when the window exists, which it does once
    // it's shown; one look with a waker that does nothing is enough.
    let future = std::pin::pin!(window.winit_window());
    match future.poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(Ok(native)) => Some(native),
        _ => None,
    }
}

/// Sets or clears the desktop's own size rule. True when it keeps the shape
/// exactly, so the snap isn't needed.
fn set_native(native: &winit::window::Window, shape: Option<Shape>) -> bool {
    let Ok(handle) = native.window_handle() else {
        return false;
    };
    match handle.as_raw() {
        #[cfg(windows)]
        RawWindowHandle::Win32(handle) => win32::set(handle.hwnd.get(), shape),
        #[cfg(target_os = "macos")]
        RawWindowHandle::AppKit(handle) => {
            // Never exact: the snap fixes what the ratio gets wrong.
            mac::set(handle.ns_view, native, shape);
            false
        }
        #[cfg(target_os = "linux")]
        RawWindowHandle::Xlib(handle) => {
            x11::set(handle.window as u32, native, shape);
            false
        }
        #[cfg(target_os = "linux")]
        RawWindowHandle::Xcb(handle) => {
            x11::set(handle.window.get(), native, shape);
            false
        }
        _ => false,
    }
}

/// Starts looking at the window's size, and snaps it to the shape whenever a
/// resize has ended off it.
fn start_snap(native: &Arc<winit::window::Window>, shape: Shape) {
    let id = native.id();
    let weak: Weak<winit::window::Window> = Arc::downgrade(native);
    let mut seen = native.inner_size();
    let mut since = Instant::now();
    let mut looked = false;
    let mut just_snapped = false;
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::Repeated, LOOK_EVERY, move || {
        let Some(native) = weak.upgrade() else {
            // The window is gone. Its timer can't be dropped while it runs.
            slint::Timer::single_shot(Duration::ZERO, move || {
                SNAPS.with(|snaps| snaps.borrow_mut().remove(&id));
            });
            return;
        };
        let size = native.inner_size();
        if size != seen {
            (seen, since, looked) = (size, Instant::now(), false);
            return;
        }
        if looked || since.elapsed() < SETTLED {
            return;
        }
        looked = true;
        if native.fullscreen().is_some()
            || native.is_maximized()
            || native.is_minimized() == Some(true)
        {
            return;
        }
        let bar = f64::from(shape.bar) * native.scale_factor();
        let max_height = native.current_monitor().map(|m| m.size().height);
        match snap_size((size.width, size.height), bar, shape.picture, max_height) {
            // Once only: if the desktop answers with another size that's still
            // off, it's holding the window there, and asking again would fight.
            Some((width, height)) if !just_snapped => {
                just_snapped = true;
                let _ = native.request_inner_size(PhysicalSize::new(width, height));
            }
            _ => {
                just_snapped = false;
                // Aim the native ratio at the new width.
                let _ = set_native(&native, Some(shape));
            }
        }
    });
    SNAPS.with(|snaps| snaps.borrow_mut().insert(id, timer));
}

/// The size in physical pixels that puts a window of `size` back in shape,
/// keeping its width; or its height, when the width would make it taller than
/// `max_height`. `None` when it's already close enough.
fn snap_size(
    size: (u32, u32),
    bar: f64,
    picture: (u32, u32),
    max_height: Option<u32>,
) -> Option<(u32, u32)> {
    if picture.0 == 0 || picture.1 == 0 {
        return None;
    }
    let (pw, ph) = (f64::from(picture.0), f64::from(picture.1));
    let (w, h) = (f64::from(size.0), f64::from(size.1));
    let want_height = bar + w * ph / pw;
    if (want_height - h).abs() <= SLACK {
        return None;
    }
    if max_height.is_some_and(|max| want_height > f64::from(max)) {
        let want_width = ((h - bar).max(1.0) * pw / ph).round();
        return ((want_width - w).abs() > SLACK).then_some((want_width as u32, size.1));
    }
    Some((size.0, want_height.round() as u32))
}

/// The ratio for the whole content area that's right at `width`: wider and
/// narrower windows come out a little off, by the bar's share.
#[cfg(any(target_os = "macos", test))]
fn ratio_at(width: f64, bar: f64, picture: (u32, u32)) -> (f64, f64) {
    let width = width.max(1.0);
    (
        width,
        bar + width * f64::from(picture.1) / f64::from(picture.0),
    )
}

// Edges of the rectangle WM_SIZING hands over, as Windows numbers them.
#[cfg(any(windows, test))]
const LEFT: u32 = 1;
#[cfg(any(windows, test))]
const RIGHT: u32 = 2;
#[cfg(any(windows, test))]
const TOP: u32 = 3;
#[cfg(any(windows, test))]
const TOP_LEFT: u32 = 4;
#[cfg(any(windows, test))]
const TOP_RIGHT: u32 = 5;
#[cfg(any(windows, test))]
const BOTTOM: u32 = 6;
#[cfg(any(windows, test))]
const BOTTOM_LEFT: u32 = 7;
// The other corner falls under "anything else" in `sizing_rect`.
#[cfg(test)]
const BOTTOM_RIGHT: u32 = 8;

/// A window rectangle in physical pixels, borders included.
#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

/// Corrects the rectangle a user is dragging to so the picture keeps its
/// shape. `edge` is the edge or corner being pulled; the opposite one stays
/// put. `frame` is how much wider and taller the window is than its content,
/// `bar` the bar's height and `min` the smallest the window may be, all in
/// physical pixels. Pulling a side follows that side; pulling a corner follows
/// whichever way the pointer has gone further.
#[cfg(any(windows, test))]
fn sizing_rect(
    rect: Rect,
    edge: u32,
    frame: (i32, i32),
    bar: i32,
    min: (i32, i32),
    picture: (u32, u32),
) -> Rect {
    let (pw, ph) = (i64::from(picture.0.max(1)), i64::from(picture.1.max(1)));
    let (fw, fh, bar) = (i64::from(frame.0), i64::from(frame.1), i64::from(bar));
    let div = |a: i64, b: i64| (2 * a + b) / (2 * b);
    let width = (i64::from(rect.right) - i64::from(rect.left) - fw).max(1);
    let height = (i64::from(rect.bottom) - i64::from(rect.top) - fh - bar).max(1);
    let by_width = (width, div(width * ph, pw));
    let by_height = (div(height * pw, ph), height);
    let (mut w, mut h) = match edge {
        LEFT | RIGHT => by_width,
        TOP | BOTTOM => by_height,
        _ if by_width.0 >= by_height.0 => by_width,
        _ => by_height,
    };
    let least_height = (i64::from(min.1) - fh - bar).max(1);
    let least = (i64::from(min.0) - fw)
        .max(1)
        .max((least_height * pw + ph - 1) / ph);
    if w < least {
        (w, h) = (least, div(least * ph, pw));
    }
    let h = h.max(least_height);
    let outer_width = (w + fw) as i32;
    let outer_height = (h + bar + fh) as i32;
    let mut out = rect;
    if matches!(edge, LEFT | TOP_LEFT | BOTTOM_LEFT) {
        out.left = rect.right - outer_width;
    } else {
        out.right = rect.left + outer_width;
    }
    if matches!(edge, TOP | TOP_LEFT | TOP_RIGHT) {
        out.top = rect.bottom - outer_height;
    } else {
        out.bottom = rect.top + outer_height;
    }
    out
}

#[cfg(windows)]
mod win32 {
    use super::{Rect, Shape, sizing_rect};
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::ffi::c_void;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    use windows::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, DefWindowProcW, GWLP_WNDPROC, GetClientRect, GetSystemMetrics,
        GetWindowRect, MINMAXINFO, SM_CXMINTRACK, SM_CYMINTRACK, SendMessageW, SetWindowLongPtrW,
        WM_GETMINMAXINFO, WM_NCDESTROY, WM_SIZING, WNDPROC,
    };

    /// A window whose messages pass through `keep_shape` first: the window
    /// procedure it had before, and the shape to keep, if any now.
    ///
    /// This replaces the window procedure itself (SetWindowLongPtrW) rather
    /// than using comctl32's SetWindowSubclass: without a manifest asking for
    /// Common Controls 6, Windows loads comctl32 5.82, which only offers
    /// GetWindowSubclass by number, and 0.1.28 then failed to start at all.
    struct Kept {
        before: isize,
        shape: Option<Shape>,
    }

    thread_local! {
        // Windows calls window procedures on the thread that made the window,
        // the event loop's, which is also the one that sets the shape.
        static KEPT: RefCell<HashMap<isize, Kept>> = RefCell::new(HashMap::new());
    }

    /// Keeps `shape` on the window from now on, or stops. True when the
    /// window keeps the shape. The procedure stays in place once put there,
    /// as taking it out is only safe while nothing replaced it since; with no
    /// shape it just passes everything on.
    pub fn set(hwnd: isize, shape: Option<Shape>) -> bool {
        let known = KEPT.with(|k| {
            k.borrow_mut()
                .get_mut(&hwnd)
                .map(|kept| kept.shape = shape)
                .is_some()
        });
        if known {
            return shape.is_some();
        }
        let Some(shape) = shape else {
            return false;
        };
        let window = HWND(hwnd as *mut c_void);
        let ours = keep_shape as unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT;
        // SAFETY: the window belongs to this thread, and `keep_shape` passes
        // every message on to the procedure returned here.
        let before = unsafe { SetWindowLongPtrW(window, GWLP_WNDPROC, ours as usize as isize) };
        if before == 0 {
            return false;
        }
        KEPT.with(|k| {
            k.borrow_mut().insert(
                hwnd,
                Kept {
                    before,
                    shape: Some(shape),
                },
            )
        });
        true
    }

    unsafe extern "system" fn keep_shape(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let key = hwnd.0 as isize;
        // Copied out, so the table isn't borrowed while the window runs.
        let Some((before, shape)) =
            KEPT.with(|k| k.borrow().get(&key).map(|kept| (kept.before, kept.shape)))
        else {
            // SAFETY: these come straight from Windows for this window.
            return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
        };
        // SAFETY: `before` is the window procedure SetWindowLongPtrW gave
        // back for this window, and these come straight from Windows.
        let result = unsafe {
            let before: WNDPROC = std::mem::transmute::<isize, WNDPROC>(before);
            CallWindowProcW(before, hwnd, message, wparam, lparam)
        };
        if message == WM_NCDESTROY {
            KEPT.with(|k| k.borrow_mut().remove(&key));
            return result;
        }
        let Some(shape) = shape else {
            return result;
        };
        if message != WM_SIZING || lparam.0 == 0 {
            return result;
        }
        // SAFETY: for WM_SIZING `lparam` points to the rectangle being
        // dragged to.
        let rect = unsafe { &mut *(lparam.0 as *mut RECT) };
        let (mut outer, mut inner) = (RECT::default(), RECT::default());
        // SAFETY: plain reads of this window's own rectangles.
        let read = unsafe { GetWindowRect(hwnd, &mut outer).and(GetClientRect(hwnd, &mut inner)) };
        if read.is_err() {
            return result;
        }
        let frame = (
            (outer.right - outer.left) - (inner.right - inner.left),
            (outer.bottom - outer.top) - (inner.bottom - inner.top),
        );
        // SAFETY: a plain query of this window.
        let dpi = match unsafe { GetDpiForWindow(hwnd) } {
            0 => 96.0,
            dpi => dpi as f32,
        };
        let bar = (shape.bar * dpi / 96.0).round() as i32;
        // Windows doesn't hold the rectangle to the smallest size after this,
        // so it's asked for here, the way it asks the window itself.
        let mut limits = MINMAXINFO {
            // SAFETY: plain queries.
            ptMinTrackSize: unsafe {
                POINT {
                    x: GetSystemMetrics(SM_CXMINTRACK),
                    y: GetSystemMetrics(SM_CYMINTRACK),
                }
            },
            ..Default::default()
        };
        // SAFETY: WM_GETMINMAXINFO fills in the MINMAXINFO it points to,
        // which lives until the call returns.
        unsafe {
            SendMessageW(
                hwnd,
                WM_GETMINMAXINFO,
                None,
                Some(LPARAM(&mut limits as *mut MINMAXINFO as isize)),
            );
        }
        let min = (limits.ptMinTrackSize.x, limits.ptMinTrackSize.y);
        let fixed = sizing_rect(
            Rect {
                left: rect.left,
                top: rect.top,
                right: rect.right,
                bottom: rect.bottom,
            },
            wparam.0 as u32,
            frame,
            bar,
            min,
            shape.picture,
        );
        *rect = RECT {
            left: fixed.left,
            top: fixed.top,
            right: fixed.right,
            bottom: fixed.bottom,
        };
        LRESULT(1)
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use super::{Shape, ratio_at};
    use objc2_app_kit::NSView;
    use objc2_foundation::NSSize;
    use slint::winit_030::winit;
    use std::ffi::c_void;
    use std::ptr::NonNull;

    /// Sets the content ratio that's right at the window's current width, or
    /// clears it.
    pub fn set(view: NonNull<c_void>, native: &winit::window::Window, shape: Option<Shape>) {
        // SAFETY: winit hands out its live content view, and this runs on the
        // main thread, the event loop's.
        let view = unsafe { view.cast::<NSView>().as_ref() };
        let Some(window) = view.window() else {
            return;
        };
        match shape {
            Some(shape) => {
                let width = native
                    .inner_size()
                    .to_logical::<f64>(native.scale_factor())
                    .width;
                let (w, h) = ratio_at(width, f64::from(shape.bar), shape.picture);
                window.setContentAspectRatio(NSSize::new(w, h));
            }
            // Resize increments and a ratio cancel each other; steps of one
            // point are the same as none.
            None => window.setContentResizeIncrements(NSSize::new(1.0, 1.0)),
        }
    }
}

#[cfg(target_os = "linux")]
mod x11 {
    use super::Shape;
    use slint::winit_030::winit;
    use x11rb::connection::Connection;
    use x11rb::properties::{AspectRatio, WmSizeHints};

    /// Puts the shape in the window's WM_NORMAL_HINTS, keeping what winit put
    /// there, or takes it out.
    pub fn set(window: u32, native: &winit::window::Window, shape: Option<Shape>) {
        let _ = try_set(window, native, shape);
    }

    fn try_set(
        window: u32,
        native: &winit::window::Window,
        shape: Option<Shape>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (conn, _) = x11rb::connect(None)?;
        let mut hints = WmSizeHints::get_normal_hints(&conn, window)?
            .reply()?
            .unwrap_or_default();
        match shape {
            Some(shape) => {
                let bar = (f64::from(shape.bar) * native.scale_factor()).round();
                let (w, h) = shape.picture;
                let ratio = AspectRatio::new(clamp(w.into()), clamp(h.into()));
                hints.aspect = Some((ratio, ratio));
                hints.base_size = Some((0, bar as i32));
            }
            None => {
                hints.aspect = None;
                hints.base_size = None;
            }
        }
        hints.set_normal_hints(&conn, window)?;
        conn.flush()?;
        Ok(())
    }

    fn clamp(value: i64) -> i32 {
        value.clamp(1, i64::from(i32::MAX)) as i32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> Rect {
        Rect {
            left,
            top,
            right,
            bottom,
        }
    }

    // A 16:9 picture under a 40 px bar, in a window 16 px wider and 39 px
    // taller than its content.
    const FRAME: (i32, i32) = (16, 39);
    const BAR: i32 = 40;
    const PICTURE: (u32, u32) = (1920, 1080);
    const NO_MIN: (i32, i32) = (0, 0);

    fn picture_of(r: Rect) -> (i32, i32) {
        (r.right - r.left - FRAME.0, r.bottom - r.top - FRAME.1 - BAR)
    }

    #[test]
    fn pulling_a_side_follows_that_side() {
        // Content 800 wide: the picture is 800 x 450.
        let right = sizing_rect(rect(100, 100, 916, 500), RIGHT, FRAME, BAR, NO_MIN, PICTURE);
        assert_eq!(right, rect(100, 100, 916, 100 + 450 + BAR + FRAME.1));
        let left = sizing_rect(rect(100, 100, 916, 500), LEFT, FRAME, BAR, NO_MIN, PICTURE);
        assert_eq!(left, right);
        // Picture 450 tall: 800 wide, grown at the right.
        let r = rect(100, 100, 400, 100 + 450 + BAR + FRAME.1);
        let bottom = sizing_rect(r, BOTTOM, FRAME, BAR, NO_MIN, PICTURE);
        assert_eq!(bottom, rect(100, 100, 916, r.bottom));
        let top = sizing_rect(r, TOP, FRAME, BAR, NO_MIN, PICTURE);
        assert_eq!(top, bottom);
    }

    #[test]
    fn the_opposite_side_stays_put() {
        let r = rect(100, 100, 916, 900);
        let left = sizing_rect(r, LEFT, FRAME, BAR, NO_MIN, PICTURE);
        assert_eq!((left.right, left.top), (916, 100));
        let top = sizing_rect(r, TOP, FRAME, BAR, NO_MIN, PICTURE);
        assert_eq!((top.left, top.bottom), (100, 900));
        let corner = sizing_rect(r, TOP_LEFT, FRAME, BAR, NO_MIN, PICTURE);
        assert_eq!((corner.right, corner.bottom), (916, 900));
        let corner = sizing_rect(r, TOP_RIGHT, FRAME, BAR, NO_MIN, PICTURE);
        assert_eq!((corner.left, corner.bottom), (100, 900));
        let corner = sizing_rect(r, BOTTOM_LEFT, FRAME, BAR, NO_MIN, PICTURE);
        assert_eq!((corner.right, corner.top), (916, 100));
        let corner = sizing_rect(r, BOTTOM_RIGHT, FRAME, BAR, NO_MIN, PICTURE);
        assert_eq!((corner.left, corner.top), (100, 100));
    }

    #[test]
    fn corners_follow_the_further_pull() {
        // Wide: 800 x 100 of picture goes by the width.
        let wide = rect(0, 0, 816, 100 + BAR + FRAME.1);
        let fixed = sizing_rect(wide, BOTTOM_RIGHT, FRAME, BAR, NO_MIN, PICTURE);
        assert_eq!(picture_of(fixed), (800, 450));
        // Tall: 100 x 900 of picture goes by the height.
        let tall = rect(0, 0, 116, 900 + BAR + FRAME.1);
        let fixed = sizing_rect(tall, BOTTOM_RIGHT, FRAME, BAR, NO_MIN, PICTURE);
        assert_eq!(picture_of(fixed), (1600, 900));
    }

    #[test]
    fn every_edge_keeps_the_shape() {
        for edge in 1..=8 {
            for r in [rect(10, 20, 700, 300), rect(-500, -40, 1000, 1200)] {
                let fixed = sizing_rect(r, edge, FRAME, BAR, NO_MIN, PICTURE);
                let (w, h) = picture_of(fixed);
                let want = (f64::from(w) * 9.0 / 16.0).round() as i32;
                assert!((h - want).abs() <= 1, "edge {edge}: {w} x {h}");
            }
        }
    }

    #[test]
    fn never_smaller_than_the_least_size() {
        let fixed = sizing_rect(rect(0, 0, 50, 50), RIGHT, FRAME, BAR, (400, 300), PICTURE);
        assert!(fixed.right - fixed.left >= 400);
        assert!(fixed.bottom - fixed.top >= 300);
        let (w, h) = picture_of(fixed);
        assert!((h - (f64::from(w) * 9.0 / 16.0).round() as i32).abs() <= 1);
        // The least height can be what decides it.
        let fixed = sizing_rect(rect(0, 0, 50, 50), LEFT, FRAME, BAR, (100, 500), PICTURE);
        assert!(fixed.bottom - fixed.top >= 500);
        assert_eq!(fixed.right, 50);
    }

    #[test]
    fn fit_size_keeps_the_width_when_it_fits() {
        assert_eq!(
            fit_size((1920, 1080), 40.0, (2000.0, 2000.0), 960.0),
            (960.0, 580.0)
        );
        // A tall phone picture.
        assert_eq!(
            fit_size((1080, 2400), 40.0, (2000.0, 2000.0), 450.0),
            (450.0, 1040.0)
        );
    }

    #[test]
    fn fit_size_shrinks_to_fit() {
        // Too wide.
        assert_eq!(
            fit_size((1920, 1080), 40.0, (800.0, 2000.0), 1600.0),
            (800.0, 490.0)
        );
        // Too tall: 540 of picture fits under the bar.
        assert_eq!(
            fit_size((1920, 1080), 40.0, (4000.0, 580.0), 1600.0),
            (960.0, 580.0)
        );
        // Full screen has no bar.
        assert_eq!(
            fit_size((1920, 1080), 0.0, (1920.0, 1080.0), 4000.0),
            (1920.0, 1080.0)
        );
    }

    #[test]
    fn fit_size_takes_an_unknown_picture_as_wide() {
        assert_eq!(
            fit_size((0, 0), 40.0, (2000.0, 2000.0), 1600.0),
            (1600.0, 940.0)
        );
    }

    #[test]
    fn snap_keeps_the_width() {
        assert_eq!(snap_size((800, 490), 40.0, PICTURE, None), None);
        assert_eq!(snap_size((800, 491), 40.0, PICTURE, None), None);
        assert_eq!(snap_size((800, 600), 40.0, PICTURE, None), Some((800, 490)));
        assert_eq!(
            snap_size((800, 300), 0.0, PICTURE, Some(2000)),
            Some((800, 450))
        );
    }

    #[test]
    fn snap_keeps_the_height_when_the_width_would_be_too_tall() {
        // 1600 wide wants 940 tall, more than the screen's 800.
        assert_eq!(
            snap_size((1600, 760), 40.0, PICTURE, Some(800)),
            Some((1280, 760))
        );
    }

    #[test]
    fn the_ratio_is_right_at_the_width_it_was_set_for() {
        let (w, h) = ratio_at(800.0, 40.0, PICTURE);
        assert_eq!((w, h), (800.0, 490.0));
        // Twice as wide comes out the bar's height too tall.
        let height_at_double = 1600.0 * h / w;
        assert_eq!(height_at_double - (40.0 + 900.0), 40.0);
    }
}
