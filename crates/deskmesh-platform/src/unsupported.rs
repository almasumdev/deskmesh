use crate::{
    MouseButton, Obstacle, Origin, Permissions, PlatformError, RawEvent, Result, ScreenInfo,
};

pub fn screens() -> Result<Vec<ScreenInfo>> {
    Err(PlatformError::Unsupported)
}

pub fn permissions() -> Permissions {
    Permissions {
        accessibility: false,
        input_monitoring: false,
    }
}

pub fn request_permissions() {}

pub fn request_accessibility() {}

pub fn request_input_monitoring() {}

/// Whether local input is only reported at screen edges and while forwarding.
pub fn reports_only_edge_arrivals() -> bool {
    false
}

pub fn input_obstacle() -> Option<Obstacle> {
    None
}

pub fn restore_cursor() {}

pub fn stay_responsive() {}

pub fn on_session_end(_cleanup: impl Fn() + Send + Sync + 'static) {}

pub fn cursor_guard(_pid: u32) {}

pub fn hide_own_console() {}

pub fn pointer_position() -> Result<(f64, f64)> {
    Err(PlatformError::Unsupported)
}

pub fn pointer_now() -> Option<(f64, f64)> {
    None
}

pub struct Capture;

impl Capture {
    pub fn start(_handler: impl FnMut(RawEvent, Origin) + Send + 'static) -> Result<Self> {
        Err(PlatformError::Unsupported)
    }

    pub fn start_including_injected(
        _handler: impl FnMut(RawEvent, Origin) + Send + 'static,
    ) -> Result<Self> {
        Err(PlatformError::Unsupported)
    }

    pub fn set_swallow(&self, _on: bool) -> bool {
        true
    }

    pub fn set_pointer_hidden(&self, _on: bool) {}

    pub fn set_edges(&self, _edges: &[deskmesh_proto::Edge]) {}

    pub fn forget_held(&self) {}

    pub fn land_at(&self, _x: f64, _y: f64) {}

    pub fn input_lost(&self) -> bool {
        false
    }
}

pub fn key_is_down(_code: u32) -> Option<bool> {
    None
}

pub fn prioritize_this_thread() {}

pub fn deprioritize_this_thread() {}

pub fn memory_pressure() -> Option<&'static str> {
    None
}

pub fn any_button_down() -> Option<bool> {
    None
}

pub struct Injector;

impl Injector {
    pub fn new() -> Result<Self> {
        Err(PlatformError::Unsupported)
    }

    pub fn for_tests() -> Result<Self> {
        Err(PlatformError::Unsupported)
    }

    pub fn move_to(&mut self, _x: f64, _y: f64) -> Result<()> {
        Err(PlatformError::Unsupported)
    }

    pub fn move_by(&mut self, _dx: f64, _dy: f64) -> Result<()> {
        Err(PlatformError::Unsupported)
    }

    pub fn button(&mut self, _button: MouseButton, _pressed: bool) -> Result<()> {
        Err(PlatformError::Unsupported)
    }

    pub fn scroll(&mut self, _dx: f64, _dy: f64) -> Result<()> {
        Err(PlatformError::Unsupported)
    }

    pub fn key(&mut self, _code: u32, _pressed: bool) -> Result<()> {
        Err(PlatformError::Unsupported)
    }

    pub fn release_all(&mut self) {}

    pub fn press_time(&mut self, _millis: u32) {}

    pub fn warm(&mut self) {}
}
