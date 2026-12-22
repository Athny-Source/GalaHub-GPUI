//! Path helpers. The GPUI app resolves the same on-disk data the Tauri app
//! uses (`%APPDATA%/media-hub/hub.db`) so the rework can read a real library
//! from day one without migrating anything.
//!
//! `GALAHUB_DB` overrides the helper database path (tests, probes).

use std::path::PathBuf;

/// Name of the per-user data directory (`%APPDATA%/media-hub`).
pub const APP_DIR: &str = "media-hub";
/// File name of the SQLite store.
pub const DB_FILE: &str = "hub.db";

/// Default hub.db path: `GALAHUB_DB` if set, else `%APPDATA%/media-hub/hub.db`.
pub fn default_db_path() -> Result<PathBuf, String> {
    if let Ok(p) = std::env::var("GALAHUB_DB") {
        if !p.trim().is_empty() {
            return Ok(PathBuf::from(p));
        }
    }
    let appdata = std::env::var("APPDATA")
        .map_err(|_| "APPDATA environment variable is not set".to_string())?;
    Ok(PathBuf::from(appdata).join(APP_DIR).join(DB_FILE))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn db_file_name_is_stable() {
        assert_eq!(APP_DIR, "media-hub");
        assert_eq!(DB_FILE, "hub.db");
    }

    #[test]
    fn env_override_wins() {
        // SAFETY: single-threaded test process section; other tests do not read
        // GALAHUB_DB concurrently.
        unsafe { std::env::set_var("GALAHUB_DB", "C:/tmp/probe.db") };
        assert_eq!(default_db_path().unwrap(), PathBuf::from("C:/tmp/probe.db"));
        unsafe { std::env::remove_var("GALAHUB_DB") };
    }
}
