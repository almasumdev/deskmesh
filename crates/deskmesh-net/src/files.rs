//! Config folder location and crash-safe file writes.

use std::io::Write;
use std::path::{Path, PathBuf};

use crate::Result;

/// Where DeskMesh keeps its identity and paired devices. `DESKMESH_CONFIG_DIR`
/// overrides it (used by tests and for running two copies on one machine).
pub fn config_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("DESKMESH_CONFIG_DIR") {
        return dir.into();
    }
    let env = |name| std::env::var_os(name).map(PathBuf::from);
    if cfg!(windows) {
        if let Some(app_data) = env("APPDATA") {
            return app_data.join("DeskMesh");
        }
    } else if cfg!(target_os = "macos") {
        if let Some(home) = env("HOME") {
            return home.join("Library/Application Support/DeskMesh");
        }
    } else if let Some(config) =
        env("XDG_CONFIG_HOME").or_else(|| env("HOME").map(|h| h.join(".config")))
    {
        return config.join("deskmesh");
    }
    PathBuf::from("deskmesh-config")
}

/// Writes to a temporary file and renames it into place, so a crash never
/// leaves a half-written file.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    write_with(path, bytes, false)
}

/// Like [`write_atomic`], readable only by the current user where the OS
/// supports it.
pub fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    write_with(path, bytes, true)
}

fn write_with(path: &Path, bytes: &[u8], private: bool) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // A name of its own for each write, so two writing at once can't mix.
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = path
        .file_name()
        .map_or_else(Default::default, |n| n.to_os_string());
    let mut tmp_name = name;
    tmp_name.push(format!(".{}-{n}.tmp", std::process::id()));
    let tmp = path.with_file_name(tmp_name);
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        #[cfg(not(unix))]
        let _ = private;
        let mut file = options.open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}
