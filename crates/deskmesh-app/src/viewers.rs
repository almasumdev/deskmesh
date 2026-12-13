//! The windows showing other computers' screens and windows, on the window
//! thread.
//!
//! They are only to look at. The pointer and keyboard over one stay with this
//! computer: keyboard and mouse sharing isn't told where the pictures are, and
//! the windows send nothing of what happens over them. The way to a watched
//! computer is over the edge of a screen, as always.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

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

/// The bar above the picture, in logical pixels, outside full screen.
const BAR: f32 = 40.0;
/// How wide a window opens, the narrowest it gets, and how much of the screen
/// it may take when it takes the picture's shape.
const OPEN_WIDTH: f32 = 1040.0;
const MIN_WIDTH: f32 = 480.0;
const MOST_OF_SCREEN: f32 = 0.8;

/// How often the open windows are looked after: while one follows the
/// pointer, and otherwise.
const TICK_BUSY: Duration = Duration::from_millis(16);
const TICK_IDLE: Duration = Duration::from_millis(100);
/// How long the hint shows when the first window of a run opens.
const HINT_FOR: Duration = Duration::from_secs(6);
/// How long the size shows after the user last resized a window.
const SIZE_NOTE_FOR: Duration = Duration::from_secs(1);
/// How long leaving full screen takes, animation included.
const LEFT_FULL_SCREEN: Duration = Duration::from_millis(900);
/// Resizes this soon after the window was sized here aren't the user's.
const OWN_RESIZE: Duration = Duration::from_millis(500);
/// Following moves the picture once the pointer is this close to an edge of
/// the part shown, as a share of that part.
const FOLLOW_MARGIN: f64 = 0.15;
/// Each look moves the picture this share of the rest of the way, so it
/// eases in rather than jumps.
const FOLLOW_EASE: f64 = 0.18;

struct Viewer {
    window: WatchWindow,
    peer: DeviceId,
    /// Which of the peer's screens or windows it shows.
    target: Target,
    /// What Auto quality is asking for now.
    auto_kbps: u32,
    /// The picture's size in pixels, once one came.
    picture: Option<(u32, u32)>,
    follow: Follow,
    hint_until: Option<Instant>,
    resized_at: Option<Instant>,
    own_resize_until: Instant,
    /// The window's size when full screen began, to go back to after.
    before_full_screen: Option<slint::PhysicalSize>,
}

/// Keeping the other computer's pointer in view while zoomed in.
#[derive(Default)]
struct Follow {
    /// Where the middle of the part shown is easing to, across and down.
    goal: (Option<f64>, Option<f64>),
    /// Set by a drag: following waits until the pointer moves from where it
    /// was then (or turns up, if it wasn't known).
    paused: Option<Option<(f64, f64)>>,
}

thread_local! {
    static WINDOWS: RefCell<HashMap<u32, Viewer>> = RefCell::new(HashMap::new());
    static TICK: slint::Timer = slint::Timer::default();
    static TICK_FAST: Cell<bool> = const { Cell::new(false) };
    /// Whether the first-open hint was shown in this run.
    static HINTED: Cell<bool> = const { Cell::new(false) };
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

/// The first Watch window open, for `watch-test viewer`.
pub fn first_window() -> Option<WatchWindow> {
    WINDOWS.with(|w| w.borrow().values().next().map(|v| v.window.clone_strong()))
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
}

/// Runs `f` on the viewer for `watch`, unless it's gone or busy.
fn with_viewer(watch: u32, f: impl FnOnce(&mut Viewer)) {
    WINDOWS.with(|w| {
        if let Ok(mut windows) = w.try_borrow_mut()
            && let Some(viewer) = windows.get_mut(&watch)
        {
            f(viewer);
        }
    });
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
            with_viewer(watch, |v| {
                hub.set_quality(watch, quality_of(&v.window, v.auto_kbps));
            });
        });
    }
    window.on_dragged(move || {
        with_viewer(watch, |v| {
            let window = &v.window;
            let pointer = window
                .get_pointer_known()
                .then(|| (window.get_pointer_x().into(), window.get_pointer_y().into()));
            v.follow = Follow {
                goal: (None, None),
                paused: Some(pointer),
            };
        });
    });
    window.on_zoom_changed(move || {
        with_viewer(watch, |v| v.follow.goal = (None, None));
        keep_ticking(true);
    });
    window.on_resized(move || {
        with_viewer(watch, |v| {
            let now = Instant::now();
            if now < v.own_resize_until || v.window.window().is_fullscreen() {
                return;
            }
            v.resized_at = Some(now);
            v.window.set_resizing(true);
        });
    });
    window.on_full_screen_changed(move || {
        with_viewer(watch, |v| {
            v.own_resize_until = Instant::now() + OWN_RESIZE;
            v.resized_at = None;
            v.window.set_resizing(false);
            if let Some(size) = v.picture {
                lock_shape(&v.window, size);
            }
            if v.window.window().is_fullscreen() {
                v.before_full_screen = Some(v.window.window().size());
            } else {
                // Coming back, the desktop fits the old size to the shape kept
                // during full screen, which shrinks the window. The old size
                // is put back once it has finished.
                slint::Timer::single_shot(LEFT_FULL_SCREEN, move || {
                    with_viewer(watch, |v| {
                        let w = v.window.window();
                        if w.is_fullscreen() {
                            return;
                        }
                        v.own_resize_until = Instant::now() + OWN_RESIZE;
                        if let Some(size) = v.before_full_screen.take()
                            && size != w.size()
                        {
                            w.set_size(size);
                        }
                        if let Some(picture) = v.picture {
                            lock_shape(&v.window, picture);
                        }
                    });
                });
            }
        });
    });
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
                target,
                auto_kbps: AUTO_START_KBPS,
                picture: None,
                follow: Follow::default(),
                hint_until: None,
                resized_at: None,
                own_resize_until: Instant::now() + OWN_RESIZE,
                before_full_screen: None,
            },
        );
    });
    keep_ticking(false);
    Ok(())
}

fn on_update(watch: u32, update: ViewerUpdate) {
    WINDOWS.with(|w| {
        let mut windows = w.borrow_mut();
        let Some(viewer) = windows.get_mut(&watch) else {
            return;
        };
        match update {
            ViewerUpdate::Picture(buffer) => {
                let size = (buffer.width(), buffer.height());
                viewer.window.set_picture(Image::from_rgb8(buffer));
                if viewer.picture != Some(size) {
                    let first = viewer.picture.is_none();
                    viewer.picture = Some(size);
                    viewer.window.set_shape_note(
                        shape_note(&viewer.window.get_computer(), viewer.target, size).into(),
                    );
                    if first && take_shape(&viewer.window, size) {
                        viewer.own_resize_until = Instant::now() + OWN_RESIZE;
                    }
                    lock_shape(&viewer.window, size);
                }
                let window = &viewer.window;
                if !window.get_has_picture() {
                    window.set_has_picture(true);
                    window.set_message("".into());
                    if !HINTED.replace(true) {
                        window.set_hint(true);
                        viewer.hint_until = Some(Instant::now() + HINT_FOR);
                    }
                }
            }
            ViewerUpdate::Stats {
                fps,
                kbps,
                round_trip,
            } => {
                let window = &viewer.window;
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
                viewer
                    .window
                    .set_message(format!("Watching ended. {reason}").into());
            }
        }
    });
}

/// Tells the system to keep the window in the picture's shape, with the bar
/// above it outside full screen.
fn lock_shape(window: &WatchWindow, (width, height): (u32, u32)) {
    let bar = if window.window().is_fullscreen() {
        0.0
    } else {
        BAR
    };
    crate::aspect::lock_aspect(window.window(), width, height, bar);
}

/// Gives the window the picture's shape at its width, when the first picture
/// comes. Whether it was resized.
fn take_shape(window: &WatchWindow, picture: (u32, u32)) -> bool {
    let w = window.window();
    if w.is_fullscreen() || w.is_maximized() || picture.0 == 0 || picture.1 == 0 {
        return false;
    }
    let now = w.size().to_logical(w.scale_factor());
    let screen = w
        .with_winit_window(|w| {
            w.current_monitor().map(|m| {
                let size = m.size().to_logical::<f32>(m.scale_factor());
                (size.width, size.height)
            })
        })
        .flatten();
    let (width, height) = shaped_size(now.width, picture, screen);
    w.set_size(slint::LogicalSize::new(width, height));
    true
}

/// The window size, in logical pixels, that gives the picture its own shape
/// at `width`, kept to most of the screen.
fn shaped_size(width: f32, (pw, ph): (u32, u32), screen: Option<(f32, f32)>) -> (f32, f32) {
    let aspect = ph as f32 / pw.max(1) as f32;
    let mut width = if width >= MIN_WIDTH {
        width
    } else {
        OPEN_WIDTH
    };
    if let Some((screen_width, screen_height)) = screen {
        width = width.min(screen_width * MOST_OF_SCREEN);
        let most_height = screen_height * MOST_OF_SCREEN;
        if width * aspect + BAR > most_height {
            width = (most_height - BAR) / aspect;
        }
    }
    let width = width.max(MIN_WIDTH).round();
    (width, (width * aspect + BAR).round())
}

/// A picture's shape as people name it, like "16:9", if it has a usual one.
fn shape_name((width, height): (u32, u32)) -> Option<String> {
    const USUAL: [(u32, u32); 8] = [
        (16, 9),
        (16, 10),
        (3, 2),
        (4, 3),
        (5, 4),
        (21, 9),
        (32, 9),
        (1, 1),
    ];
    if width == 0 || height == 0 {
        return None;
    }
    let ratio = f64::from(width) / f64::from(height);
    if let Some((a, b)) = USUAL
        .iter()
        .find(|(a, b)| (ratio * f64::from(*b) / f64::from(*a) - 1.0).abs() < 0.02)
    {
        return Some(format!("{a}:{b}"));
    }
    let gcd = {
        let (mut a, mut b) = (width, height);
        while b != 0 {
            (a, b) = (b, a % b);
        }
        a
    };
    let (a, b) = (width / gcd, height / gcd);
    (a <= 21 && b <= 21).then(|| format!("{a}:{b}"))
}

/// What the window says while it's resized: that it keeps the picture's shape.
fn shape_note(computer: &str, target: Target, size: (u32, u32)) -> String {
    let whose = match target {
        Target::Screen(_) => format!("{computer}'s"),
        Target::Window(_) => "the window's".to_string(),
    };
    match shape_name(size) {
        Some(shape) => format!("Keeps {whose} {shape} shape"),
        None => format!("Keeps {whose} shape"),
    }
}

/// Keeps the windows looked after: quickly while one is following the
/// pointer, now and then otherwise, and not at all once none are open.
fn keep_ticking(fast: bool) {
    TICK.with(|timer| {
        if !timer.running() || TICK_FAST.get() != fast {
            TICK_FAST.set(fast);
            let every = if fast { TICK_BUSY } else { TICK_IDLE };
            timer.start(slint::TimerMode::Repeated, every, tick);
        }
    });
}

fn tick() {
    let now = Instant::now();
    let (busy, open) = WINDOWS.with(|w| {
        let Ok(mut windows) = w.try_borrow_mut() else {
            return (true, true);
        };
        let busy = windows.iter_mut().fold(false, |busy, (watch, viewer)| {
            viewer.look_after(*watch, now) || busy
        });
        (busy, !windows.is_empty())
    });
    if open {
        keep_ticking(busy);
    } else {
        TICK.with(slint::Timer::stop);
    }
}

impl Viewer {
    /// Hides the hint and the size note when their time is up, and keeps the
    /// other computer's pointer in view while zoomed in. Whether it's still
    /// following, and wants looking after again soon.
    fn look_after(&mut self, watch: u32, now: Instant) -> bool {
        let window = &self.window;
        if self.hint_until.is_some_and(|until| now >= until) {
            self.hint_until = None;
            window.set_hint(false);
        }
        if self
            .resized_at
            .is_some_and(|at| now.duration_since(at) >= SIZE_NOTE_FOR)
        {
            self.resized_at = None;
            window.set_resizing(false);
        }
        let shown = (
            f64::from(window.get_visible_w()),
            f64::from(window.get_visible_h()),
        );
        let zoomed = window.get_zoom() != 0 && (shown.0 < 0.999 || shown.1 < 0.999);
        if !zoomed || !window.get_has_picture() {
            self.follow.goal = (None, None);
            return false;
        }
        let pointer = hub().and_then(|hub| hub.pointer(watch));
        window.set_pointer_known(pointer.is_some());
        if let Some((x, y)) = pointer {
            window.set_pointer_x(x as f32);
            window.set_pointer_y(y as f32);
        }
        if !window.get_follow() || window.get_dragging() {
            self.follow.goal = (None, None);
            return false;
        }
        let Some(pointer) = pointer else {
            return false;
        };
        if let Some(at) = self.follow.paused {
            let moved = at.is_none_or(|(x, y)| {
                (pointer.0 - x).abs() > 0.001 || (pointer.1 - y).abs() > 0.001
            });
            if !moved {
                return false;
            }
            self.follow.paused = None;
        }
        let middle = (
            f64::from(window.get_shown_cx()),
            f64::from(window.get_shown_cy()),
        );
        let (x, goal_x) = follow_step(middle.0, shown.0, pointer.0, self.follow.goal.0);
        let (y, goal_y) = follow_step(middle.1, shown.1, pointer.1, self.follow.goal.1);
        self.follow.goal = (goal_x, goal_y);
        if x != middle.0 {
            window.set_view_cx(x as f32);
        }
        if y != middle.1 {
            window.set_view_cy(y as f32);
        }
        true
    }
}

/// One step of following along one side: the new middle of the part shown,
/// and where it's still easing to. `shown` is how much of the picture shows
/// and `pointer` where the pointer is, all as fractions of the picture.
fn follow_step(middle: f64, shown: f64, pointer: f64, goal: Option<f64>) -> (f64, Option<f64>) {
    if shown >= 0.999 {
        return (middle, None);
    }
    let half = shown / 2.0;
    let margin = shown * FOLLOW_MARGIN;
    let near_edge = pointer < middle - half + margin || pointer > middle + half - margin;
    let goal = if near_edge { Some(pointer) } else { goal };
    let Some(goal) = goal.map(|g| g.clamp(half, 1.0 - half)) else {
        return (middle, None);
    };
    let next = middle + (goal - middle) * FOLLOW_EASE;
    if (goal - next).abs() < 0.0005 {
        (goal, None)
    } else {
        (next, Some(goal))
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

    #[test]
    fn following_waits_until_the_pointer_nears_an_edge_then_eases() {
        // A quarter of the picture shows, around its middle.
        assert_eq!(follow_step(0.5, 0.25, 0.5, None), (0.5, None));
        assert_eq!(follow_step(0.5, 0.25, 0.42, None), (0.5, None));
        // Close to the right edge of the part shown: it moves part of the way.
        let (next, goal) = follow_step(0.5, 0.25, 0.61, None);
        assert_eq!(goal, Some(0.61));
        assert!(next > 0.5 && next < 0.61, "{next}");
        // And keeps going once the pointer is back in view.
        let (later, goal) = follow_step(next, 0.25, 0.61, goal);
        assert!(later > next && goal.is_some());
        // Never past where the picture still fills the window.
        let (mut middle, mut goal) = (0.5, None);
        for _ in 0..200 {
            (middle, goal) = follow_step(middle, 0.25, 1.0, goal);
        }
        assert_eq!((middle, goal), (0.875, None));
        // With the whole picture in view there's nothing to follow.
        assert_eq!(follow_step(0.5, 1.0, 0.99, None), (0.5, None));
    }

    #[test]
    fn shapes_have_their_usual_names() {
        assert_eq!(shape_name((1920, 1080)).as_deref(), Some("16:9"));
        assert_eq!(shape_name((1366, 768)).as_deref(), Some("16:9"));
        assert_eq!(shape_name((2560, 1600)).as_deref(), Some("16:10"));
        assert_eq!(shape_name((3000, 2000)).as_deref(), Some("3:2"));
        assert_eq!(shape_name((2560, 1080)).as_deref(), Some("21:9"));
        assert_eq!(shape_name((700, 500)).as_deref(), Some("7:5"));
        assert_eq!(shape_name((913, 427)), None);
        assert_eq!(
            shape_note("Office PC", Target::Screen(0), (1920, 1080)),
            "Keeps Office PC's 16:9 shape"
        );
        assert_eq!(
            shape_note("Office PC", Target::Window(7), (913, 427)),
            "Keeps the window's shape"
        );
    }

    #[test]
    fn a_window_takes_the_pictures_shape_within_most_of_the_screen() {
        assert_eq!(shaped_size(1040.0, (1920, 1080), None), (1040.0, 625.0));
        assert_eq!(
            shaped_size(1040.0, (1920, 1080), Some((1280.0, 800.0))),
            (1024.0, 616.0)
        );
        // A square picture is held to most of the screen's height.
        assert_eq!(
            shaped_size(1040.0, (1200, 1200), Some((1920.0, 1080.0))),
            (824.0, 864.0)
        );
        // But the window never gets narrower than it can.
        assert_eq!(
            shaped_size(1040.0, (600, 1200), Some((1920.0, 1080.0))),
            (480.0, 1000.0)
        );
    }
}
