//! The windows showing other computers' screens, on the window thread.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use deskmesh_net::{DeviceId, Node};
use deskmesh_proto::{Screen, WatchQuality};
use slint::{CloseRequestResponse, ComponentHandle, Image};

use crate::gui::WatchWindow;
use crate::watch::{ViewerUpdate, WatchHub};

static HUB: OnceLock<Arc<WatchHub>> = OnceLock::new();

/// What Auto aims for first, and the range it moves in.
const AUTO_START_KBPS: u32 = 6000;
const AUTO_KBPS: (u32, u32) = (1500, 10_000);

struct Viewer {
    window: WatchWindow,
    peer: DeviceId,
    /// What Auto quality is asking for now.
    auto_kbps: u32,
}

thread_local! {
    static WINDOWS: RefCell<HashMap<u32, Viewer>> = RefCell::new(HashMap::new());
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

/// Brings forward the window showing `peer`'s main screen, or opens one.
pub fn watch_or_show(peer: DeviceId, name: &str, screens: &[Screen]) {
    let Some(hub) = hub() else { return };
    let open = WINDOWS.with(|w| {
        let windows = w.borrow();
        windows
            .iter()
            .find(|(watch, v)| v.peer == peer && hub.is_live(**watch))
            .map(|(_, v)| v.window.clone_strong())
    });
    if let Some(window) = open {
        let _ = window.show();
        deskmesh_platform::bring_to_front();
        return;
    }
    let screen = screens.iter().position(|s| s.primary).unwrap_or(0);
    let place = if screens.len() > 1 {
        format!("Screen {}", screen + 1)
    } else {
        "Main screen".to_string()
    };
    if let Err(e) = open_window(hub, peer, name, screen as u32, &place) {
        eprintln!("couldn't open the Watch window: {e}");
    }
}

fn open_window(
    hub: &Arc<WatchHub>,
    peer: DeviceId,
    name: &str,
    screen: u32,
    place: &str,
) -> Result<(), slint::PlatformError> {
    let window = WatchWindow::new()?;
    window.set_computer(name.into());
    window.set_place(place.into());
    window.set_message(format!("Connecting to {name}…").into());
    let watch = hub.watch(peer, screen, quality_of(&window, AUTO_START_KBPS));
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
    {
        let hub = Arc::clone(hub);
        window.window().on_close_requested(move || {
            hub.stop(watch);
            // Dropped once this callback has returned.
            let _ = slint::invoke_from_event_loop(move || {
                WINDOWS.with(|w| w.borrow_mut().remove(&watch));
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
}
