//! Linux backends. X11 sessions and Wayland sessions work very differently, so
//! each has its own module, and this one picks the right one at run time.

mod wayland;
mod x11;

use deskmesh_proto::Edge;

use crate::{MouseButton, Obstacle, Origin, Permissions, RawEvent, Result, ScreenInfo};

/// Wayland sessions also answer on an X11 connection for older apps, but that
/// can't read or send input for the whole desktop.
pub(crate) fn wayland_session() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
        || std::env::var("XDG_SESSION_TYPE").is_ok_and(|s| s.eq_ignore_ascii_case("wayland"))
}

pub fn screens() -> Result<Vec<ScreenInfo>> {
    if wayland_session() {
        wayland::screens()
    } else {
        x11::screens()
    }
}

/// Neither session type has a permission to grant here. The desktop's own
/// dialog comes up when sharing starts on Wayland. This reports whether input
/// can work at all.
pub fn permissions() -> Permissions {
    let available = if wayland_session() {
        wayland::available()
    } else {
        x11::available()
    };
    Permissions {
        accessibility: available,
        input_monitoring: available,
    }
}

pub fn request_permissions() {}

pub fn request_accessibility() {}

pub fn request_input_monitoring() {}

/// Whether local input is only reported at screen edges and while forwarding.
/// On Wayland, nothing is seen until the desktop hands input over at a barrier.
pub fn reports_only_edge_arrivals() -> bool {
    wayland_session()
}

pub fn input_obstacle() -> Option<Obstacle> {
    if !wayland_session() {
        return None;
    }
    if wayland::refused() {
        Some(Obstacle::DesktopRefused)
    } else if !wayland::can_send_input() {
        Some(Obstacle::NotReady)
    } else {
        None
    }
}

/// Whether the system has this key down. Wayland doesn't say.
pub fn key_is_down(code: u32) -> Option<bool> {
    if wayland_session() {
        None
    } else {
        x11::key_is_down(code)
    }
}

/// Whether the system has any mouse button down. Wayland doesn't say.
pub fn any_button_down() -> Option<bool> {
    if wayland_session() {
        None
    } else {
        x11::any_button_down()
    }
}

pub fn restore_cursor() {}

/// Linux only lets privileged programs put a thread ahead of others.
pub fn prioritize_this_thread() {}

pub fn deprioritize_this_thread() {}

pub fn memory_pressure() -> Option<&'static str> {
    None
}

pub fn stay_responsive() {}

/// Linux asks apps to quit with a signal before shutting down, which the app
/// handles.
pub fn on_session_end(_cleanup: impl Fn() + Send + Sync + 'static) {}

pub fn cursor_guard(_pid: u32) {}

pub fn hide_own_console() {}

pub fn pointer_position() -> Result<(f64, f64)> {
    if wayland_session() {
        wayland::pointer_position()
    } else {
        x11::pointer_position()
    }
}

pub fn pointer_now() -> Option<(f64, f64)> {
    if wayland_session() {
        None
    } else {
        x11::pointer_now()
    }
}

pub enum Capture {
    X11(x11::Capture),
    Wayland(wayland::Capture),
}

impl Capture {
    pub fn start(handler: impl FnMut(RawEvent, Origin) + Send + 'static) -> Result<Self> {
        if wayland_session() {
            wayland::Capture::start(handler).map(Self::Wayland)
        } else {
            x11::Capture::start(handler).map(Self::X11)
        }
    }

    /// Also reports injected input where the session allows it, for tests that
    /// drive the local keyboard and mouse.
    pub fn start_including_injected(
        handler: impl FnMut(RawEvent, Origin) + Send + 'static,
    ) -> Result<Self> {
        if wayland_session() {
            wayland::Capture::start(handler).map(Self::Wayland)
        } else {
            x11::Capture::start_including_injected(handler).map(Self::X11)
        }
    }

    /// Returns false if input couldn't be held back.
    pub fn set_swallow(&self, on: bool) -> bool {
        match self {
            Self::X11(capture) => capture.set_swallow(on),
            Self::Wayland(capture) => capture.set_swallow(on),
        }
    }

    /// X11 reports every key itself, so nothing kept here can go stale.
    pub fn forget_held(&self) {}

    /// Puts the hidden pointer where it will be shown next. On Wayland the
    /// desktop keeps the pointer where it was handed over.
    pub fn land_at(&self, x: f64, y: f64) {
        if let Self::X11(capture) = self {
            capture.land_at(x, y);
        }
    }

    /// Whether forwarded input stopped arriving, because the desktop took the
    /// keyboard and mouse back. Only Wayland can do that.
    pub fn input_lost(&self) -> bool {
        match self {
            Self::X11(_) => false,
            Self::Wayland(capture) => capture.input_lost(),
        }
    }

    /// Keeps the pointer hidden while nothing is blocked. Wayland gives programs
    /// no way to do this.
    pub fn set_pointer_hidden(&self, on: bool) {
        if let Self::X11(capture) = self {
            capture.set_pointer_hidden(on);
        }
    }

    /// The edges that lead to another computer. Wayland only hands over input
    /// when the pointer reaches one of these. X11 watches the pointer itself.
    pub fn set_edges(&self, edges: &[Edge]) {
        match self {
            Self::X11(_) => {}
            Self::Wayland(capture) => capture.set_edges(edges),
        }
    }
}

pub enum Injector {
    X11(Box<x11::Injector>),
    Wayland(wayland::Injector),
}

impl Injector {
    pub fn new() -> Result<Self> {
        if wayland_session() {
            wayland::Injector::new().map(Self::Wayland)
        } else {
            x11::Injector::new().map(|injector| Self::X11(Box::new(injector)))
        }
    }

    pub fn for_tests() -> Result<Self> {
        Self::new()
    }

    pub fn move_to(&mut self, x: f64, y: f64) -> Result<()> {
        match self {
            Self::X11(injector) => injector.move_to(x, y),
            Self::Wayland(injector) => injector.move_to(x, y),
        }
    }

    pub fn move_by(&mut self, dx: f64, dy: f64) -> Result<()> {
        match self {
            Self::X11(injector) => injector.move_by(dx, dy),
            Self::Wayland(injector) => injector.move_by(dx, dy),
        }
    }

    pub fn button(&mut self, button: MouseButton, pressed: bool) -> Result<()> {
        match self {
            Self::X11(injector) => injector.button(button, pressed),
            Self::Wayland(injector) => injector.button(button, pressed),
        }
    }

    pub fn scroll(&mut self, dx: f64, dy: f64) -> Result<()> {
        match self {
            Self::X11(injector) => injector.scroll(dx, dy),
            Self::Wayland(injector) => injector.scroll(dx, dy),
        }
    }

    pub fn key(&mut self, code: u32, pressed: bool) -> Result<()> {
        match self {
            Self::X11(injector) => injector.key(code, pressed),
            Self::Wayland(injector) => injector.key(code, pressed),
        }
    }

    pub fn release_all(&mut self) {
        match self {
            Self::X11(injector) => injector.release_all(),
            Self::Wayland(injector) => injector.release_all(),
        }
    }

    /// Linux apps count double clicks themselves.
    pub fn press_time(&mut self, _millis: u32) {}

    /// Nothing here needs getting ready.
    pub fn warm(&mut self) {}
}
