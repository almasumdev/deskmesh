//! The windows showing other computers' screens and windows, on the window
//! thread.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use deskmesh_core::{Rect, Shown, ViewArea};
use deskmesh_net::{DeviceId, Node};
use deskmesh_proto::{Screen, WatchQuality};
use slint::winit_030::WinitWindowAccessor;
use slint::{CloseRequestResponse, ComponentHandle, Image};

use crate::gui::WatchWindow;
use crate::watch::{Target, ViewerUpdate, WatchHub};

static HUB: OnceLock<Arc<WatchHub>> = OnceLock::new();

/// What Auto aims for first, and the range it moves in.
const AUTO_START_KBPS: u32 = 6000;
const AUTO_KBPS: (u32, u32) = (1500, 10_000);

/// How often the pictures' places are checked. A window can be moved or
/// resized at any time, and the pointer has to go into the picture where it is.
const VIEWS_CHECK: Duration = Duration::from_millis(100);

struct Viewer {
    window: WatchWindow,
    peer: DeviceId,
    /// Which of the peer's screens or windows it shows.
    target: Target,
    /// What Auto quality is asking for now.
    auto_kbps: u32,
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
    window.on_view_only_changed(tell_sharing);
    window.on_places_changed(tell_sharing);
    {
        let hub = Arc::clone(hub);
        window.window().on_close_requested(move || {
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
