use std::path::PathBuf;

pub const APP_ID: &str = "io.github.diyaclanker.omacapture";

pub fn config_dir() -> PathBuf {
    dirs::config_dir().unwrap_or_else(|| PathBuf::from("~/.config")).join("omacapture")
}

pub fn config_file() -> PathBuf {
    config_dir().join("config.toml")
}

pub fn data_dir() -> PathBuf {
    dirs::data_dir().unwrap_or_else(|| PathBuf::from("~/.local/share")).join("omacapture")
}

pub fn history_db() -> PathBuf {
    data_dir().join("history.sqlite")
}

/// Directory holding editable annotation sessions (`*.omacapture.json`).
pub fn sessions_dir() -> PathBuf {
    data_dir().join("sessions")
}

/// Scratch captures (Quick Access without save, drag-to-app, MCP `save:false`).
/// Lives under the user's data dir, never a shared /tmp, and is created 0700.
pub fn temp_dir() -> PathBuf {
    data_dir().join("captures")
}

/// One-time move of the previous install's config, history, sessions, and
/// capture cache from the old program name.
pub fn migrate_from_old_name() {
    const OLD: &str = "omashot";
    let pairs =
        [(dirs::config_dir().unwrap_or_default().join(OLD), config_dir()), (dirs::data_dir().unwrap_or_default().join(OLD), data_dir())];
    for (old, new) in pairs {
        if old.is_dir() && !new.exists() {
            match std::fs::rename(&old, &new) {
                Ok(()) => tracing::info!("migrated {} -> {}", old.display(), new.display()),
                Err(e) => tracing::warn!("could not migrate {}: {e}", old.display()),
            }
        }
    }
}

pub fn ensure_dirs() {
    use std::os::unix::fs::DirBuilderExt;
    migrate_from_old_name();
    for d in [config_dir(), data_dir(), sessions_dir(), temp_dir()] {
        let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(d);
    }
}

/// Delete scratch captures older than `max_age_days` (0 keeps everything).
pub fn sweep_temp(max_age_days: u32) {
    if max_age_days == 0 {
        return;
    }
    let cutoff = std::time::SystemTime::now() - std::time::Duration::from_secs(max_age_days as u64 * 86_400);
    if let Ok(entries) = std::fs::read_dir(temp_dir()) {
        for e in entries.flatten() {
            if let Ok(meta) = e.metadata() {
                if meta.is_file() && meta.modified().map(|m| m < cutoff).unwrap_or(false) {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
    }
}

/// Open a file in the user's default app, without our renderer override.
pub fn open_external(path: impl AsRef<std::ffi::OsStr>) -> std::io::Result<std::process::Child> {
    std::process::Command::new("xdg-open").arg(path).env_remove("GSK_RENDERER").spawn()
}
