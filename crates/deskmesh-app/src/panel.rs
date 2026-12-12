//! The small panel one click on the tray icon opens, beside the icon. It closes
//! when something else is clicked, like a menu.

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use slint::ComponentHandle;
use slint::winit_030::WinitWindowAccessor;

use crate::gui::TrayPanel;
use crate::tray::IconSpot;

/// How often to check whether the panel still has focus while it is open.
const FOCUS_CHECK: Duration = Duration::from_millis(120);
/// A click on the icon right after the panel closed is the click that closed
/// it, so it doesn't open the panel again.
const REOPEN_AFTER: Duration = Duration::from_millis(400);
/// Space between the icon and the panel, in logical pixels.
const GAP: f64 = 6.0;

pub struct Panel {
    window: TrayPanel,
    open: Rc<Cell<bool>>,
    closed_at: Rc<Cell<Option<Instant>>>,
    watch: slint::Timer,
}

impl Panel {
    pub fn new() -> Result<Self, slint::PlatformError> {
        let window = TrayPanel::new()?;
        window.set_rounded(cfg!(target_os = "macos"));
        Ok(Self {
            window,
            open: Rc::default(),
            closed_at: Rc::default(),
            watch: slint::Timer::default(),
        })
    }

    pub fn window(&self) -> &TrayPanel {
        &self.window
    }

    /// Opens the panel beside the icon, or closes it if it is open.
    pub fn toggle(&self, spot: IconSpot) {
        if self.open.get() {
            self.hide();
            return;
        }
        if self
            .closed_at
            .get()
            .is_some_and(|at| at.elapsed() < REOPEN_AFTER)
        {
            return;
        }
        self.show(spot);
    }

    pub fn hide(&self) {
        self.watch.stop();
        self.open.set(false);
        let _ = self.window.hide();
    }

    fn show(&self, spot: IconSpot) {
        if self.window.show().is_err() {
            return;
        }
        self.open.set(true);
        // Some desktops open a window taller than asked; this one fits its
        // content exactly.
        self.window.window().set_size(slint::LogicalSize::new(
            300.0,
            self.window.get_content_height(),
        ));
        place(&self.window, spot);
        #[cfg(target_os = "windows")]
        self.window.window().with_winit_window(|window| {
            use slint::winit_030::winit::platform::windows::{CornerPreference, WindowExtWindows};
            window.set_skip_taskbar(true);
            // Windows 11 rounds it like its own menus; older Windows ignores this.
            window.set_corner_preference(CornerPreference::Round);
        });
        deskmesh_platform::bring_to_front();
        self.window
            .window()
            .with_winit_window(|window| window.focus_window());

        // Closes once focus has gone elsewhere. A desktop that never gives it
        // focus leaves it open until the icon is clicked again.
        let weak = self.window.as_weak();
        let (open, closed_at) = (Rc::clone(&self.open), Rc::clone(&self.closed_at));
        let had_focus = Cell::new(false);
        self.watch
            .start(slint::TimerMode::Repeated, FOCUS_CHECK, move || {
                let Some(panel) = weak.upgrade() else { return };
                if !open.get() {
                    return;
                }
                let focused = panel
                    .window()
                    .with_winit_window(|window| window.has_focus())
                    .unwrap_or(true);
                if focused {
                    had_focus.set(true);
                } else if had_focus.get() {
                    open.set(false);
                    closed_at.set(Some(Instant::now()));
                    let _ = panel.hide();
                }
            });
    }
}

/// Puts the panel beside the icon: below it when the icon is at the top of the
/// screen, as in the macOS menu bar, and above it otherwise, as on the Windows
/// taskbar. Always inside the screen the icon is on.
fn place(panel: &TrayPanel, spot: IconSpot) {
    let window = panel.window();
    // Where the desktop doesn't say, the icon is taken to be at the top right
    // of the main screen, where Linux desktops put the tray.
    let spot = spot.or_else(|| {
        window
            .with_winit_window(|window| {
                window.primary_monitor().map(|m| {
                    let (at, size) = (m.position(), m.size());
                    let bar = 32.0 * m.scale_factor();
                    (
                        f64::from(at.x) + f64::from(size.width) - bar,
                        f64::from(at.y),
                        bar,
                        bar,
                    )
                })
            })
            .flatten()
    });
    let Some((x, y, width, height)) = spot else {
        return;
    };
    let size = window.size();
    let (panel_width, panel_height) = (f64::from(size.width), f64::from(size.height));
    let gap = GAP * f64::from(window.scale_factor());
    let screen = window
        .with_winit_window(|window| {
            window
                .available_monitors()
                .map(|m| {
                    let (at, size) = (m.position(), m.size());
                    (
                        f64::from(at.x),
                        f64::from(at.y),
                        f64::from(size.width),
                        f64::from(size.height),
                    )
                })
                .find(|(left, top, w, h)| {
                    (*left..left + w).contains(&x) && (*top..top + h).contains(&y)
                })
        })
        .flatten();
    let icon_low = screen.map_or(y > 300.0, |(_, top, _, h)| y > top + h / 2.0);
    let mut left = x + width / 2.0 - panel_width / 2.0;
    let mut top = if icon_low {
        y - panel_height - gap
    } else {
        y + height + gap
    };
    if let Some((screen_left, screen_top, w, h)) = screen {
        left = left.clamp(
            screen_left + gap,
            (screen_left + w - panel_width - gap).max(screen_left),
        );
        top = top.clamp(
            screen_top + gap,
            (screen_top + h - panel_height - gap).max(screen_top),
        );
    }
    window.set_position(slint::PhysicalPosition::new(left as i32, top as i32));
}
