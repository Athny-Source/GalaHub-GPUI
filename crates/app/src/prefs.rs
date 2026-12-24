//! GPUI-owned preference store — a small JSON key/value map at
//! `%APPDATA%/media-hub/gpui-prefs.json` (override with `GALAHUB_PREFS_PATH`).
//!
//! These are preferences the GPUI app owns outright (theme, download source
//! priority, per-source domain overrides, auto-domain timestamps). They live
//! **outside** hub.db, so writes here are never gated by `GALAHUB_ALLOW_WRITES`
//! — that env gate only guards editing the Tauri-owned `hub.db`.
//!
//! The in-memory map is behind an `Arc<Mutex<…>>` so a [`Prefs`] value is
//! `Send + Sync` and cheap to share; every mutation rewrites the whole file
//! atomically (temp file + rename) so a crash can never leave a half-written
//! file. Reads are tolerant: unknown keys are preserved and a corrupt file
//! loads as empty with an honest [`Prefs::load_error`] rather than panicking.

// Wave 1: this module's public surface is consumed by the shell in wave 2.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::settings::{self, SourcePriority};
use crate::theme::ThemeId;

/// Pref key holding the selected theme id (a [`ThemeId::id`] string).
pub const KEY_THEME: &str = "ui_theme";
/// Pref key holding the chosen download source priority — same value space as
/// [`settings::KEY_SOURCE_PRIORITY`] (`quality` / `fastest` / `nepu`).
pub const KEY_SOURCE_PRIORITY: &str = settings::KEY_SOURCE_PRIORITY;

/// `sources.<name>.domain` — a per-source domain override.
pub fn source_domain_key(name: &str) -> String {
    format!("sources.{name}.domain")
}
/// `sources.<name>.domain_checked_at` — when the override was last probed
/// (an auto-domain timestamp).
pub fn source_domain_checked_at_key(name: &str) -> String {
    format!("sources.{name}.domain_checked_at")
}

/// A tiny persisted key/value preference store.
#[derive(Debug, Clone)]
pub struct Prefs {
    /// `None` when no path could be resolved (no APPDATA and no override):
    /// reads still work from memory, writes return an honest error.
    path: Option<PathBuf>,
    map: Arc<Mutex<BTreeMap<String, String>>>,
    /// Set when the last load hit a read/parse error (never a panic).
    load_error: Option<String>,
}

impl Prefs {
    /// Path resolution: `GALAHUB_PREFS_PATH` wins, else
    /// `%APPDATA%/media-hub/gpui-prefs.json`.
    pub fn default_path() -> Result<PathBuf, String> {
        if let Ok(p) = std::env::var("GALAHUB_PREFS_PATH") {
            if !p.trim().is_empty() {
                return Ok(PathBuf::from(p));
            }
        }
        let appdata = std::env::var("APPDATA")
            .map_err(|_| "APPDATA environment variable is not set".to_string())?;
        Ok(PathBuf::from(appdata).join("media-hub").join("gpui-prefs.json"))
    }

    /// Load from the resolved default path. A missing file yields empty
    /// defaults; an unreadable/corrupt file yields empty defaults plus an
    /// honest [`load_error`](Self::load_error).
    pub fn load() -> Self {
        match Self::default_path() {
            Ok(p) => Self::load_from(&p),
            Err(e) => Prefs {
                path: None,
                map: Arc::new(Mutex::new(BTreeMap::new())),
                load_error: Some(format!("no GPUI prefs path: {e}")),
            },
        }
    }

    /// Load from an explicit path (tests, or wave 2 with a resolved path).
    pub fn load_from(path: &Path) -> Self {
        let (map, err) = match std::fs::read_to_string(path) {
            Ok(text) => match parse_tolerant(&text) {
                Ok(m) => (m, None),
                Err(e) => (BTreeMap::new(), Some(format!("parse {}: {e}", path.display()))),
            },
            Err(e) if e.kind() == ErrorKind::NotFound => (BTreeMap::new(), None),
            Err(e) => (BTreeMap::new(), Some(format!("read {}: {e}", path.display()))),
        };
        Prefs { path: Some(path.to_path_buf()), map: Arc::new(Mutex::new(map)), load_error: err }
    }

    /// An honest one-line error from the last load (or `None`).
    pub fn load_error(&self) -> Option<&str> {
        self.load_error.as_deref()
    }

    /// The resolved file path (or `None` when no path could be resolved).
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Read a value (cloned out of the lock).
    pub fn get(&self, key: &str) -> Option<String> {
        self.map.lock().unwrap().get(key).cloned()
    }

    /// Insert/overwrite a key and persist atomically. On a write failure the
    /// in-memory map is rolled back to its previous state and the error is
    /// returned.
    pub fn set(&mut self, key: &str, value: &str) -> Result<(), String> {
        let mut m = self.map.lock().unwrap();
        let prev = m.get(key).cloned();
        m.insert(key.to_string(), value.to_string());
        match self.write_atomic(&m) {
            Ok(()) => Ok(()),
            Err(e) => {
                match prev {
                    Some(v) => {
                        m.insert(key.to_string(), v);
                    }
                    None => {
                        m.remove(key);
                    }
                }
                Err(e)
            }
        }
    }

    /// Remove a key (persisting atomically). Succeeds even if the key was
    /// absent.
    pub fn delete(&mut self, key: &str) -> Result<(), String> {
        let mut m = self.map.lock().unwrap();
        let prev = m.remove(key);
        match self.write_atomic(&m) {
            Ok(()) => Ok(()),
            Err(e) => {
                if let Some(v) = prev {
                    m.insert(key.to_string(), v);
                }
                Err(e)
            }
        }
    }

    /// A snapshot of every stored key (unknown keys included).
    pub fn all(&self) -> BTreeMap<String, String> {
        self.map.lock().unwrap().clone()
    }

    /// Number of stored keys.
    pub fn len(&self) -> usize {
        self.map.lock().unwrap().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    // ── Typed helpers ────────────────────────────────────────────────────

    /// The stored theme id (defaults to Navy; unknown values fall back too).
    pub fn theme(&self) -> ThemeId {
        self.get(KEY_THEME).and_then(|v| ThemeId::from_id(&v)).unwrap_or(ThemeId::Navy)
    }

    pub fn set_theme(&mut self, id: ThemeId) -> Result<(), String> {
        self.set(KEY_THEME, id.id())
    }

    /// The stored source priority (defaults to `QualityFirst`).
    pub fn source_priority(&self) -> SourcePriority {
        self.get(KEY_SOURCE_PRIORITY)
            .and_then(|v| settings::parse_priority(&v))
            .unwrap_or(SourcePriority::QualityFirst)
    }

    pub fn set_source_priority(&mut self, p: SourcePriority) -> Result<(), String> {
        self.set(KEY_SOURCE_PRIORITY, p.key())
    }

    /// A per-source domain override.
    pub fn source_domain(&self, name: &str) -> Option<String> {
        self.get(&source_domain_key(name))
    }

    pub fn set_source_domain(&mut self, name: &str, domain: &str) -> Result<(), String> {
        self.set(&source_domain_key(name), domain)
    }

    /// When the override for `name` was last probed (auto-domain timestamp).
    pub fn source_domain_checked_at(&self, name: &str) -> Option<String> {
        self.get(&source_domain_checked_at_key(name))
    }

    pub fn set_source_domain_checked_at(&mut self, name: &str, ts: &str) -> Result<(), String> {
        self.set(&source_domain_checked_at_key(name), ts)
    }

    // ── Internals ────────────────────────────────────────────────────────

    fn write_atomic(&self, map: &BTreeMap<String, String>) -> Result<(), String> {
        let path = self.path.as_ref().ok_or_else(|| {
            "no GPUI prefs path resolved (set APPDATA or GALAHUB_PREFS_PATH)".to_string()
        })?;
        if let Some(dir) = path.parent() {
            if !dir.as_os_str().is_empty() {
                std::fs::create_dir_all(dir)
                    .map_err(|e| format!("create prefs dir {}: {e}", dir.display()))?;
            }
        }
        let json = serde_json::to_string_pretty(map)
            .map_err(|e| format!("serialize prefs: {e}"))?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, json)
            .map_err(|e| format!("write temp prefs {}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, path)
            .map_err(|e| format!("replace prefs {}: {e}", path.display()))?;
        Ok(())
    }
}

/// Tolerant JSON parse: accept an object of string/number/bool values; coerce
/// scalars to strings and skip anything else (arrays/objects/null). A
/// non-object top level is an error.
fn parse_tolerant(text: &str) -> Result<BTreeMap<String, String>, String> {
    if text.trim().is_empty() {
        return Ok(BTreeMap::new());
    }
    let v: serde_json::Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let obj = v.as_object().ok_or_else(|| "top-level JSON is not an object".to_string())?;
    let mut out = BTreeMap::new();
    for (k, val) in obj {
        match val {
            serde_json::Value::String(s) => {
                out.insert(k.clone(), s.clone());
            }
            serde_json::Value::Number(n) => {
                out.insert(k.clone(), n.to_string());
            }
            serde_json::Value::Bool(b) => {
                out.insert(k.clone(), if *b { "1".to_string() } else { "0".to_string() });
            }
            // Arrays / objects / null are not scalar prefs; keep the file
            // loadable and skip them.
            _ => {}
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "galahub-prefs-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("gpui-prefs.json")
    }

    #[test]
    fn missing_file_loads_empty_without_error() {
        let path = temp_path("missing");
        let p = Prefs::load_from(&path);
        assert!(p.is_empty());
        assert!(p.load_error().is_none());
        assert_eq!(p.get("anything"), None);
        // A missing file is not an error — the store is just empty.
    }

    #[test]
    fn round_trip_write_read() {
        let path = temp_path("roundtrip");
        let mut p = Prefs::load_from(&path);
        p.set("ui_theme", "ember").unwrap();
        p.set("downloads.source_priority", "fastest").unwrap();
        // Reload from disk and read back.
        let q = Prefs::load_from(&path);
        assert_eq!(q.get("ui_theme").as_deref(), Some("ember"));
        assert_eq!(q.get("downloads.source_priority").as_deref(), Some("fastest"));
        assert_eq!(q.theme(), ThemeId::Ember);
        assert_eq!(q.source_priority(), SourcePriority::Fastest);
    }

    #[test]
    fn atomic_overwrite_preserves_other_keys() {
        let path = temp_path("preserve");
        let mut p = Prefs::load_from(&path);
        p.set("ui_theme", "navy").unwrap();
        p.set("a", "1").unwrap();
        p.set("b", "2").unwrap();
        // Overwrite one key; the others must survive the whole-file rewrite.
        p.set("a", "42").unwrap();
        let q = Prefs::load_from(&path);
        assert_eq!(q.all().len(), 3);
        assert_eq!(q.get("a").as_deref(), Some("42"));
        assert_eq!(q.get("b").as_deref(), Some("2"));
        assert_eq!(q.get("ui_theme").as_deref(), Some("navy"));
        // No stray temp file left behind.
        assert!(!path.with_extension("json.tmp").exists());
    }

    #[test]
    fn unknown_keys_are_preserved() {
        let path = temp_path("unknown");
        std::fs::write(&path, r#"{"mystery_key":"keep me","app_owned":"x"}"#).unwrap();
        let mut p = Prefs::load_from(&path);
        assert_eq!(p.get("mystery_key").as_deref(), Some("keep me"));
        // A write for one key keeps the unknown key on disk.
        p.set("app_owned", "y").unwrap();
        let q = Prefs::load_from(&path);
        assert_eq!(q.get("mystery_key").as_deref(), Some("keep me"));
        assert_eq!(q.get("app_owned").as_deref(), Some("y"));
    }

    #[test]
    fn corrupt_file_loads_empty_with_honest_error() {
        let path = temp_path("corrupt");
        std::fs::write(&path, "{ this is not valid json ").unwrap();
        let p = Prefs::load_from(&path);
        assert!(p.is_empty(), "corrupt file must load as empty");
        assert!(p.load_error().is_some(), "an honest error must be recorded");
        // Still usable: a set from an empty store writes a fresh file.
        let mut p = p;
        p.set("ui_theme", "ocean").unwrap();
        let q = Prefs::load_from(&path);
        assert_eq!(q.get("ui_theme").as_deref(), Some("ocean"));
    }

    #[test]
    fn non_object_and_scalar_values_are_handled() {
        let path = temp_path("scalars");
        // Non-object top level -> honest error, empty.
        std::fs::write(&path, "[1,2,3]").unwrap();
        assert!(Prefs::load_from(&path).load_error().is_some());
        // Numbers/bools coerce to strings; nested values are skipped.
        std::fs::write(&path, r#"{"n":4,"b":true,"c":false,"arr":[1],"nul":null}"#).unwrap();
        let p = Prefs::load_from(&path);
        assert!(p.load_error().is_none());
        assert_eq!(p.get("n").as_deref(), Some("4"));
        assert_eq!(p.get("b").as_deref(), Some("1"));
        assert_eq!(p.get("c").as_deref(), Some("0"));
        assert_eq!(p.get("arr"), None);
        assert_eq!(p.get("nul"), None);
    }

    #[test]
    fn delete_removes_and_persists() {
        let path = temp_path("delete");
        let mut p = Prefs::load_from(&path);
        p.set("x", "1").unwrap();
        p.set("y", "2").unwrap();
        p.delete("x").unwrap();
        // Deleting an absent key is not an error.
        p.delete("nope").unwrap();
        let q = Prefs::load_from(&path);
        assert_eq!(q.get("x"), None);
        assert_eq!(q.get("y").as_deref(), Some("2"));
    }

    #[test]
    fn typed_helpers_default_and_round_trip() {
        let path = temp_path("typed");
        let mut p = Prefs::load_from(&path);
        // Defaults before anything is stored.
        assert_eq!(p.theme(), ThemeId::Navy);
        assert_eq!(p.source_priority(), SourcePriority::QualityFirst);
        assert_eq!(p.source_domain("nepu"), None);
        // Round-trip through disk.
        p.set_theme(ThemeId::Bloom).unwrap();
        p.set_source_priority(SourcePriority::NepuFirst).unwrap();
        p.set_source_domain("nepu", "nepu.to").unwrap();
        p.set_source_domain_checked_at("nepu", "1767225600").unwrap();
        let q = Prefs::load_from(&path);
        assert_eq!(q.theme(), ThemeId::Bloom);
        assert_eq!(q.source_priority(), SourcePriority::NepuFirst);
        assert_eq!(q.source_domain("nepu").as_deref(), Some("nepu.to"));
        assert_eq!(q.source_domain_checked_at("nepu").as_deref(), Some("1767225600"));
        assert_eq!(source_domain_key("nepu"), "sources.nepu.domain");
    }

    #[test]
    fn unknown_theme_and_priority_fall_back_to_default() {
        let path = temp_path("fallback");
        std::fs::write(
            &path,
            r#"{"ui_theme":"chartreuse","downloads.source_priority":"warp"}"#,
        )
        .unwrap();
        let p = Prefs::load_from(&path);
        assert_eq!(p.theme(), ThemeId::Navy);
        assert_eq!(p.source_priority(), SourcePriority::QualityFirst);
    }
}
