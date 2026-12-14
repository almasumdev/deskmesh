//! macOS backend: a Quartz event tap for capture, posted `CGEvent`s for
//! injection, and CoreGraphics for displays.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use core_foundation::base::TCFType;
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::mach_port::CFMachPortRef;
use core_foundation::runloop::{
    CFRunLoop, CFRunLoopRunResult, kCFRunLoopCommonModes, kCFRunLoopDefaultMode,
};
use core_foundation::string::{CFString, CFStringRef};
use core_graphics::display::CGDisplay;
use core_graphics::event::{
    CGEvent, CGEventFlags, CGEventTap, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement,
    CGEventType, CGMouseButton, CallbackResult, EventField, ScrollEventUnit,
};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use core_graphics::geometry::{CGPoint, CGRect};
use objc2_app_kit::NSEvent;

use crate::clicks::ClickCounter;
use crate::{
    MouseButton, Obstacle, Origin, Permissions, PlatformError, RawEvent, Result, ScreenInfo,
};

/// Written into every event we post, so our own capture can ignore it.
/// Written into every event DeskMesh posts, so its own capture never acts on it.
const INJECTED_MARK: i64 = 0x444D_5348;
/// Written into events posted by the self-tests, which capture can report.
const TEST_MARK: i64 = 0x444D_5354;

// Event fields that core-graphics does not name.
const FIELD_KEYBOARD_AUTOREPEAT: u32 = 8;
const FIELD_SOURCE_PID: u32 = 41;
const FIELD_SCROLL_FIXED_DELTA_AXIS_1: u32 = 93;
const FIELD_SCROLL_FIXED_DELTA_AXIS_2: u32 = 94;

const KEY_CAPS_LOCK: u16 = 57;

/// Pixels per wheel notch when injecting smooth (pixel-based) scrolling.
/// About what one notch moves in common apps on Windows.
const PIXELS_PER_LINE: f64 = 50.0;

const TAP_EVENTS: [CGEventType; 14] = [
    CGEventType::MouseMoved,
    CGEventType::LeftMouseDown,
    CGEventType::LeftMouseUp,
    CGEventType::LeftMouseDragged,
    CGEventType::RightMouseDown,
    CGEventType::RightMouseUp,
    CGEventType::RightMouseDragged,
    CGEventType::OtherMouseDown,
    CGEventType::OtherMouseUp,
    CGEventType::OtherMouseDragged,
    CGEventType::ScrollWheel,
    CGEventType::KeyDown,
    CGEventType::KeyUp,
    CGEventType::FlagsChanged,
];

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    static kAXTrustedCheckOptionPrompt: CFStringRef;
    safe fn AXIsProcessTrusted() -> u8;
    fn AXIsProcessTrustedWithOptions(options: CFDictionaryRef) -> u8;
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    /// True while a password field (or similar) has turned on Secure Input,
    /// which hides key presses from event taps.
    safe fn IsSecureEventInputEnabled() -> u8;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    safe fn CGPreflightListenEventAccess() -> bool;
    safe fn CGRequestListenEventAccess() -> bool;
    fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
    fn CGEventTapIsEnabled(tap: CFMachPortRef) -> bool;
    safe fn CGEventSourceKeyState(state: i32, key: u16) -> bool;
    safe fn CGEventSourceButtonState(state: i32, button: u32) -> bool;
    /// Private but long-standing. Lets an app hide the cursor while another app
    /// is in front, which DeskMesh nearly always is.
    safe fn CGSMainConnectionID() -> i32;
    fn CGSSetConnectionProperty(
        connection: i32,
        target: i32,
        key: CFStringRef,
        value: *const std::ffi::c_void,
    ) -> i32;
    /// Deprecated but still exported. Without it, macOS ignores the mouse
    /// for 0.25 s after every cursor warp.
    safe fn CGSetLocalEventsSuppressionInterval(seconds: f64) -> i32;
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOPMAssertionDeclareUserActivity(
        name: CFStringRef,
        user_type: u32,
        assertion: *mut u32,
    ) -> i32;
}

unsafe extern "C" {
    fn pthread_set_qos_class_self_np(class: u32, relative_priority: i32) -> i32;
    fn sysctlbyname(
        name: *const std::ffi::c_char,
        value: *mut std::ffi::c_void,
        size: *mut usize,
        new_value: *mut std::ffi::c_void,
        new_size: usize,
    ) -> i32;
}

/// Brings this app's window in front of other apps' windows. DeskMesh lives in
/// the menu bar and has no Dock icon, so macOS doesn't do this by itself when
/// its window opens. Call it from the main thread.
pub fn bring_to_front() {
    if let Some(main_thread) = objc2_foundation::MainThreadMarker::new() {
        #[allow(deprecated)]
        objc2_app_kit::NSApplication::sharedApplication(main_thread)
            .activateIgnoringOtherApps(true);
    }
}

/// macOS's classes of work: what someone is doing right now, and what can wait.
const QOS_USER_INTERACTIVE: u32 = 0x21;
const QOS_UTILITY: u32 = 0x11;

/// Puts the thread that calls it in the class macOS runs first, the one its own
/// pointer handling is in. Threads start in a lower one, and on a Mac that is
/// busy or short of memory they wait behind everything that someone is using.
pub fn prioritize_this_thread() {
    // SAFETY: changes only the calling thread.
    unsafe { pthread_set_qos_class_self_np(QOS_USER_INTERACTIVE, 0) };
}

/// Puts the thread that calls it in a class that waits for interactive work.
pub fn deprioritize_this_thread() {
    // SAFETY: changes only the calling thread.
    unsafe { pthread_set_qos_class_self_np(QOS_UTILITY, 0) };
}

/// Whether macOS says it is short of memory right now.
pub fn memory_pressure() -> Option<&'static str> {
    let mut level: i32 = 0;
    let mut size = size_of::<i32>();
    // SAFETY: the name ends in a zero byte, and `level` is the size it says.
    let failed = unsafe {
        sysctlbyname(
            c"kern.memorystatus_vm_pressure_level".as_ptr(),
            (&raw mut level).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    } != 0;
    match level {
        _ if failed => None,
        2 => Some("getting short"),
        4 => Some("critically short"),
        _ => None,
    }
}

/// The keyboard and mouse as the hardware reports them.
const HARDWARE_STATE: i32 = 1;

/// Whether local input is only reported at screen edges and while forwarding.
pub fn reports_only_edge_arrivals() -> bool {
    false
}

/// Whether the keyboard has this key down. Key presses are hidden from DeskMesh
/// while a password field is active, and this is how a release missed then is
/// noticed.
pub fn key_is_down(code: u32) -> Option<bool> {
    let code = u16::try_from(code).ok()?;
    // Caps Lock is a state here, not a held key.
    (code != KEY_CAPS_LOCK).then(|| CGEventSourceKeyState(HARDWARE_STATE, code))
}

/// Whether any mouse button is down.
pub fn any_button_down() -> Option<bool> {
    Some((0..5).any(|button| CGEventSourceButtonState(HARDWARE_STATE, button)))
}

pub fn input_obstacle() -> Option<Obstacle> {
    (IsSecureEventInputEnabled() != 0).then_some(Obstacle::SecureInput)
}

pub fn restore_cursor() {}

/// Tells macOS this app is in use even with no window open, so App Nap never
/// slows it down. Idle sleep is still allowed. The activity lasts as long as the
/// app runs, so it is never ended.
pub fn stay_responsive() {
    use objc2_foundation::{NSActivityOptions, NSProcessInfo, NSString};
    let options = NSActivityOptions::UserInitiatedAllowingIdleSystemSleep
        | NSActivityOptions::LatencyCritical;
    let reason = NSString::from_str("Sharing the keyboard and mouse");
    let activity = NSProcessInfo::processInfo().beginActivityWithOptions_reason(options, &reason);
    std::mem::forget(activity);
}

type Cleanup = Box<dyn Fn() + Send + Sync>;
static AT_EXIT: std::sync::OnceLock<Cleanup> = std::sync::OnceLock::new();

unsafe extern "C" {
    fn atexit(callback: extern "C" fn()) -> i32;
}

extern "C" fn run_at_exit() {
    if let Some(cleanup) = AT_EXIT.get() {
        cleanup();
    }
}

/// Quit from the Dock or the menu bar, and logging out or shutting down, all
/// end the app from inside macOS without returning to DeskMesh's own code. So
/// the goodbye to the other computers is said as the process exits.
pub fn on_session_end(cleanup: impl Fn() + Send + Sync + 'static) {
    if AT_EXIT.set(Box::new(cleanup)).is_ok() {
        // SAFETY: registers a plain function that lives as long as the program.
        unsafe { atexit(run_at_exit) };
    }
}

pub fn cursor_guard(_pid: u32) {}

/// The system's double-click speed setting.
pub fn double_click_interval() -> Duration {
    Duration::from_secs_f64(NSEvent::doubleClickInterval())
}

pub fn hide_own_console() {}

pub fn pointer_position() -> Result<(f64, f64)> {
    pointer_now().ok_or_else(|| os("could not read the pointer position"))
}

pub fn pointer_now() -> Option<(f64, f64)> {
    cursor_position().map(|p| (p.x, p.y))
}

/// The window in front at a point, by its window number. Menus, the Dock and
/// other apps' floating panels sit above ordinary windows without being in the
/// way for long, and some are see-through, so of other apps only ordinary
/// windows count.
pub fn window_at(x: f64, y: f64) -> Option<u64> {
    use core_foundation::number::{CFNumber, CFNumberRef};
    use core_graphics::window::{
        copy_window_info, kCGNullWindowID, kCGWindowAlpha, kCGWindowBounds, kCGWindowLayer,
        kCGWindowListExcludeDesktopElements, kCGWindowListOptionOnScreenOnly, kCGWindowNumber,
        kCGWindowOwnerPID,
    };
    let windows = copy_window_info(
        kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements,
        kCGNullWindowID,
    )?;
    let own = i64::from(std::process::id());
    let point = CGPoint::new(x, y);
    // Front to back.
    for item in windows.iter() {
        // SAFETY: each item of this list is a dictionary describing a window.
        let about: CFDictionary =
            unsafe { CFDictionary::wrap_under_get_rule(*item as CFDictionaryRef) };
        // SAFETY: the keys are the system's own constants.
        let value = |key: CFStringRef| about.find(key.cast()).map(|v| *v);
        let number = |key: CFStringRef| {
            value(key)
                // SAFETY: these keys hold numbers.
                .map(|v| unsafe { CFNumber::wrap_under_get_rule(v as CFNumberRef) })
        };
        let bounds = value(unsafe { kCGWindowBounds }).and_then(|v| {
            // SAFETY: the bounds are a dictionary of a rectangle.
            let rect: CFDictionary = unsafe { CFDictionary::wrap_under_get_rule(v.cast()) };
            CGRect::from_dict_representation(&rect)
        });
        if !bounds.is_some_and(|b| b.contains(&point)) {
            continue;
        }
        let alpha = number(unsafe { kCGWindowAlpha }).and_then(|n| n.to_f64());
        let layer = number(unsafe { kCGWindowLayer }).and_then(|n| n.to_i64());
        let pid = number(unsafe { kCGWindowOwnerPID }).and_then(|n| n.to_i64());
        if alpha.is_some_and(|a| a <= 0.0) || (layer != Some(0) && pid != Some(own)) {
            continue;
        }
        return number(unsafe { kCGWindowNumber })
            .and_then(|n| n.to_i64())
            .and_then(|n| u64::try_from(n).ok());
    }
    None
}

/// The window number of the window holding an AppKit view, the same number
/// [`window_at`] gives. Call it on the main thread.
pub fn window_number(ns_view: *mut std::ffi::c_void) -> Option<u64> {
    if ns_view.is_null() {
        return None;
    }
    // SAFETY: the caller passes a view the window system gave it, which lives
    // while its window is open.
    let view = unsafe { &*ns_view.cast::<objc2_app_kit::NSView>() };
    u64::try_from(view.window()?.windowNumber()).ok()
}

fn os(msg: impl Into<String>) -> PlatformError {
    PlatformError::Os(msg.into())
}

pub fn permissions() -> Permissions {
    Permissions {
        accessibility: AXIsProcessTrusted() != 0,
        input_monitoring: CGPreflightListenEventAccess(),
    }
}

pub fn request_permissions() {
    let granted = permissions();
    if !granted.accessibility {
        request_accessibility();
    } else if !granted.input_monitoring {
        request_input_monitoring();
    }
}

/// Asks macOS for Accessibility, which adds this app to that list in Settings,
/// and opens that page. Macs only let people turn these on themselves.
pub fn request_accessibility() {
    // SAFETY: the key is a CFString constant exported by ApplicationServices.
    let key = unsafe { CFString::wrap_under_get_rule(kAXTrustedCheckOptionPrompt) };
    let options = CFDictionary::from_CFType_pairs(&[(key, CFBoolean::true_value())]);
    // SAFETY: `options` is a valid dictionary for the duration of the call.
    unsafe { AXIsProcessTrustedWithOptions(options.as_concrete_TypeRef()) };
    open_privacy_page("Privacy_Accessibility");
}

/// The same for Input Monitoring.
pub fn request_input_monitoring() {
    CGRequestListenEventAccess();
    open_privacy_page("Privacy_ListenEvent");
}

fn open_privacy_page(page: &str) {
    let _ = std::process::Command::new("open")
        .arg(format!(
            "x-apple.systempreferences:com.apple.preference.security?{page}"
        ))
        .spawn();
}

pub fn screens() -> Result<Vec<ScreenInfo>> {
    let ids = CGDisplay::active_displays()
        .map_err(|e| os(format!("could not list displays (CGError {e})")))?;
    Ok(ids
        .into_iter()
        .map(|id| {
            let display = CGDisplay::new(id);
            let b = display.bounds();
            let pixels = display
                .display_mode()
                .map_or(b.size.width, |m| m.pixel_width() as f64);
            // With nothing known about a display, macOS makes up a size that
            // comes to exactly 72 pixels an inch.
            let stated = display.screen_size().width;
            let made_up = stated > 0.0 && (pixels / (stated / 25.4) - 72.0).abs() < 0.5;
            let width_mm = (!made_up)
                .then(|| crate::believable_width_mm(pixels, stated))
                .flatten();
            ScreenInfo {
                id,
                width_mm,
                x: b.origin.x,
                y: b.origin.y,
                width: b.size.width,
                height: b.size.height,
                scale: if b.size.width > 0.0 {
                    pixels / b.size.width
                } else {
                    1.0
                },
                primary: display.is_main(),
            }
        })
        .collect())
}

fn modifier_flag(code: u16) -> Option<CGEventFlags> {
    Some(match code {
        54 | 55 => CGEventFlags::CGEventFlagCommand,
        56 | 60 => CGEventFlags::CGEventFlagShift,
        58 | 61 => CGEventFlags::CGEventFlagAlternate,
        59 | 62 => CGEventFlags::CGEventFlagControl,
        57 => CGEventFlags::CGEventFlagAlphaShift,
        63 => CGEventFlags::CGEventFlagSecondaryFn,
        _ => return None,
    })
}

/// The modifier bits of event flags: Command, Shift, Option, Control and Fn,
/// and the low bits that say which side's key is down.
const MODIFIER_BITS: CGEventFlags = CGEventFlags::from_bits_retain(
    CGEventFlags::CGEventFlagCommand.bits()
        | CGEventFlags::CGEventFlagShift.bits()
        | CGEventFlags::CGEventFlagAlternate.bits()
        | CGEventFlags::CGEventFlagControl.bits()
        | CGEventFlags::CGEventFlagSecondaryFn.bits()
        | 0x20FF,
);

/// A pointer event's flags with its modifiers replaced by the held ones.
/// Caps Lock and the rest are kept, as they are states, not held keys.
fn pointer_flags(current: CGEventFlags, held: CGEventFlags) -> CGEventFlags {
    (current & !MODIFIER_BITS) | held
}

fn keycode(event: &CGEvent) -> u16 {
    event.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE) as u16
}

// ---------------------------------------------------------------- capture

thread_local! {
    /// The running tap's port, so the callback can re-enable the tap after
    /// macOS disables it (for a slow callback or a secure input field).
    static TAP_PORT: Cell<CFMachPortRef> = const { Cell::new(std::ptr::null_mut()) };
}

pub struct Capture {
    swallow: Arc<AtomicBool>,
    /// Asked to keep the pointer hidden while nothing is blocked.
    parked: AtomicBool,
    /// Whether the pointer is hidden right now. Each hide must have one show.
    cursor_hidden: AtomicBool,
    stop: Arc<AtomicBool>,
    anchor: Arc<Anchor>,
    /// Whether the tap is on, as last seen by its thread after turning it
    /// back on. Off for good, input held here reaches nothing.
    tap_on: Arc<AtomicBool>,
    run_loop: CFRunLoop,
    thread: Option<JoinHandle<()>>,
}

impl Capture {
    /// Starts reading the keyboard and mouse on a background thread. Every
    /// event is passed to `handler` on that thread, so it must return quickly.
    pub fn start(handler: impl FnMut(RawEvent, Origin) + Send + 'static) -> Result<Self> {
        Self::start_with(handler, false)
    }

    /// Like [`Capture::start`], but also reports events that DeskMesh itself
    /// injected. Used by the self-test.
    pub fn start_including_injected(
        handler: impl FnMut(RawEvent, Origin) + Send + 'static,
    ) -> Result<Self> {
        Self::start_with(handler, true)
    }

    fn start_with(
        handler: impl FnMut(RawEvent, Origin) + Send + 'static,
        include_injected: bool,
    ) -> Result<Self> {
        allow_hiding_cursor_from_background();
        let swallow = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let anchor = Arc::new(Anchor::default());
        let tap_on = Arc::new(AtomicBool::new(true));
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread = {
            let (swallow, stop, anchor, on) = (
                Arc::clone(&swallow),
                Arc::clone(&stop),
                Arc::clone(&anchor),
                Arc::clone(&tap_on),
            );
            std::thread::Builder::new()
                .name("deskmesh-capture".into())
                .spawn(move || {
                    run_tap(
                        handler,
                        include_injected,
                        swallow,
                        stop,
                        anchor,
                        on,
                        ready_tx,
                    );
                })
                .map_err(|e| os(format!("could not start the capture thread: {e}")))?
        };
        match ready_rx.recv() {
            Ok(Ok(run_loop)) => Ok(Self {
                swallow,
                parked: AtomicBool::new(false),
                cursor_hidden: AtomicBool::new(false),
                stop,
                anchor,
                tap_on,
                run_loop,
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => Err(os("the capture thread stopped unexpectedly")),
        }
    }

    /// While on, local input is blocked and the cursor is frozen and hidden,
    /// but events still reach the handler.
    /// Returns false if input couldn't be held back. That doesn't happen here.
    pub fn set_swallow(&self, on: bool) -> bool {
        if on {
            // Detaching the mouse from the cursor does not take effect for a
            // background process, so the tap also warps the cursor back here.
            if let Some(at) = cursor_position() {
                self.anchor.set(at);
            }
            CGSetLocalEventsSuppressionInterval(0.0);
        }
        if self.swallow.swap(on, Ordering::SeqCst) == on {
            return true;
        }
        let _ = CGDisplay::associate_mouse_and_mouse_cursor_position(!on);
        self.update_cursor();
        true
    }

    /// Keeps the pointer hidden while nothing is blocked, for when it has moved
    /// on to another computer.
    pub fn set_pointer_hidden(&self, on: bool) {
        self.parked.store(on, Ordering::SeqCst);
        self.update_cursor();
    }

    fn update_cursor(&self) {
        let hide = self.swallow.load(Ordering::SeqCst) || self.parked.load(Ordering::SeqCst);
        if self.cursor_hidden.load(Ordering::SeqCst) == hide {
            return;
        }
        let main = CGDisplay::main();
        let done = if hide {
            main.hide_cursor()
        } else {
            main.show_cursor()
        };
        // A hide or show that didn't happen is tried again the next time, or
        // the pointer could stay hidden for good.
        if done.is_ok() {
            self.cursor_hidden.store(hide, Ordering::SeqCst);
        }
    }

    /// The tap works out held modifiers from every event's flags, so there is
    /// nothing kept here to forget.
    pub fn forget_held(&self) {}

    /// Puts the hidden pointer where it will be shown next, so it isn't seen
    /// where it was for a moment and then jump.
    pub fn land_at(&self, x: f64, y: f64) {
        let at = CGPoint::new(x, y);
        // The tap puts a pointer that moves back where it is held.
        self.anchor.set(at);
        // Without this, macOS ignores the mouse for a quarter of a second after
        // the move, input sent on behalf of another computer included.
        CGSetLocalEventsSuppressionInterval(0.0);
        let _ = CGDisplay::warp_mouse_cursor_position(at);
    }

    /// Whether input held here stopped reaching DeskMesh: the tap is off and
    /// can't be turned on again, or permission for it was taken away. The
    /// pointer then has to come home, or it stays hidden with no way back.
    pub fn input_lost(&self) -> bool {
        self.swallow.load(Ordering::SeqCst)
            && (!self.tap_on.load(Ordering::SeqCst)
                || AXIsProcessTrusted() == 0
                || !CGPreflightListenEventAccess())
    }
}

impl Capture {
    /// Only Wayland needs to be told in advance. Here the pointer is watched.
    pub fn set_edges(&self, _edges: &[deskmesh_proto::Edge]) {}
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.set_pointer_hidden(false);
        self.set_swallow(false);
        self.stop.store(true, Ordering::SeqCst);
        self.run_loop.stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Tracks held modifier keys, which macOS reports only as flag changes.
#[derive(Default)]
struct Modifiers(HashSet<u16>);

/// Where the cursor is held while local input is blocked.
#[derive(Default)]
struct Anchor {
    x: AtomicU64,
    y: AtomicU64,
}

impl Anchor {
    fn set(&self, p: CGPoint) {
        self.x.store(p.x.to_bits(), Ordering::Relaxed);
        self.y.store(p.y.to_bits(), Ordering::Relaxed);
    }

    fn get(&self) -> CGPoint {
        CGPoint::new(
            f64::from_bits(self.x.load(Ordering::Relaxed)),
            f64::from_bits(self.y.load(Ordering::Relaxed)),
        )
    }
}

/// Without this, macOS only hides the cursor while DeskMesh is the app in front,
/// so the Mac's pointer stays on screen while another computer is being used.
fn allow_hiding_cursor_from_background() {
    let key = CFString::new("SetsCursorInBackground");
    let connection = CGSMainConnectionID();
    // SAFETY: both objects are valid for the call, which copies what it keeps.
    let result = unsafe {
        CGSSetConnectionProperty(
            connection,
            connection,
            key.as_concrete_TypeRef(),
            CFBoolean::true_value().as_CFTypeRef(),
        )
    };
    if result != 0 {
        crate::note(format!(
            "Couldn't allow hiding the cursor in the background: error {result}"
        ));
    }
}

fn cursor_position() -> Option<CGPoint> {
    let source = CGEventSource::new(CGEventSourceStateID::CombinedSessionState).ok()?;
    CGEvent::new(source).ok().map(|e| e.location())
}

fn run_tap(
    handler: impl FnMut(RawEvent, Origin) + Send + 'static,
    include_injected: bool,
    swallow: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    anchor: Arc<Anchor>,
    tap_on: Arc<AtomicBool>,
    ready: mpsc::Sender<Result<CFRunLoop>>,
) {
    // macOS turns off a tap that answers slowly, and every movement waits here.
    prioritize_this_thread();
    let handler = RefCell::new(handler);
    let modifiers = RefCell::new(Modifiers::default());
    let tap = CGEventTap::new(
        CGEventTapLocation::HID,
        CGEventTapPlacement::HeadInsertEventTap,
        CGEventTapOptions::Default,
        TAP_EVENTS.to_vec(),
        move |_proxy, etype, event| {
            if matches!(
                etype,
                CGEventType::TapDisabledByTimeout | CGEventType::TapDisabledByUserInput
            ) {
                reenable_tap();
                return CallbackResult::Keep;
            }
            let mark = event.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA);
            let ours = mark == TEST_MARK;
            if mark == INJECTED_MARK || (ours && !include_injected) {
                return CallbackResult::Keep;
            }
            // Events posted by a process carry its ID; hardware events carry 0.
            let origin = if ours {
                Origin::DeskMesh
            } else if event.get_integer_value_field(FIELD_SOURCE_PID) != 0 {
                Origin::OtherApp
            } else {
                Origin::Device
            };
            let mut emit = |raw| (handler.borrow_mut())(raw, origin);
            translate(etype, event, &mut modifiers.borrow_mut(), &mut emit);
            if is_reserved_shortcut(etype, event) {
                return CallbackResult::Drop;
            }
            if swallow.load(Ordering::Relaxed) {
                if matches!(
                    etype,
                    CGEventType::MouseMoved
                        | CGEventType::LeftMouseDragged
                        | CGEventType::RightMouseDragged
                        | CGEventType::OtherMouseDragged
                ) {
                    let _ = CGDisplay::warp_mouse_cursor_position(anchor.get());
                }
                CallbackResult::Drop
            } else {
                CallbackResult::Keep
            }
        },
    );
    let Ok(tap) = tap else {
        let _ = ready.send(Err(PlatformError::PermissionDenied(
            "Accessibility and Input Monitoring (System Settings → Privacy & Security)",
        )));
        return;
    };
    let Ok(source) = tap.mach_port().create_runloop_source(0) else {
        let _ = ready.send(Err(os("could not attach the event tap to a run loop")));
        return;
    };
    let run_loop = CFRunLoop::get_current();
    // SAFETY: kCFRunLoopCommonModes is a constant provided by CoreFoundation.
    run_loop.add_source(&source, unsafe { kCFRunLoopCommonModes });
    TAP_PORT.with(|port| port.set(tap.mach_port().as_concrete_TypeRef()));
    tap.enable();
    let _ = ready.send(Ok(run_loop.clone()));

    while !stop.load(Ordering::SeqCst) {
        // SAFETY: kCFRunLoopDefaultMode is a constant provided by CoreFoundation.
        let ran = CFRunLoop::run_in_mode(
            unsafe { kCFRunLoopDefaultMode },
            Duration::from_millis(250),
            false,
        );
        // With its source gone, the run loop returns at once: not a busy loop.
        if matches!(ran, CFRunLoopRunResult::Finished) {
            std::thread::sleep(Duration::from_millis(250));
        }
        // macOS can turn a tap off without saying so. Left off, nothing would
        // be captured until DeskMesh was restarted.
        let port = tap.mach_port().as_concrete_TypeRef();
        // SAFETY: the port belongs to the tap created above, alive in this scope.
        let mut on = unsafe { CGEventTapIsEnabled(port) };
        if !on {
            reenable_tap();
            // SAFETY: as above.
            on = unsafe { CGEventTapIsEnabled(port) };
        }
        tap_on.store(on, Ordering::SeqCst);
    }
    TAP_PORT.with(|port| port.set(std::ptr::null_mut()));
}

fn reenable_tap() {
    TAP_PORT.with(|port| {
        let port = port.get();
        if !port.is_null() {
            // SAFETY: the port belongs to the tap that is running on this thread.
            unsafe { CGEventTapEnable(port, true) };
        }
    });
}

fn translate(
    etype: CGEventType,
    event: &CGEvent,
    modifiers: &mut Modifiers,
    emit: &mut impl FnMut(RawEvent),
) {
    use CGEventType as T;
    let clicks = event.get_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE);
    let mut button = |button, pressed| {
        emit(RawEvent::Button {
            button,
            pressed,
            clicks,
        })
    };
    match etype {
        T::MouseMoved | T::LeftMouseDragged | T::RightMouseDragged | T::OtherMouseDragged => {
            let p = event.location();
            emit(RawEvent::Motion {
                x: p.x,
                y: p.y,
                dx: event.get_integer_value_field(EventField::MOUSE_EVENT_DELTA_X) as f64,
                dy: event.get_integer_value_field(EventField::MOUSE_EVENT_DELTA_Y) as f64,
            });
        }
        T::LeftMouseDown => button(MouseButton::Left, true),
        T::LeftMouseUp => button(MouseButton::Left, false),
        T::RightMouseDown => button(MouseButton::Right, true),
        T::RightMouseUp => button(MouseButton::Right, false),
        T::OtherMouseDown | T::OtherMouseUp => {
            let which = match event.get_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER) {
                2 => MouseButton::Middle,
                3 => MouseButton::Back,
                4 => MouseButton::Forward,
                _ => return,
            };
            button(which, matches!(etype, T::OtherMouseDown));
        }
        T::KeyDown | T::KeyUp => {
            // Repeats of a held key are reported too: an injected key doesn't
            // repeat on the receiving computer.
            emit(RawEvent::Key {
                code: keycode(event).into(),
                pressed: matches!(etype, T::KeyDown),
            });
        }
        T::FlagsChanged => {
            let code = keycode(event);
            let Some(flag) = modifier_flag(code) else {
                return;
            };
            if code == KEY_CAPS_LOCK {
                // Caps Lock reports one event per toggle, never a release.
                emit(RawEvent::Key {
                    code: code.into(),
                    pressed: true,
                });
                emit(RawEvent::Key {
                    code: code.into(),
                    pressed: false,
                });
                return;
            }
            let was_down = modifiers.0.contains(&code);
            let flagged = event.get_flags().contains(flag);
            let twin_down = modifiers
                .0
                .iter()
                .any(|&other| other != code && modifier_flag(other) == Some(flag));
            // With both Shift keys held, releasing one keeps the flag set, so
            // a second event for a key that is already down means release. With
            // the other one up it can't be: the earlier release was hidden, by
            // a password field for instance, and this is the key going down
            // again.
            let pressed = flagged && (!was_down || !twin_down);
            if pressed {
                modifiers.0.insert(code);
            } else {
                modifiers.0.remove(&code);
            }
            if pressed != was_down {
                emit(RawEvent::Key {
                    code: code.into(),
                    pressed,
                });
            }
        }
        T::ScrollWheel => emit(RawEvent::Scroll {
            dx: event.get_double_value_field(FIELD_SCROLL_FIXED_DELTA_AXIS_2),
            dy: event.get_double_value_field(FIELD_SCROLL_FIXED_DELTA_AXIS_1),
        }),
        _ => {}
    }
}

// -------------------------------------------------------------- injection

pub struct Injector {
    mark: i64,
    source: CGEventSource,
    /// The displays, kept up to date by the helper thread.
    screens: Arc<std::sync::Mutex<Vec<CGRect>>>,
    /// Wakes the helper thread. It does what can keep a busy Mac waiting.
    helper: mpsc::Sender<()>,
    /// When the helper was last woken.
    helped_at: Option<Instant>,
    buttons: HashSet<MouseButton>,
    keys: HashSet<u16>,
    clicks: ClickCounter,
    scroll_left_over: (f64, f64),
    /// Where the pointer was last put, and when. Posted events take a moment to
    /// show up in what the system reports, so asking it straight after a move
    /// gives the place before the move.
    posted: Option<(CGPoint, Instant)>,
    /// The controller's clock at one button press, and when that arrived here.
    press_clock: Option<(u32, Instant)>,
    /// When the controller says its next press was made, on this clock.
    next_press: Option<Instant>,
}

/// A place the pointer was put this recently is taken over what the system
/// reports.
const POSTED_COUNTS_FOR: Duration = Duration::from_millis(100);
/// While this Mac is being used from another computer, this often: macOS is
/// told someone is using it, and the displays are listed again, as they can
/// change while running.
const HELP_EVERY: Duration = Duration::from_secs(2);
/// A press time further ahead than this can't be right.
const PRESS_AHEAD_AT_MOST: Duration = Duration::from_secs(5);

/// Runs on a thread of its own for as long as its injector lives. Each time it
/// is woken, it tells macOS that someone is using this Mac, and lists the
/// displays again. Input sent by a program doesn't count as use by itself, so
/// without the first the display could sleep, or the screen lock, in the middle
/// of being used from another computer. It also wakes a sleeping display.
fn help_while_in_use(woken: &mpsc::Receiver<()>, screens: &std::sync::Mutex<Vec<CGRect>>) {
    deprioritize_this_thread();
    let name = CFString::new("DeskMesh: in use from another computer");
    let mut activity = 0_u32;
    while woken.recv().is_ok() {
        // SAFETY: the name lives through the call, and the handle is this
        // thread's own, which macOS reuses from one call to the next.
        unsafe {
            IOPMAssertionDeclareUserActivity(name.as_concrete_TypeRef(), 0, &mut activity);
        }
        if let Some(now) = display_bounds() {
            *screens
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = now;
        }
    }
}

fn display_bounds() -> Option<Vec<CGRect>> {
    let ids = CGDisplay::active_displays().ok()?;
    Some(
        ids.into_iter()
            .map(|id| CGDisplay::new(id).bounds())
            .collect(),
    )
}

impl Injector {
    pub fn new() -> Result<Self> {
        Self::with_mark(INJECTED_MARK)
    }

    /// An injector whose events a capture started with
    /// `Capture::start_including_injected` reports, for self-tests.
    pub fn for_tests() -> Result<Self> {
        Self::with_mark(TEST_MARK)
    }

    fn with_mark(mark: i64) -> Result<Self> {
        let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
            .map_err(|()| os("could not create an event source"))?;
        let screens = display_bounds().ok_or_else(|| os("could not list displays"))?;
        let screens = Arc::new(std::sync::Mutex::new(screens));
        let (helper, woken) = mpsc::channel();
        let kept = Arc::clone(&screens);
        std::thread::Builder::new()
            .name("deskmesh-inject-helper".into())
            .spawn(move || help_while_in_use(&woken, &kept))
            .map_err(|e| os(format!("could not start the helper thread: {e}")))?;
        Ok(Self {
            mark,
            source,
            screens,
            helper,
            helped_at: None,
            buttons: HashSet::new(),
            keys: HashSet::new(),
            clicks: ClickCounter::default(),
            scroll_left_over: (0.0, 0.0),
            posted: None,
            press_clock: None,
            next_press: None,
        })
    }

    pub fn move_to(&mut self, x: f64, y: f64) -> Result<()> {
        self.someone_is_here();
        let from = self.cursor()?;
        let to = self.clamp_to_screens(CGPoint::new(x, y));
        self.post_motion(to, to.x - from.x, to.y - from.y)
    }

    pub fn move_by(&mut self, dx: f64, dy: f64) -> Result<()> {
        self.someone_is_here();
        let from = self.cursor()?;
        let to = self.clamp_to_screens(CGPoint::new(from.x + dx, from.y + dy));
        self.post_motion(to, dx, dy)
    }

    /// Notes that someone is using this Mac from another computer. The helper
    /// thread acts on it: asking macOS anything can take a long time when the
    /// Mac is busy or short of memory, and the pointer must not wait for that.
    fn someone_is_here(&mut self) {
        if self.helped_at.is_some_and(|at| at.elapsed() < HELP_EVERY) {
            return;
        }
        self.helped_at = Some(Instant::now());
        let _ = self.helper.send(());
    }

    /// Gets ready for a pointer that is about to arrive. After a long rest macOS
    /// has put this thread's memory away, and fetching it takes a moment that
    /// the first movement would otherwise wait for.
    pub fn warm(&mut self) {
        let _ = self.cursor();
        let _ = self.clamp_to_screens(CGPoint::new(0.0, 0.0));
    }

    /// When the controller made the button press that comes next. Clicks are
    /// counted by these times, so two clicks that the network held up and then
    /// delivered together don't turn into a double click.
    pub fn press_time(&mut self, millis: u32) {
        let now = Instant::now();
        let (base, arrived) = *self.press_clock.get_or_insert((millis, now));
        let at = arrived + Duration::from_millis(u64::from(millis.wrapping_sub(base)));
        if at > now + PRESS_AHEAD_AT_MOST {
            // The controller's clock started again. Count from this press.
            self.press_clock = Some((millis, now));
            self.next_press = Some(now);
        } else {
            self.next_press = Some(at);
        }
    }

    pub fn button(&mut self, button: MouseButton, pressed: bool) -> Result<()> {
        use CGEventType as T;
        let (kind, cg_button, number) = match button {
            MouseButton::Left => (
                if pressed {
                    T::LeftMouseDown
                } else {
                    T::LeftMouseUp
                },
                CGMouseButton::Left,
                0,
            ),
            MouseButton::Right => (
                if pressed {
                    T::RightMouseDown
                } else {
                    T::RightMouseUp
                },
                CGMouseButton::Right,
                1,
            ),
            MouseButton::Middle => (other(pressed), CGMouseButton::Center, 2),
            MouseButton::Back => (other(pressed), CGMouseButton::Center, 3),
            MouseButton::Forward => (other(pressed), CGMouseButton::Center, 4),
        };
        self.someone_is_here();
        let at = self.cursor()?;
        // Made first: if it can't be, a button being let go stays on the list
        // and is let go later.
        let event = self.mouse_event(kind, at, cg_button)?;
        let clicks = if pressed {
            let when = self.next_press.take().unwrap_or_else(Instant::now);
            self.clicks
                .press(button, (at.x, at.y), when, double_click_interval())
        } else {
            self.clicks.count_of(button)
        };
        event.set_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER, number);
        event.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, clicks);
        if pressed {
            self.buttons.insert(button);
        } else {
            self.buttons.remove(&button);
        }
        self.carry_held_modifiers(&event);
        self.post(event);
        Ok(())
    }

    pub fn scroll(&mut self, dx: f64, dy: f64) -> Result<()> {
        // Small steps round to whole pixels, so carry what rounding left over.
        let pixels = |lines: f64, left_over: &mut f64| {
            let exact = lines * PIXELS_PER_LINE + *left_over;
            let whole = exact.round();
            *left_over = exact - whole;
            whole as i32
        };
        let down = pixels(dy, &mut self.scroll_left_over.1);
        let across = pixels(dx, &mut self.scroll_left_over.0);
        if down == 0 && across == 0 {
            return Ok(());
        }
        let event = CGEvent::new_scroll_event(
            self.source.clone(),
            ScrollEventUnit::PIXEL,
            2,
            down,
            across,
            0,
        )
        .map_err(|()| os("could not create a scroll event"))?;
        self.carry_held_modifiers(&event);
        self.post(event);
        Ok(())
    }

    pub fn key(&mut self, code: u32, pressed: bool) -> Result<()> {
        let code = u16::try_from(code).map_err(|_| os(format!("invalid macOS key code {code}")))?;
        self.someone_is_here();
        // Made first: if it can't be, a key being let go stays on the list and
        // is let go later.
        let event = CGEvent::new_keyboard_event(self.source.clone(), code, pressed)
            .map_err(|()| os("could not create a key event"))?;
        let repeat = if pressed {
            !self.keys.insert(code)
        } else {
            self.keys.remove(&code);
            false
        };
        event.set_flags(self.held_modifier_flags());
        if repeat {
            event.set_integer_value_field(FIELD_KEYBOARD_AUTOREPEAT, 1);
        }
        self.post(event);
        Ok(())
    }

    /// Releases every key and button this injector is holding down. Control
    /// has ended, so the pointer may be moved by someone else from here on, and
    /// the next controller keeps its own time.
    pub fn release_all(&mut self) {
        for code in self.keys.clone() {
            let _ = self.key(code.into(), false);
        }
        for button in self.buttons.clone() {
            let _ = self.button(button, false);
        }
        self.posted = None;
        self.press_clock = None;
        self.next_press = None;
    }

    fn post(&self, event: CGEvent) {
        event.set_integer_value_field(EventField::EVENT_SOURCE_USER_DATA, self.mark);
        event.post(CGEventTapLocation::HID);
    }

    fn cursor(&self) -> Result<CGPoint> {
        if let Some((at, when)) = self.posted
            && when.elapsed() < POSTED_COUNTS_FOR
        {
            return Ok(at);
        }
        CGEvent::new(self.source.clone())
            .map(|e| e.location())
            .map_err(|()| os("could not read the pointer position"))
    }

    fn mouse_event(
        &self,
        kind: CGEventType,
        at: CGPoint,
        button: CGMouseButton,
    ) -> Result<CGEvent> {
        CGEvent::new_mouse_event(self.source.clone(), kind, at, button)
            .map_err(|()| os("could not create a mouse event"))
    }

    fn post_motion(&mut self, to: CGPoint, dx: f64, dy: f64) -> Result<()> {
        // Moving with a button held is a drag, which apps tell apart from a move.
        let (kind, button, held) = if self.buttons.contains(&MouseButton::Left) {
            (
                CGEventType::LeftMouseDragged,
                CGMouseButton::Left,
                Some(MouseButton::Left),
            )
        } else if self.buttons.contains(&MouseButton::Right) {
            (
                CGEventType::RightMouseDragged,
                CGMouseButton::Right,
                Some(MouseButton::Right),
            )
        } else if let Some(&other) = self.buttons.iter().next() {
            (
                CGEventType::OtherMouseDragged,
                CGMouseButton::Center,
                Some(other),
            )
        } else {
            (CGEventType::MouseMoved, CGMouseButton::Left, None)
        };
        let event = self.mouse_event(kind, to, button)?;
        if let Some(held) = held {
            event.set_integer_value_field(
                EventField::MOUSE_EVENT_CLICK_STATE,
                self.clicks.count_of(held),
            );
        }
        event.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_X, dx.round() as i64);
        event.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_Y, dy.round() as i64);
        self.carry_held_modifiers(&event);
        self.post(event);
        self.posted = Some((to, Instant::now()));
        Ok(())
    }

    /// Gives a pointer event exactly the modifiers held through this injector.
    /// A new event takes macOS's own idea of which are held, and that can be
    /// left with Control after control moves on; every click was then a
    /// Control-click, which opens the context menu, until a key was pressed.
    fn carry_held_modifiers(&self, event: &CGEvent) {
        event.set_flags(pointer_flags(event.get_flags(), self.held_modifier_flags()));
    }

    fn held_modifier_flags(&self) -> CGEventFlags {
        self.keys
            .iter()
            .filter(|&&code| code != KEY_CAPS_LOCK)
            .filter_map(|&code| modifier_flag(code))
            .fold(CGEventFlags::CGEventFlagNull, |all, flag| all | flag)
    }

    fn clamp_to_screens(&self, p: CGPoint) -> CGPoint {
        let screens = self
            .screens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let inside = |r: &CGRect| {
            p.x >= r.origin.x
                && p.x < r.origin.x + r.size.width
                && p.y >= r.origin.y
                && p.y < r.origin.y + r.size.height
        };
        if screens.is_empty() || screens.iter().any(inside) {
            return p;
        }
        screens
            .iter()
            .map(|r| {
                CGPoint::new(
                    p.x.clamp(r.origin.x, r.origin.x + r.size.width - 1.0),
                    p.y.clamp(r.origin.y, r.origin.y + r.size.height - 1.0),
                )
            })
            .min_by(|a, b| distance(*a, p).total_cmp(&distance(*b, p)))
            .unwrap_or(p)
    }
}

impl Drop for Injector {
    fn drop(&mut self) {
        self.release_all();
    }
}

fn other(pressed: bool) -> CGEventType {
    if pressed {
        CGEventType::OtherMouseDown
    } else {
        CGEventType::OtherMouseUp
    }
}

fn distance(a: CGPoint, b: CGPoint) -> f64 {
    (a.x - b.x).hypot(a.y - b.y)
}

/// Ctrl+Option+Shift with Esc or a digit is a DeskMesh shortcut; those keys
/// never reach apps.
fn is_reserved_shortcut(etype: CGEventType, event: &CGEvent) -> bool {
    const KEYS: [u16; 10] = [53, 0x12, 0x13, 0x14, 0x15, 0x17, 0x16, 0x1A, 0x1C, 0x19];
    let mods = CGEventFlags::CGEventFlagControl
        | CGEventFlags::CGEventFlagAlternate
        | CGEventFlags::CGEventFlagShift;
    matches!(etype, CGEventType::KeyDown | CGEventType::KeyUp)
        && KEYS.contains(&keycode(event))
        && event.get_flags().contains(mods)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_click_carries_only_the_held_modifiers() {
        let stale = CGEventFlags::CGEventFlagControl
            | CGEventFlags::CGEventFlagAlphaShift
            | CGEventFlags::CGEventFlagNonCoalesced
            | CGEventFlags::from_bits_retain(0x1);
        assert_eq!(
            pointer_flags(stale, CGEventFlags::CGEventFlagNull),
            CGEventFlags::CGEventFlagAlphaShift | CGEventFlags::CGEventFlagNonCoalesced
        );
        assert_eq!(
            pointer_flags(stale, CGEventFlags::CGEventFlagCommand),
            CGEventFlags::CGEventFlagCommand
                | CGEventFlags::CGEventFlagAlphaShift
                | CGEventFlags::CGEventFlagNonCoalesced
        );
    }
}
