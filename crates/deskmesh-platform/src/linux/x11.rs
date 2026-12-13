//! X11 sessions: XInput2 raw events for capture, XTest for
//! injection, RandR for displays and XFixes to hide the pointer.
//!
//! The grab and the hidden pointer belong to this program's connection to the
//! X server, so the server undoes both by itself if the program dies.

use std::collections::HashSet;
use std::fmt::Display;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread::JoinHandle;

use x11rb::COPY_DEPTH_FROM_PARENT;
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::Event;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::xfixes::ConnectionExt as _;
use x11rb::protocol::xinput::{self, ConnectionExt as _, XIEventMask};
use x11rb::protocol::xproto::{
    self, ClientMessageEvent, ConnectionExt as _, CreateWindowAux, EventMask, GrabMode, GrabStatus,
    Time, WindowClass,
};
use x11rb::protocol::xtest::{self, ConnectionExt as _};
use x11rb::rust_connection::RustConnection;

use crate::{MouseButton, Origin, PlatformError, RawEvent, Result, ScreenInfo};

fn os(message: impl Display) -> PlatformError {
    PlatformError::Os(message.to_string())
}

fn connect() -> Result<(RustConnection, xproto::Window)> {
    let (conn, screen) = x11rb::connect(None).map_err(|e| {
        os(format!(
            "could not reach the X server, is this an X11 session? ({e})"
        ))
    })?;
    let root = conn.setup().roots[screen].root;
    Ok((conn, root))
}

pub fn available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        let Ok((conn, _)) = connect() else {
            return false;
        };
        let has = |name: &'static str| {
            conn.extension_information(name)
                .is_ok_and(|info| info.is_some())
        };
        has(xtest::X11_EXTENSION_NAME) && has(xinput::X11_EXTENSION_NAME)
    })
}

pub fn screens() -> Result<Vec<ScreenInfo>> {
    let (conn, root) = connect()?;
    let monitors = conn
        .randr_get_monitors(root, true)
        .map_err(os)?
        .reply()
        .map_err(os)?
        .monitors;
    let mut screens: Vec<ScreenInfo> = monitors
        .iter()
        .enumerate()
        .map(|(index, m)| ScreenInfo {
            id: index as u32,
            x: f64::from(m.x),
            y: f64::from(m.y),
            width: f64::from(m.width),
            height: f64::from(m.height),
            scale: 1.0,
            primary: m.primary,
            width_mm: crate::believable_width_mm(
                f64::from(m.width),
                f64::from(m.width_in_millimeters),
            ),
        })
        .collect();
    if screens.is_empty() {
        let geometry = conn.get_geometry(root).map_err(os)?.reply().map_err(os)?;
        screens.push(ScreenInfo {
            id: 0,
            x: 0.0,
            y: 0.0,
            width: f64::from(geometry.width),
            height: f64::from(geometry.height),
            scale: 1.0,
            primary: true,
            width_mm: None,
        });
    }
    if !screens.iter().any(|s| s.primary) {
        screens[0].primary = true;
    }
    Ok(screens)
}

pub fn pointer_position() -> Result<(f64, f64)> {
    let (conn, root) = connect()?;
    let pointer = conn.query_pointer(root).map_err(os)?.reply().map_err(os)?;
    Ok((f64::from(pointer.root_x), f64::from(pointer.root_y)))
}

/// A connection kept for asking what is held, which happens every half second
/// while something is.
fn asking<T>(ask: impl Fn(&RustConnection, xproto::Window) -> Option<T>) -> Option<T> {
    static CONNECTION: Mutex<Option<(RustConnection, xproto::Window)>> = Mutex::new(None);
    let mut kept = CONNECTION.lock().unwrap_or_else(PoisonError::into_inner);
    if kept.is_none() {
        *kept = connect().ok();
    }
    let (conn, root) = kept.as_ref()?;
    let answer = ask(conn, *root);
    if answer.is_none() {
        // The connection may have gone with the session. The next one starts over.
        *kept = None;
    }
    answer
}

/// Whether the X server has this key down.
pub fn key_is_down(code: u32) -> Option<bool> {
    let code = usize::try_from(code).ok().filter(|code| *code < 256)?;
    asking(|conn, _| {
        let keys = conn.query_keymap().ok()?.reply().ok()?.keys;
        Some(keys[code / 8] & (1 << (code % 8)) != 0)
    })
}

/// Where the pointer is on the root window, on the connection kept for asking
/// often.
pub fn pointer_now() -> Option<(f64, f64)> {
    asking(|conn, root| {
        let pointer = conn.query_pointer(root).ok()?.reply().ok()?;
        Some((f64::from(pointer.root_x), f64::from(pointer.root_y)))
    })
}

/// Whether the X server has a mouse button down.
pub fn any_button_down() -> Option<bool> {
    asking(|conn, root| {
        let mask = u16::from(conn.query_pointer(root).ok()?.reply().ok()?.mask);
        // Buttons 1 to 5; the wheel's presses last no time at all.
        Some(mask & 0x1F00 != 0)
    })
}

// ---------------------------------------------------------------- capture

struct CaptureState {
    conn: RustConnection,
    root: xproto::Window,
    /// Told to wake the event thread when capture ends.
    wake: xproto::Window,
    swallow: AtomicBool,
    stop: AtomicBool,
    /// Where the pointer waits while input is blocked, in the middle of a
    /// screen so that movement can't stop at an edge.
    park: Mutex<(i16, i16)>,
    /// The middle of the main screen, where it waits unless told otherwise.
    middle: (i16, i16),
    /// The next movement starts from a new position, so it has no distance.
    fresh_start: AtomicBool,
    /// Asked to keep the pointer hidden while nothing is blocked.
    parked: AtomicBool,
    /// Whether the pointer is hidden right now.
    cursor_hidden: AtomicBool,
}

pub struct Capture {
    state: Arc<CaptureState>,
    thread: Option<JoinHandle<()>>,
}

impl Capture {
    pub fn start(handler: impl FnMut(RawEvent, Origin) + Send + 'static) -> Result<Self> {
        Self::spawn(handler, false)
    }

    /// Also reports injected input, for tests that drive the local keyboard
    /// and mouse.
    pub fn start_including_injected(
        handler: impl FnMut(RawEvent, Origin) + Send + 'static,
    ) -> Result<Self> {
        Self::spawn(handler, true)
    }

    fn spawn(
        mut handler: impl FnMut(RawEvent, Origin) + Send + 'static,
        include_injected: bool,
    ) -> Result<Self> {
        let (conn, root) = connect()?;
        conn.xinput_xi_query_version(2, 3)
            .map_err(os)?
            .reply()
            .map_err(os)?;
        conn.xfixes_query_version(5, 0)
            .map_err(os)?
            .reply()
            .map_err(os)?;
        let injected_from = xtest_devices(&conn)?;
        let wake = conn.generate_id().map_err(os)?;
        conn.create_window(
            COPY_DEPTH_FROM_PARENT,
            wake,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new(),
        )
        .map_err(os)?;
        conn.xinput_xi_select_events(
            root,
            &[xinput::EventMask {
                deviceid: xinput::Device::ALL_MASTER.into(),
                mask: vec![
                    XIEventMask::RAW_MOTION
                        | XIEventMask::RAW_KEY_PRESS
                        | XIEventMask::RAW_KEY_RELEASE
                        | XIEventMask::RAW_BUTTON_PRESS
                        | XIEventMask::RAW_BUTTON_RELEASE,
                ],
            }],
        )
        .map_err(os)?;
        conn.flush().map_err(os)?;
        let park = primary_middle().unwrap_or((400, 300));
        let state = Arc::new(CaptureState {
            conn,
            root,
            wake,
            swallow: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            park: Mutex::new(park),
            middle: park,
            fresh_start: AtomicBool::new(true),
            parked: AtomicBool::new(false),
            cursor_hidden: AtomicBool::new(false),
        });
        let thread_state = Arc::clone(&state);
        let thread = std::thread::Builder::new()
            .name("deskmesh-capture".into())
            .spawn(move || {
                let origin_of = |source: u16| {
                    if !injected_from.contains(&source) {
                        Some(Origin::Device)
                    } else if include_injected {
                        Some(Origin::DeskMesh)
                    } else {
                        None
                    }
                };
                read_events(&thread_state, &origin_of, &mut handler);
            })
            .map_err(|e| os(format!("could not start the capture thread: {e}")))?;
        Ok(Self {
            state,
            thread: Some(thread),
        })
    }

    /// While on, this computer's own input reaches nothing but DeskMesh, and
    /// the pointer is hidden. Returns false if input couldn't be held back, as
    /// when an open menu already has it.
    pub fn set_swallow(&self, on: bool) -> bool {
        let state = &self.state;
        if state.swallow.load(Ordering::SeqCst) == on {
            return true;
        }
        let conn = &state.conn;
        if on {
            if !grab_input(state) {
                let _ = conn.ungrab_pointer(Time::CURRENT_TIME);
                let _ = conn.ungrab_keyboard(Time::CURRENT_TIME);
                let _ = conn.flush();
                return false;
            }
            // Hidden first, so it isn't seen jumping to the middle on its way.
            state.swallow.store(true, Ordering::SeqCst);
            self.update_cursor();
            let _ = conn.flush();
            let park = state.middle;
            *state.park.lock().unwrap_or_else(PoisonError::into_inner) = park;
            let _ = conn.warp_pointer(x11rb::NONE, state.root, 0, 0, 0, 0, park.0, park.1);
        } else {
            let _ = conn.ungrab_pointer(Time::CURRENT_TIME);
            let _ = conn.ungrab_keyboard(Time::CURRENT_TIME);
            state.swallow.store(false, Ordering::SeqCst);
            self.update_cursor();
        }
        state.fresh_start.store(true, Ordering::SeqCst);
        let _ = conn.flush();
        true
    }

    /// Puts the hidden pointer where it will be shown next. Shown first and
    /// moved after, it would be seen where it was for a moment and then jump.
    pub fn land_at(&self, x: f64, y: f64) {
        let state = &self.state;
        let at = (x.round() as i16, y.round() as i16);
        // The place it waits moves with it, or arriving there would be read as
        // the mouse moving and it would be sent back to the middle.
        *state.park.lock().unwrap_or_else(PoisonError::into_inner) = at;
        let _ = state
            .conn
            .warp_pointer(x11rb::NONE, state.root, 0, 0, 0, 0, at.0, at.1);
        let _ = state.conn.flush();
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.set_swallow(false);
        let state = &self.state;
        state.stop.store(true, Ordering::SeqCst);
        let wake_up = ClientMessageEvent::new(32, state.wake, xproto::AtomEnum::ANY, [0u32; 5]);
        let _ = state
            .conn
            .send_event(false, state.wake, EventMask::NO_EVENT, wake_up);
        let _ = state.conn.flush();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Another program, such as an open menu, may hold a grab for a moment.
fn grab_input(state: &CaptureState) -> bool {
    let conn = &state.conn;
    for _ in 0..10 {
        let keyboard = conn
            .grab_keyboard(
                false,
                state.root,
                Time::CURRENT_TIME,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            )
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .is_some_and(|reply| reply.status == GrabStatus::SUCCESS);
        let pointer = conn
            .grab_pointer(
                false,
                state.root,
                EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
                x11rb::NONE,
                x11rb::NONE,
                Time::CURRENT_TIME,
            )
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .is_some_and(|reply| reply.status == GrabStatus::SUCCESS);
        if keyboard && pointer {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    false
}

impl Capture {
    /// Keeps the pointer hidden while nothing is blocked, for when it has moved
    /// on to another computer.
    pub fn set_pointer_hidden(&self, on: bool) {
        self.state.parked.store(on, Ordering::SeqCst);
        self.update_cursor();
        let _ = self.state.conn.flush();
    }

    fn update_cursor(&self) {
        let state = &self.state;
        let hide = state.swallow.load(Ordering::SeqCst) || state.parked.load(Ordering::SeqCst);
        if state.cursor_hidden.swap(hide, Ordering::SeqCst) == hide {
            return;
        }
        let _ = if hide {
            state.conn.xfixes_hide_cursor(state.root)
        } else {
            state.conn.xfixes_show_cursor(state.root)
        };
    }
}

/// The virtual devices that injected input comes from.
fn xtest_devices(conn: &RustConnection) -> Result<HashSet<u16>> {
    let devices = conn
        .xinput_xi_query_device(xinput::Device::ALL)
        .map_err(os)?
        .reply()
        .map_err(os)?;
    Ok(devices
        .infos
        .iter()
        .filter(|device| String::from_utf8_lossy(&device.name).contains("XTEST"))
        .map(|device| device.deviceid)
        .collect())
}

fn primary_middle() -> Option<(i16, i16)> {
    let all = screens().ok()?;
    let screen = all.iter().find(|s| s.primary).or(all.first())?;
    Some((
        (screen.x + screen.width / 2.0) as i16,
        (screen.y + screen.height / 2.0) as i16,
    ))
}

/// The first two axes of a raw movement, before any acceleration.
fn raw_movement(event: &xinput::RawMotionEvent) -> (f64, f64) {
    let mut values = event.axisvalues_raw.iter();
    let mut next = |axis: u32| {
        let is_set = event
            .valuator_mask
            .first()
            .is_some_and(|m| m & (1 << axis) != 0);
        is_set.then(|| values.next()).flatten().map_or(0.0, |v| {
            f64::from(v.integral) + f64::from(v.frac) / 4_294_967_296.0
        })
    };
    let dx = next(0);
    let dy = next(1);
    (dx, dy)
}

fn read_events(
    state: &CaptureState,
    origin_of: &dyn Fn(u16) -> Option<Origin>,
    handler: &mut (impl FnMut(RawEvent, Origin) + Send + 'static),
) {
    let mut last = (0.0_f64, 0.0_f64);
    while let Ok(event) = state.conn.wait_for_event() {
        if state.stop.load(Ordering::SeqCst) {
            return;
        }
        let swallowing = state.swallow.load(Ordering::SeqCst);
        match event {
            // While input is grabbed, the grab's own events are used instead.
            // Raw events may not arrive then, and only these keys repeat.
            Event::XinputRawMotion(event) if !swallowing => {
                let Some(origin) = origin_of(event.sourceid) else {
                    // The next real movement is measured from where this left
                    // the pointer.
                    state.fresh_start.store(true, Ordering::SeqCst);
                    continue;
                };
                let Some(moved) = pointer_motion(state, &event, &mut last) else {
                    continue;
                };
                handler(moved, origin);
            }
            Event::MotionNotify(event) if swallowing => {
                if let Some(moved) = parked_motion(state, event.root_x, event.root_y) {
                    handler(moved, Origin::Device);
                }
            }
            Event::ButtonPress(event) if swallowing => {
                button_event(event.detail.into(), true, Origin::Device, handler);
            }
            Event::ButtonRelease(event) if swallowing => {
                button_event(event.detail.into(), false, Origin::Device, handler);
            }
            Event::XinputRawButtonPress(event) if !swallowing => {
                if let Some(origin) = origin_of(event.sourceid) {
                    button_event(event.detail, true, origin, handler);
                }
            }
            Event::XinputRawButtonRelease(event) if !swallowing => {
                if let Some(origin) = origin_of(event.sourceid) {
                    button_event(event.detail, false, origin, handler);
                }
            }
            Event::XinputRawKeyPress(event) if !swallowing => {
                if let Some(origin) = origin_of(event.sourceid) {
                    let event = RawEvent::Key {
                        code: event.detail,
                        pressed: true,
                    };
                    handler(event, origin);
                }
            }
            Event::XinputRawKeyRelease(event) if !swallowing => {
                if let Some(origin) = origin_of(event.sourceid) {
                    let event = RawEvent::Key {
                        code: event.detail,
                        pressed: false,
                    };
                    handler(event, origin);
                }
            }
            Event::KeyPress(event) if swallowing => {
                let code = u32::from(event.detail);
                handler(
                    RawEvent::Key {
                        code,
                        pressed: true,
                    },
                    Origin::Device,
                );
            }
            Event::KeyRelease(event) if swallowing => {
                let code = u32::from(event.detail);
                handler(
                    RawEvent::Key {
                        code,
                        pressed: false,
                    },
                    Origin::Device,
                );
            }
            _ => {}
        }
    }
}

/// Movement while the pointer waits at the parked spot. Moving it back there
/// reports one more event, which has no distance and so is ignored.
fn parked_motion(state: &CaptureState, root_x: i16, root_y: i16) -> Option<RawEvent> {
    let park = *state.park.lock().unwrap_or_else(PoisonError::into_inner);
    let (x, y) = (f64::from(root_x), f64::from(root_y));
    let (dx, dy) = (x - f64::from(park.0), y - f64::from(park.1));
    if dx == 0.0 && dy == 0.0 {
        return None;
    }
    let _ = state
        .conn
        .warp_pointer(x11rb::NONE, state.root, 0, 0, 0, 0, park.0, park.1);
    let _ = state.conn.flush();
    Some(RawEvent::Motion { x, y, dx, dy })
}

fn pointer_motion(
    state: &CaptureState,
    event: &xinput::RawMotionEvent,
    last: &mut (f64, f64),
) -> Option<RawEvent> {
    let pointer = state.conn.query_pointer(state.root).ok()?.reply().ok()?;
    let (x, y) = (f64::from(pointer.root_x), f64::from(pointer.root_y));
    if state.fresh_start.swap(false, Ordering::SeqCst) {
        *last = (x, y);
    }
    let (mut dx, mut dy) = (x - last.0, y - last.1);
    *last = (x, y);
    // Pushing against a screen edge moves nothing, but it still has to count,
    // or the pointer could never cross from there.
    let raw = raw_movement(event);
    if dx == 0.0 {
        dx = raw.0.signum() * f64::from(u8::from(raw.0 != 0.0));
    }
    if dy == 0.0 {
        dy = raw.1.signum() * f64::from(u8::from(raw.1 != 0.0));
    }
    (dx != 0.0 || dy != 0.0).then_some(RawEvent::Motion { x, y, dx, dy })
}

fn button_event(
    detail: u32,
    pressed: bool,
    origin: Origin,
    handler: &mut (impl FnMut(RawEvent, Origin) + Send + 'static),
) {
    let button = match detail {
        1 => MouseButton::Left,
        2 => MouseButton::Middle,
        3 => MouseButton::Right,
        8 => MouseButton::Back,
        9 => MouseButton::Forward,
        // X11 reports wheel notches as button presses.
        4..=7 if pressed => {
            let (dx, dy) = match detail {
                4 => (0.0, 1.0),
                5 => (0.0, -1.0),
                6 => (-1.0, 0.0),
                _ => (1.0, 0.0),
            };
            handler(RawEvent::Scroll { dx, dy }, origin);
            return;
        }
        _ => return,
    };
    handler(
        RawEvent::Button {
            button,
            pressed,
            clicks: 1,
        },
        origin,
    );
}

// -------------------------------------------------------------- injection

pub struct Injector {
    conn: RustConnection,
    root: xproto::Window,
    buttons: HashSet<u8>,
    keys: HashSet<u8>,
    scroll_left_over: (f64, f64),
}

impl Injector {
    pub fn new() -> Result<Self> {
        let (conn, root) = connect()?;
        conn.xtest_get_version(2, 2)
            .map_err(os)?
            .reply()
            .map_err(os)?;
        Ok(Self {
            conn,
            root,
            buttons: HashSet::new(),
            keys: HashSet::new(),
            scroll_left_over: (0.0, 0.0),
        })
    }

    /// X11 can't mark injected input, so this is the same as [`Injector::new`].
    pub fn for_tests() -> Result<Self> {
        Self::new()
    }

    fn fake(&self, kind: u8, detail: u8, x: i16, y: i16) -> Result<()> {
        self.conn
            .xtest_fake_input(kind, detail, 0, self.root, x, y, 0)
            .map_err(os)?;
        self.conn.flush().map_err(os)
    }

    pub fn move_to(&mut self, x: f64, y: f64) -> Result<()> {
        self.fake(
            xproto::MOTION_NOTIFY_EVENT,
            0,
            x.round() as i16,
            y.round() as i16,
        )
    }

    pub fn move_by(&mut self, dx: f64, dy: f64) -> Result<()> {
        let pointer = self
            .conn
            .query_pointer(self.root)
            .map_err(os)?
            .reply()
            .map_err(os)?;
        self.move_to(
            f64::from(pointer.root_x) + dx,
            f64::from(pointer.root_y) + dy,
        )
    }

    pub fn button(&mut self, button: MouseButton, pressed: bool) -> Result<()> {
        let number = match button {
            MouseButton::Left => 1,
            MouseButton::Middle => 2,
            MouseButton::Right => 3,
            MouseButton::Back => 8,
            MouseButton::Forward => 9,
        };
        if pressed {
            self.buttons.insert(number);
        } else {
            self.buttons.remove(&number);
        }
        self.press_or_release(number, pressed, true)
    }

    fn press_or_release(&self, detail: u8, pressed: bool, is_button: bool) -> Result<()> {
        let kind = match (is_button, pressed) {
            (true, true) => xproto::BUTTON_PRESS_EVENT,
            (true, false) => xproto::BUTTON_RELEASE_EVENT,
            (false, true) => xproto::KEY_PRESS_EVENT,
            (false, false) => xproto::KEY_RELEASE_EVENT,
        };
        self.fake(kind, detail, 0, 0)
    }

    /// X11 scrolls in whole notches, so part of one waits for the rest.
    pub fn scroll(&mut self, dx: f64, dy: f64) -> Result<()> {
        let notches = |lines: f64, left_over: &mut f64, positive: u8, negative: u8| {
            let exact = lines + *left_over;
            let whole = exact.trunc();
            *left_over = exact - whole;
            let button = if whole > 0.0 { positive } else { negative };
            for _ in 0..whole.abs() as u32 {
                self.press_or_release(button, true, true)?;
                self.press_or_release(button, false, true)?;
            }
            Ok::<(), PlatformError>(())
        };
        let (mut across, mut down) = self.scroll_left_over;
        notches(dy, &mut down, 4, 5)?;
        notches(dx, &mut across, 7, 6)?;
        self.scroll_left_over = (across, down);
        Ok(())
    }

    pub fn key(&mut self, code: u32, pressed: bool) -> Result<()> {
        let code = u8::try_from(code).map_err(|_| os(format!("invalid X11 key code {code}")))?;
        if pressed {
            // The X server repeats a held key by itself.
            if !self.keys.insert(code) {
                return Ok(());
            }
        } else {
            self.keys.remove(&code);
        }
        self.press_or_release(code, pressed, false)
    }

    /// Releases every key and button this injector is holding down.
    pub fn release_all(&mut self) {
        for code in self.keys.clone() {
            let _ = self.key(code.into(), false);
        }
        for number in std::mem::take(&mut self.buttons) {
            let _ = self.press_or_release(number, false, true);
        }
    }

    /// X11 apps count double clicks themselves.
    pub fn press_time(&mut self, _millis: u32) {}
}

impl Drop for Injector {
    fn drop(&mut self) {
        self.release_all();
    }
}
