//! Path helpers ported from the Tauri app's `paths.rs`.
//!
//! The Tauri app resolves its on-disk data (`%APPDATA%/media-hub/hub.db`) and
//! its repo-relative resources (`vendor/`, `tools/`) from the repo root.
//! `default_db_path` keeps the GPUI app pointed at the same real hub.db; the
//! repo-relative helpers below locate bundled resources.
//!
//! Resolution order for the repo root (same as the Tauri app, adapted to the
//! new workspace layout where the manifest lives at `crates/core`):
//!   1. `GALAHUB_ROOT` env var, if it points at a directory with `vendor/`.
//!   2. Walk up from the running executable looking for `vendor/` + `tools/`.
//!   3. Compile-time fallback: walk up from `<CARGO_MANIFEST_DIR>` to the
//!      workspace root (the `Cargo.toml` containing `[workspace]`), else
//!      `<CARGO_MANIFEST_DIR>/..`.
//!
//! `vendor/` and `tools/` are not vendored into this repository yet (the
//! Tauri repo at `E:/MediaHub` still holds `vendor/mpv` and `tools/yt-dlp.exe`);
//! until they are copied in, callers get a path under the resolved root and
//! must check existence before launching anything.

use std::path::{Path, PathBuf};

/// Name of the per-user data directory (`%APPDATA%/media-hub`).
pub const APP_DIR: &str = "media-hub";
/// File name of the SQLite store.
pub const DB_FILE: &str = "hub.db";

/// The per-user application data directory (`<data>/media-hub`).
///
/// Windows keeps the Tauri app's `%APPDATA%/media-hub`. On Linux/Unix the
/// XDG base-dir spec applies: `$XDG_DATA_HOME/media-hub`, else
/// `$HOME/.local/share/media-hub`. `None` only when neither variable is set.
pub fn app_data_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let base = std::env::var("APPDATA").ok().filter(|s| !s.trim().is_empty())?;
        Some(PathBuf::from(base).join(APP_DIR))
    }
    #[cfg(not(windows))]
    {
        if let Ok(x) = std::env::var("XDG_DATA_HOME") {
            if !x.trim().is_empty() {
                return Some(PathBuf::from(x).join(APP_DIR));
            }
        }
        let home = std::env::var("HOME").ok().filter(|s| !s.trim().is_empty())?;
        Some(PathBuf::from(home).join(".local").join("share").join(APP_DIR))
    }
}

/// Default hub.db path: `GALAHUB_DB` if set, else `<app_data_dir>/hub.db`.
pub fn default_db_path() -> Result<PathBuf, String> {
    if let Ok(p) = std::env::var("GALAHUB_DB") {
        if !p.trim().is_empty() {
            return Ok(PathBuf::from(p));
        }
    }
    let dir = app_data_dir().ok_or_else(|| {
        if cfg!(windows) {
            "APPDATA environment variable is not set".to_string()
        } else {
            "neither XDG_DATA_HOME nor HOME is set".to_string()
        }
    })?;
    Ok(dir.join(DB_FILE))
}

/// Pure root resolution, separated from the environment so it is testable.
fn resolve_root(env_override: Option<&Path>, exe: Option<&Path>, manifest_dir: &Path) -> PathBuf {
    if let Some(p) = env_override {
        if p.join("vendor").is_dir() {
            return p.to_path_buf();
        }
    }
    if let Some(exe) = exe {
        for anc in exe.ancestors().skip(1).take(8) {
            if anc.join("vendor").is_dir() && anc.join("tools").is_dir() {
                return anc.to_path_buf();
            }
        }
    }
    for anc in manifest_dir.ancestors() {
        if let Ok(toml) = std::fs::read_to_string(anc.join("Cargo.toml")) {
            if toml.contains("[workspace]") {
                return anc.to_path_buf();
            }
        }
    }
    manifest_dir
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Locate the repository root (the directory that holds `vendor/` and `tools/`).
pub fn repo_root() -> PathBuf {
    let env = std::env::var_os("GALAHUB_ROOT").map(PathBuf::from);
    let exe = std::env::current_exe().ok();
    resolve_root(env.as_deref(), exe.as_deref(), Path::new(env!("CARGO_MANIFEST_DIR")))
}

/// `vendor/<name>` inside the repo.
pub fn vendor_dir(name: &str) -> PathBuf {
    repo_root().join("vendor").join(name)
}

/// Resolve an executable name on `PATH` to its full path.
pub fn which(name: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// The yt-dlp executable: the bundled `tools/yt-dlp.exe` on Windows; on
/// Linux/Unix a repo-local `tools/yt-dlp` if present, else `yt-dlp` on `PATH`,
/// else the conventional `/usr/bin/yt-dlp`.
pub fn ytdlp_bin() -> PathBuf {
    #[cfg(windows)]
    {
        repo_root().join("tools").join("yt-dlp.exe")
    }
    #[cfg(not(windows))]
    {
        let local = repo_root().join("tools").join("yt-dlp");
        if local.is_file() {
            return local;
        }
        which("yt-dlp").unwrap_or_else(|| PathBuf::from("/usr/bin/yt-dlp"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "galahub-paths-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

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

    #[test]
    fn env_override_used_only_when_it_has_vendor() {
        let root = temp_dir("env");
        std::fs::create_dir_all(root.join("vendor")).unwrap();
        let manifest = root.join("crates/core");
        assert_eq!(resolve_root(Some(&root), None, &manifest), root);

        let bare = temp_dir("bare");
        // Bare dir has no vendor/ → ignored, falls through to manifest walk.
        assert_ne!(resolve_root(Some(&bare), None, &manifest), bare);
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&bare);
    }

    #[test]
    fn exe_ancestor_walk_finds_vendor_and_tools() {
        let root = temp_dir("exe");
        std::fs::create_dir_all(root.join("vendor")).unwrap();
        std::fs::create_dir_all(root.join("tools")).unwrap();
        let exe = root.join("build/target/debug/galahub-gpui.exe");
        let other_manifest = temp_dir("other");
        assert_eq!(resolve_root(None, Some(&exe), &other_manifest), root);
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&other_manifest);
    }

    #[test]
    fn fallback_is_workspace_root() {
        let ws = temp_dir("ws");
        std::fs::write(ws.join("Cargo.toml"), "[workspace]\nmembers=[]\n").unwrap();
        let manifest = ws.join("crates/core");
        std::fs::create_dir_all(&manifest).unwrap();
        assert_eq!(resolve_root(None, None, &manifest), ws);
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[cfg(windows)]
    #[test]
    fn vendor_dir_and_ytdlp_bin_join_under_repo_root() {
        let root = repo_root();
        assert_eq!(vendor_dir("mpv"), root.join("vendor").join("mpv"));
        assert_eq!(ytdlp_bin(), root.join("tools").join("yt-dlp.exe"));
        assert!(ytdlp_bin().ends_with("yt-dlp.exe"));
    }

    #[cfg(not(windows))]
    #[test]
    fn ytdlp_bin_is_a_native_executable() {
        let p = ytdlp_bin();
        assert!(p.to_string_lossy().ends_with("yt-dlp"), "{}", p.display());
    }
}
