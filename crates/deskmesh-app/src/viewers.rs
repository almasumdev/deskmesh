//! The windows showing other computers' screens and windows, on the window
//! thread.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use deskmesh_core::{Os, Rect, Shown, ViewArea};
use deskmesh_net::{DeviceId, Node};
use deskmesh_proto::{Button, Screen, Session, WatchQuality};
use slint::winit_030::winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use slint::winit_030::winit::platform::scancode::PhysicalKeyExtScancode;
use slint::winit_030::{EventResult, WinitWindowAccessor};
use slint::{CloseRequestResponse, ComponentHandle, Image};

use crate::gui::WatchWindow;
use crate::view_input::{self, Frame, Options, Picture, WindowInput};
use crate::watch::{Target, ViewerUpdate, WatchHub};

static HUB: OnceLock<Arc<WatchHub>> = OnceLock::new();

/// What Auto aims for first, and the range it moves in.
const AUTO_START_KBPS: u32 = 6000;
const AUTO_KBPS: (u32, u32) = (1500, 10_000);

/// How often the pictures' places are checked. A window can be moved or
/// resized at any time, and the pointer has to go into the picture where it is.
const VIEWS_CHECK: Duration = Duration::from_millis(100);

/// Pointer positions from a window that sends input itself go out at most
/// this often, the same pace as sharing's movement.
const POINTER_PACE: Duration = Duration::from_millis(8);
/// Logical pixels of smooth scrolling that make one wheel notch, as Slint
/// counts them.
const PIXELS_PER_NOTCH: f64 = 60.0;

/// Watch windows send input themselves: see [`crate::view_input`].
static WINDOW_INPUT: AtomicBool = AtomicBool::new(false);
static SWAP_CTRL_CMD: AtomicBool = AtomicBool::new(false);
static REVERSE_SCROLL: AtomicBool = AtomicBool::new(false);

struct Viewer {
    window: WatchWindow,
    peer: DeviceId,
    /// Which of the peer's screens or windows it shows.
    target: Target,
    /// What Auto quality is asking for now.
    auto_kbps: u32,
    /// What the window sent itself and holds on the other computer.
    input: WindowInput,
    /// A pointer position waiting for its turn, and when the last one went.
    pending: Option<Session>,
    last_pointer: Instant,
    send_pending: slint::Timer,
}

/// Where keyboard and mouse sharing hears where the pictures are.
struct Sharing {
    tell: Box<dyn Fn(Vec<ViewArea>)>,
    /// What it was told last, so it is only told about changes.
    told: Vec<ViewArea>,
    _check: slint::Timer,
}

thread_local! {
    static WINDOWS: RefCell<HashMap<u32, Viewer>> = RefCell::new(HashMap::new());
    static SHARING: RefCell<Option<Sharing>> = const { RefCell::new(None) };
}

/// Starts Watch for this computer: being watched, and watching others.
pub fn start(node: Node, screens: Vec<Screen>) -> Arc<WatchHub> {
    let hub = WatchHub::new(
        node,
        screens,
        Arc::new(|watch, update| {
            let _ = slint::invoke_from_event_loop(move || on_update(watch, update));
        }),
    );
    let _ = HUB.set(Arc::clone(&hub));
    hub
}

pub fn hub() -> Option<&'static Arc<WatchHub>> {
    HUB.get()
}

/// Lets the pointer go into the pictures: keyboard and mouse sharing is told
/// where each one is, and hands control to the computer shown when the pointer
/// moves onto it. Call it on the window thread.
pub fn use_sharing(tell: impl Fn(Vec<ViewArea>) + 'static) {
    let check = slint::Timer::default();
    check.start(slint::TimerMode::Repeated, VIEWS_CHECK, tell_sharing);
    SHARING.with(|s| {
        *s.borrow_mut() = Some(Sharing {
            tell: Box::new(tell),
            told: Vec::new(),
            _check: check,
        });
    });
}

/// Tells sharing where the pictures are now, if that changed.
fn tell_sharing() {
    let mut views: Vec<ViewArea> = WINDOWS.with(|w| {
        w.borrow()
            .iter()
            .filter_map(|(watch, viewer)| view_area(*watch, viewer))
            .collect()
    });
    views.sort_by_key(|v| v.id);
    SHARING.with(|s| {
        if let Some(sharing) = s.borrow_mut().as_mut()
            && sharing.told != views
        {
            sharing.told = views.clone();
            (sharing.tell)(views);
        }
    });
}

/// Where a window's picture is on this computer's desktop, if the pointer
/// may go into it: there's a picture, view only is off, and the window shows.
/// A single window takes the pointer only from a version that knows how to
/// put it into that window.
fn view_area(watch: u32, viewer: &Viewer) -> Option<ViewArea> {
    // The window takes the pointer itself instead.
    if WINDOW_INPUT.load(Ordering::Relaxed) {
        return None;
    }
    let window = &viewer.window;
    let shown = window.window().is_visible() && !window.window().is_minimized();
    if window.get_view_only() || !window.get_has_picture() || !shown {
        return None;
    }
    let hub = hub()?;
    if !hub.is_live(watch) {
        return None;
    }
    let shows = match viewer.target {
        Target::Screen(screen) => Shown::Screen(screen),
        Target::Window(id) if hub.can_point_into_windows(&viewer.peer) => Shown::Window(id),
        Target::Window(_) => return None,
    };
    let (origin, system_scale, id) = window
        .window()
        .with_winit_window(|w| {
            let origin = w.inner_position().ok()?;
            Some((
                (f64::from(origin.x), f64::from(origin.y)),
                w.scale_factor(),
                window_id(w),
            ))
        })
        .flatten()?;
    let scale = f64::from(window.window().scale_factor());
    // A Mac's desktop is in points, which Slint's lengths are too; elsewhere
    // it is in physical pixels.
    let rect = |x: f32, y: f32, width: f32, height: f32| {
        let (x, y, width, height) = (
            f64::from(x),
            f64::from(y),
            f64::from(width),
            f64::from(height),
        );
        if cfg!(target_os = "macos") {
            let system_scale = system_scale.max(0.5);
            Rect {
                x: origin.0 / system_scale + x,
                y: origin.1 / system_scale + y,
                width,
                height,
            }
        } else {
            Rect {
                x: origin.0 + x * scale,
                y: origin.1 + y * scale,
                width: width * scale,
                height: height * scale,
            }
        }
    };
    let area = rect(
        window.get_area_x(),
        window.get_area_y(),
        window.get_area_width(),
        window.get_area_height(),
    );
    if area.width < 1.0 || area.height < 1.0 {
        return None;
    }
    Some(ViewArea {
        id: watch,
        peer: viewer.peer,
        shows,
        area,
        picture: rect(
            window.get_pic_x(),
            window.get_pic_y(),
            window.get_pic_width(),
            window.get_pic_height(),
        ),
        window: id,
    })
}

/// The id the system gives a window, as `deskmesh_platform::window_at` names
/// the window in front.
fn window_id(window: &slint::winit_030::winit::window::Window) -> Option<u64> {
    use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get() as usize as u64),
        #[cfg(target_os = "macos")]
        RawWindowHandle::AppKit(handle) => {
            deskmesh_platform::window_number(handle.ns_view.as_ptr())
        }
        _ => None,
    }
}

/// Whether a window shows `peer` now.
pub fn watching(peer: &DeviceId) -> bool {
    hub().is_some_and(|hub| hub.watching(peer))
}

fn quality_of(window: &WatchWindow, auto_kbps: u32) -> WatchQuality {
    let (max_width, max_height, kbps) = match window.get_quality() {
        1 => (2560, 1600, 12_000),
        2 => (1600, 1000, 4000),
        3 => (1280, 800, 3000),
        _ => (1920, 1200, auto_kbps),
    };
    WatchQuality {
        max_width,
        max_height,
        fps: window.get_fps().clamp(1, 60) as u8,
        kbps,
        show_pointer: window.get_show_pointer(),
    }
}

/// What a screen is called, on the Watch page and in its window: just "Main
/// screen" when there's one, otherwise numbered with the main one marked.
pub fn screen_label(screens: &[Screen], index: usize) -> String {
    match screens.get(index) {
        _ if screens.len() <= 1 => "Main screen".to_string(),
        Some(screen) if screen.primary => format!("Screen {}, main", index + 1),
        _ => format!("Screen {}", index + 1),
    }
}

/// The open window showing `target` on `peer`, or with no target any window
/// showing `peer`.
fn open_for(hub: &WatchHub, peer: DeviceId, target: Option<Target>) -> Option<WatchWindow> {
    WINDOWS.with(|w| {
        w.borrow()
            .iter()
            .find(|(watch, v)| {
                v.peer == peer && target.is_none_or(|t| v.target == t) && hub.is_live(**watch)
            })
            .map(|(_, v)| v.window.clone_strong())
    })
}

fn bring_forward(window: &WatchWindow) {
    let _ = window.show();
    deskmesh_platform::bring_to_front();
}

/// Brings forward the window showing `target` on `peer`, or opens one.
/// `place` names the target in the window, like "Screen 2" or a window title.
pub fn watch_or_show(peer: DeviceId, name: &str, target: Target, place: &str) {
    let Some(hub) = hub() else { return };
    if let Some(window) = open_for(hub, peer, Some(target)) {
        bring_forward(&window);
        return;
    }
    if let Err(e) = open_window(hub, peer, name, target, place) {
        eprintln!("couldn't open the Watch window: {e}");
    }
}

/// The tray panel's Watch button: brings forward whatever of `peer` is being
/// watched, or else opens its main screen.
pub fn watch_main_screen(peer: DeviceId, name: &str, screens: &[Screen]) {
    let Some(hub) = hub() else { return };
    if let Some(window) = open_for(hub, peer, None) {
        bring_forward(&window);
        return;
    }
    let screen = screens.iter().position(|s| s.primary).unwrap_or(0);
    watch_or_show(
        peer,
        name,
        Target::Screen(screen as u32),
        &screen_label(screens, screen),
    );
}

/// Stops watching `target` on `peer` and closes its window.
pub fn stop(peer: DeviceId, target: Target) {
    let Some(hub) = hub() else { return };
    let watches: Vec<u32> = WINDOWS.with(|w| {
        w.borrow()
            .iter()
            .filter(|(_, v)| v.peer == peer && v.target == target)
            .map(|(watch, _)| *watch)
            .collect()
    });
    for watch in watches {
        release_window_input(watch);
    }
    let closed: Vec<Viewer> = WINDOWS.with(|w| {
        let mut windows = w.borrow_mut();
        let watches: Vec<u32> = windows
            .iter()
            .filter(|(_, v)| v.peer == peer && v.target == target)
            .map(|(watch, _)| *watch)
            .collect();
        watches
            .into_iter()
            .filter_map(|watch| {
                hub.stop(watch);
                windows.remove(&watch)
            })
            .collect()
    });
    for viewer in closed {
        let _ = viewer.window.hide();
    }
    tell_sharing();
}

fn open_window(
    hub: &Arc<WatchHub>,
    peer: DeviceId,
    name: &str,
    target: Target,
    place: &str,
) -> Result<(), slint::PlatformError> {
    let window = WatchWindow::new()?;
    window.set_computer(name.into());
    window.set_place(place.into());
    window.set_message(format!("Connecting to {name}…").into());
    let watch = hub.watch(peer, target, quality_of(&window, AUTO_START_KBPS));
    {
        let hub = Arc::clone(hub);
        window.on_quality_changed(move || {
            WINDOWS.with(|w| {
                if let Some(v) = w.borrow().get(&watch) {
                    hub.set_quality(watch, quality_of(&v.window, v.auto_kbps));
                }
            });
        });
    }
    // Turning view only on, or opening a menu over the picture, has to keep
    // the pointer here at once, rather than at the next check.
    window.on_view_only_changed(move || {
        release_window_input(watch);
        tell_sharing();
    });
    window.on_places_changed(move || {
        release_window_input(watch);
        tell_sharing();
    });
    window
        .window()
        .on_winit_window_event(move |window, event| on_window_event(watch, window, event));
    {
        let hub = Arc::clone(hub);
        window.window().on_close_requested(move || {
            // Before it stops, while the other computer still hears this window.
            release_window_input(watch);
            hub.stop(watch);
            // Dropped once this callback has returned.
            let _ = slint::invoke_from_event_loop(move || {
                WINDOWS.with(|w| w.borrow_mut().remove(&watch));
                tell_sharing();
            });
            CloseRequestResponse::HideWindow
        });
    }
    window.show()?;
    deskmesh_platform::bring_to_front();
    WINDOWS.with(|w| {
        w.borrow_mut().insert(
            watch,
            Viewer {
                window,
                peer,
                target,
                auto_kbps: AUTO_START_KBPS,
                input: WindowInput::new(watch),
                pending: None,
                last_pointer: Instant::now(),
                send_pending: slint::Timer::default(),
            },
        );
    });
    Ok(())
}

fn on_update(watch: u32, update: ViewerUpdate) {
    WINDOWS.with(|w| {
        let mut windows = w.borrow_mut();
        let Some(viewer) = windows.get_mut(&watch) else {
            return;
        };
        let window = &viewer.window;
        match update {
            ViewerUpdate::Picture(buffer) => {
                window.set_picture(Image::from_rgb8(buffer));
                if !window.get_has_picture() {
                    window.set_has_picture(true);
                    window.set_message("".into());
                }
            }
            ViewerUpdate::Stats {
                fps,
                kbps,
                round_trip,
            } => {
                window.set_stat_delay(format!("{} ms", round_trip.as_millis().max(1)).into());
                window.set_stat_fps(format!("{fps:.0} fps").into());
                window.set_stat_rate(format!("{:.1} Mb/s", kbps as f32 / 1000.0).into());
                if window.get_quality() == 0
                    && let Some(kbps) = auto_step(viewer.auto_kbps, round_trip)
                {
                    viewer.auto_kbps = kbps;
                    if let Some(hub) = hub() {
                        hub.set_quality(watch, quality_of(window, kbps));
                    }
                }
            }
            ViewerUpdate::Ended(reason) => {
                window.set_message(format!("Watching ended. {reason}").into());
            }
        }
    });
}

/// Turns on Watch windows sending input themselves. Call it on the window
/// thread, before any window opens.
pub fn use_window_input(on: bool) {
    WINDOW_INPUT.store(on, Ordering::Relaxed);
}

/// Sharing's settings that apply to input sent from Watch windows too.
pub fn set_input_options(swap_ctrl_cmd: bool, reverse_scroll: bool) {
    SWAP_CTRL_CMD.store(swap_ctrl_cmd, Ordering::Relaxed);
    REVERSE_SCROLL.store(reverse_scroll, Ordering::Relaxed);
}

fn input_options() -> Options {
    Options {
        swap_ctrl_cmd: SWAP_CTRL_CMD.load(Ordering::Relaxed),
        reverse_scroll: REVERSE_SCROLL.load(Ordering::Relaxed),
    }
}

/// Where the watched screen is drawn in a window, and the part that takes
/// the pointer, in the window's logical pixels.
fn picture_of(window: &WatchWindow) -> Picture {
    let frame = |x: f32, y: f32, width: f32, height: f32| Frame {
        x: f64::from(x),
        y: f64::from(y),
        width: f64::from(width),
        height: f64::from(height),
    };
    Picture {
        drawn: frame(
            window.get_pic_x(),
            window.get_pic_y(),
            window.get_pic_width(),
            window.get_pic_height(),
        ),
        area: frame(
            window.get_area_x(),
            window.get_area_y(),
            window.get_area_width(),
            window.get_area_height(),
        ),
    }
}

/// Whether a window sends what happens over it to the computer it shows now:
/// a screen's picture, or a single window's from a version that can find
/// where that window is.
fn takes_input(watch: u32, viewer: &Viewer, hub: &WatchHub) -> bool {
    let window = &viewer.window;
    let target_ok = match viewer.target {
        Target::Screen(_) => true,
        Target::Window(_) => hub.can_point_into_windows(&viewer.peer),
    };
    target_ok
        && WINDOW_INPUT.load(Ordering::Relaxed)
        && !window.get_view_only()
        && !window.get_menu_open()
        && window.get_has_picture()
        && hub.is_live(watch)
        && hub.takes_view_input(watch)
}

fn to_button(button: MouseButton) -> Option<Button> {
    match button {
        MouseButton::Left => Some(Button::Left),
        MouseButton::Right => Some(Button::Right),
        MouseButton::Middle => Some(Button::Middle),
        MouseButton::Back => Some(Button::Back),
        MouseButton::Forward => Some(Button::Forward),
        MouseButton::Other(_) => None,
    }
}

/// Lets go of everything a window holds on the computer it shows.
fn release_window_input(watch: u32) {
    let out = WINDOWS.with(|w| {
        let Ok(mut windows) = w.try_borrow_mut() else {
            return Vec::new();
        };
        let Some(viewer) = windows.get_mut(&watch) else {
            return Vec::new();
        };
        viewer.pending = None;
        viewer.send_pending.stop();
        viewer.input.release_all()
    });
    send_all(out);
}

fn send_all(messages: Vec<Session>) {
    if let Some(hub) = hub() {
        for msg in messages {
            hub.send_view_input(msg);
        }
    }
}

/// Sends the pointer position that waited for its turn.
fn send_pending_pointer(watch: u32) {
    let out = WINDOWS.with(|w| {
        let Ok(mut windows) = w.try_borrow_mut() else {
            return None;
        };
        let viewer = windows.get_mut(&watch)?;
        let msg = viewer.pending.take()?;
        viewer.last_pointer = Instant::now();
        Some(msg)
    });
    send_all(out.into_iter().collect());
}

/// What the window system tells a Watch window, before Slint hears it. A
/// window that sends input itself passes what happens over its picture to the
/// computer shown. Keys it sends go no further here; everything else does.
fn on_window_event(watch: u32, window: &slint::Window, event: &WindowEvent) -> EventResult {
    if !WINDOW_INPUT.load(Ordering::Relaxed) {
        return EventResult::Propagate;
    }
    let Some(hub) = hub() else {
        return EventResult::Propagate;
    };
    let mut out = Vec::new();
    let mut taken = false;
    WINDOWS.with(|w| {
        let Ok(mut windows) = w.try_borrow_mut() else {
            return;
        };
        let Some(viewer) = windows.get_mut(&watch) else {
            return;
        };
        if !takes_input(watch, viewer, hub) {
            viewer.pending = None;
            if viewer.input.holds_anything() {
                out = viewer.input.release_all();
            }
            return;
        }
        let scale = f64::from(window.scale_factor()).max(0.1);
        match event {
            WindowEvent::CursorMoved { position, .. } => {
                let point = (position.x / scale, position.y / scale);
                let picture = picture_of(&viewer.window);
                let Some(msg) = viewer.input.pointer(&picture, point) else {
                    return;
                };
                let since = viewer.last_pointer.elapsed();
                if since >= POINTER_PACE {
                    viewer.pending = None;
                    viewer.last_pointer = Instant::now();
                    out.push(msg);
                } else {
                    viewer.pending = Some(msg);
                    if !viewer.send_pending.running() {
                        viewer.send_pending.start(
                            slint::TimerMode::SingleShot,
                            POINTER_PACE - since,
                            move || send_pending_pointer(watch),
                        );
                    }
                }
            }
            WindowEvent::CursorLeft { .. } => viewer.input.pointer_left(),
            WindowEvent::MouseInput { state, button, .. } => {
                // A click lands where the pointer went last.
                out.extend(viewer.pending.take());
                if let Some(button) = to_button(*button) {
                    out.extend(viewer.input.button(button, *state == ElementState::Pressed));
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                // The window system's positive x moves the content right, which
                // is scrolling left.
                let (dx, dy) = match *delta {
                    MouseScrollDelta::LineDelta(x, y) => (-f64::from(x), f64::from(y)),
                    MouseScrollDelta::PixelDelta(p) => (
                        -p.x / scale / PIXELS_PER_NOTCH,
                        p.y / scale / PIXELS_PER_NOTCH,
                    ),
                };
                out.extend(viewer.pending.take());
                out.extend(viewer.input.scroll(dx, dy, input_options()));
            }
            WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } => {
                let here = Os::from_name(deskmesh_platform::os_name());
                let usage = event
                    .physical_key
                    .to_scancode()
                    .and_then(|code| view_input::hid_from_scancode(here, code));
                if let Some(usage) = usage {
                    let there = hub.peer_os(watch);
                    let pressed = event.state == ElementState::Pressed;
                    out.extend(viewer.pending.take());
                    if let Some(msg) =
                        viewer
                            .input
                            .key(usage, pressed, (here, there), input_options())
                    {
                        out.push(msg);
                        taken = true;
                    }
                }
            }
            // Keys let go elsewhere would never be heard of here.
            WindowEvent::Focused(false) | WindowEvent::CloseRequested | WindowEvent::Destroyed => {
                viewer.pending = None;
                out = viewer.input.release_all();
            }
            _ => {}
        }
    });
    send_all(out);
    if taken {
        EventResult::PreventDefault
    } else {
        EventResult::Propagate
    }
}

/// Auto quality: gives way at once when the network slows, so the pointer's
/// packets stay quick, and takes back a little at a time when it's clear.
fn auto_step(kbps: u32, round_trip: Duration) -> Option<u32> {
    let next = if round_trip > Duration::from_millis(60) {
        kbps * 3 / 4
    } else if round_trip < Duration::from_millis(20) {
        kbps + kbps / 10
    } else {
        kbps
    }
    .clamp(AUTO_KBPS.0, AUTO_KBPS.1);
    (next.abs_diff(kbps) * 10 >= kbps).then_some(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_gives_way_fast_and_takes_back_slowly() {
        let ms = Duration::from_millis;
        assert_eq!(auto_step(6000, ms(80)), Some(4500));
        assert_eq!(auto_step(6000, ms(5)), Some(6600));
        assert_eq!(auto_step(6000, ms(30)), None);
        assert_eq!(auto_step(10_000, ms(5)), None);
        assert_eq!(auto_step(1500, ms(200)), None);
    }

    #[test]
    fn screens_are_named_main_or_by_number() {
        let screen = |primary| Screen {
            x: 0.0,
            y: 0.0,
            width: 1920.0,
            height: 1080.0,
            scale: 1.0,
            primary,
        };
        assert_eq!(screen_label(&[screen(true)], 0), "Main screen");
        let two = [screen(false), screen(true)];
        assert_eq!(screen_label(&two, 0), "Screen 1");
        assert_eq!(screen_label(&two, 1), "Screen 2, main");
    }
}
