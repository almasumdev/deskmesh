//! App settings kept in `settings.toml` in the config folder.

use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// The pointer crosses at once. It only stays at an edge while a button is held,
/// and a pause can be chosen in Settings.
pub const DEFAULT_EDGE_DELAY_MS: u32 = 0;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Settings {
    /// Name shown on other computers. Defaults to the computer's host name.
    pub name: Option<String>,
    /// The first-run setup has been completed or skipped.
    #[serde(default)]
    pub setup_done: bool,
    /// Clipboard sync was turned off.
    #[serde(default)]
    pub clipboard_off: bool,
    /// Largest copied item to send, in MB. Unset means the default.
    #[serde(default)]
    pub clipboard_max_mb: Option<u32>,
    /// Ctrl acts as Cmd/Windows on the other system, and the other way round.
    #[serde(default)]
    pub swap_ctrl_cmd: bool,
    /// How far the pointer moves on other computers, in percent of the same
    /// distance as here. Unset means 100.
    #[serde(default)]
    pub pointer_speed_percent: Option<u32>,
    /// How long the pointer must push against an edge before it crosses, in
    /// milliseconds. Unset means the default.
    #[serde(default)]
    pub edge_delay_ms: Option<u32>,
    /// Scroll the other way on other computers.
    #[serde(default)]
    pub reverse_scroll: bool,
    /// Don't ask GitHub once a day whether a newer version is out.
    #[serde(default)]
    pub no_update_check: bool,
    /// The version being installed, to tell how it went at the next start.
    #[serde(default)]
    pub updating_to: Option<String>,
}

impl Settings {
    pub fn pointer_speed(&self) -> f64 {
        f64::from(self.pointer_speed_percent.unwrap_or(100)) / 100.0
    }

    pub fn edge_delay(&self) -> Duration {
        Duration::from_millis(u64::from(
            self.edge_delay_ms.unwrap_or(DEFAULT_EDGE_DELAY_MS),
        ))
    }

    fn path() -> PathBuf {
        deskmesh_net::config_dir().join("settings.toml")
    }

    /// Missing or damaged settings fall back to the defaults.
    pub fn load() -> Self {
        std::fs::read_to_string(Self::path())
            .ok()
            .and_then(|text| toml::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> Result<(), String> {
        let text = toml::to_string_pretty(self).map_err(|e| e.to_string())?;
        let path = Self::path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, text)
            .and_then(|()| std::fs::rename(&tmp, &path))
            .map_err(|e| e.to_string())
    }
}
