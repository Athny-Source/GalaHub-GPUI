//! The first write milestone (U7): a gated, backed-up path to `hub.db`.
//!
//! Everything else in `galahub-core` treats hub.db as read-only (the Tauri app
//! and the GPUI rework share one file). This module is the single door through
//! which the GPUI app may change it:
//!
//! 1. **Gate** — writes do nothing unless `GALAHUB_ALLOW_WRITES=1`
//!    ([`WriteGate::from_env`]); with the gate closed every call returns
//!    [`WriteError::Disabled`] before opening or copying anything.
//! 2. **Backup** — before the first mutation the file is copied next to itself
//!    as `hub.db.bak-<YYYYMMDD-HHMMSS>` (UTC). Backups taken within
//!    [`BACKUP_REUSE_SECS`] of the newest one are reused so a burst of edits
//!    does not litter the data directory.
//! 3. **Rollback** — [`restore_backup`] copies a `hub.db.bak-*` file back over
//!    hub.db after saving the current file as `hub.db.pre-rollback-<ts>`.
//! 4. **Settings set/unset** — [`settings_set`] (upsert, reference SQL
//!    `ON CONFLICT(key) DO UPDATE`) and [`settings_unset`] (delete row -> default
//!    applies again). A no-op write (same value / absent key) reports
//!    `changed: false` and writes nothing.
//!
//! Tests build throwaway databases under the scratch/temp dir; the real
//! `%APPDATA%/media-hub/hub.db` is only ever touched by the running app when
//! the owner sets the gate.

use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;

/// Environment variable that opens the write gate (`1` = allowed).
pub const ALLOW_ENV: &str = "GALAHUB_ALLOW_WRITES";
/// Prefix for automatic backups (`hub.db.bak-<ts>`).
pub const BACKUP_PREFIX: &str = "hub.db.bak-";
/// Prefix for the safety copy taken before a rollback.
pub const PRE_ROLLBACK_PREFIX: &str = "hub.db.pre-rollback-";
/// A backup younger than this (seconds) is reused instead of taking another.
pub const BACKUP_REUSE_SECS: i64 = 300;
/// Longest accepted settings key.
pub const MAX_KEY_LEN: usize = 64;
/// Longest accepted settings value (bytes).
pub const MAX_VALUE_LEN: usize = 64 * 1024;
/// Reference schema (`E:/MediaHub/src-tauri/src/lib.rs` init_settings_schema).
const SETTINGS_SCHEMA: &str =
    "CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT NOT NULL)";

/// Whether writes are allowed. Constructed from the env var so tests can
/// exercise both sides without mutating process state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteGate {
    Allowed,
    Disabled,
}

impl WriteGate {
    /// Accepts `1`, `true`, `yes`, `on` (case-insensitive, trimmed). Anything
    /// else — unset, empty, `0` — is disabled.
    pub fn from_value(value: Option<&str>) -> Self {
        match value.map(|v| v.trim().to_ascii_lowercase()) {
            Some(v) if matches!(v.as_str(), "1" | "true" | "yes" | "on") => WriteGate::Allowed,
            _ => WriteGate::Disabled,
        }
    }

    pub fn from_env() -> Self {
        Self::from_value(std::env::var(ALLOW_ENV).ok().as_deref())
    }

    pub fn is_allowed(self) -> bool {
        self == WriteGate::Allowed
    }
}

#[derive(Debug, thiserror::Error)]
pub enum WriteError {
    #[error("writes are disabled — set GALAHUB_ALLOW_WRITES=1 and restart to enable them")]
    Disabled,
    #[error("database not found: {0}")]
    DbMissing(String),
    #[error("invalid settings key: {0:?}")]
    BadKey(String),
    #[error("settings value is too large ({0} bytes; limit {MAX_VALUE_LEN})")]
    ValueTooLarge(usize),
    #[error("database error: {0}")]
    Db(String),
    #[error("backup failed: {0}")]
    Backup(String),
    #[error("not a hub.db backup (expected a file named hub.db.bak-<timestamp>): {0}")]
    NotABackup(String),
    #[error("backup file not found: {0}")]
    NoBackup(String),
}

/// Result of a settings write. `changed == false` means the database already
/// held this exact state: nothing was written and no backup was taken.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WriteReceipt {
    /// The backup holding the pre-write state (`None` when nothing changed).
    pub backup: Option<PathBuf>,
    pub changed: bool,
}

/// Result of a rollback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RestoreReceipt {
    pub restored_from: PathBuf,
    /// Copy of the database as it was before the rollback (when it existed).
    pub pre_rollback: Option<PathBuf>,
}

/// Unix seconds, UTC (the clock all hub.db timestamps use).
pub fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ── civil date math (UTC, Howard Hinnant's algorithms) ──────────────────

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `YYYYMMDD-HHMMSS` in UTC — the `<ts>` in `hub.db.bak-<ts>`.
pub fn backup_stamp(now_unix: i64) -> String {
    let days = now_unix.div_euclid(86_400);
    let secs = now_unix.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}{m:02}{d:02}-{:02}{:02}{:02}",
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60
    )
}

/// File name of the backup taken at `now_unix`.
pub fn backup_name(now_unix: i64) -> String {
    format!("{BACKUP_PREFIX}{}", backup_stamp(now_unix))
}

/// Parse the unix timestamp embedded in a `hub.db.bak-<ts>[-N]` file name.
/// `None` for any other name or an impossible date/time.
pub fn backup_stamp_of(file_name: &str) -> Option<i64> {
    let rest = file_name.strip_prefix(BACKUP_PREFIX)?;
    // "YYYYMMDD-HHMMSS" then either end or a "-<collision>" suffix.
    if rest.len() < 15 {
        return None;
    }
    let (stamp, tail) = rest.split_at(15);
    if !tail.is_empty()
        && !(tail.starts_with('-') && tail[1..].chars().all(|c| c.is_ascii_digit()))
    {
        return None;
    }
    let b = stamp.as_bytes();
    if b[8] != b'-' {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        let s = &stamp[r];
        if !s.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        s.parse().ok()
    };
    let y = num(0..4)?;
    let m = num(4..6)?;
    let d = num(6..8)?;
    let hh = num(9..11)?;
    let mm = num(11..13)?;
    let ss = num(13..15)?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || hh > 23 || mm > 59 || ss > 59 {
        return None;
    }
    let days = days_from_civil(y, m as u32, d as u32);
    Some(days * 86_400 + hh * 3600 + mm * 60 + ss)
}

/// All `hub.db.bak-*` files next to `db`, oldest first (by embedded stamp,
/// then name so same-second collisions keep their order).
pub fn list_backups(db: &Path) -> Vec<PathBuf> {
    let Some(dir) = db.parent() else { return Vec::new() };
    let Ok(rd) = fs::read_dir(dir) else { return Vec::new() };
    let mut out: Vec<(i64, String, PathBuf)> = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if let Some(ts) = backup_stamp_of(&name) {
            if entry.path().is_file() {
                out.push((ts, name, entry.path()));
            }
        }
    }
    out.sort();
    out.into_iter().map(|(_, _, p)| p).collect()
}

/// The newest existing backup next to `db`, if any.
pub fn latest_backup(db: &Path) -> Option<PathBuf> {
    list_backups(db).pop()
}

/// Back up `db` next to itself (`hub.db.bak-<ts>`). Reuses the newest backup
/// when it is at most [`BACKUP_REUSE_SECS`] old; otherwise copies the current
/// file (with a `-N` suffix on same-second collisions). Refuses a missing db.
pub fn backup_db(db: &Path, now_unix: i64) -> Result<PathBuf, WriteError> {
    if !db.is_file() {
        return Err(WriteError::DbMissing(db.display().to_string()));
    }
    if let Some(latest) = latest_backup(db) {
        if let Some(ts) = latest
            .file_name()
            .and_then(|n| backup_stamp_of(&n.to_string_lossy()))
        {
            if now_unix - ts <= BACKUP_REUSE_SECS {
                return Ok(latest);
            }
        }
    }
    let dir = db.parent().unwrap_or_else(|| Path::new("."));
    let base = backup_name(now_unix);
    let mut target = dir.join(&base);
    let mut n = 1u32;
    while target.exists() {
        target = dir.join(format!("{base}-{n}"));
        n += 1;
    }
    fs::copy(db, &target)
        .map_err(|e| WriteError::Backup(format!("{}: {e}", target.display())))?;
    Ok(target)
}

/// Rollback: copy a `hub.db.bak-*` file back over `db`. The current file (if
/// any) is saved first as `hub.db.pre-rollback-<ts>` so a rollback itself can
/// be undone. Only files named like one of our backups are accepted.
pub fn restore_backup(
    db: &Path,
    backup: &Path,
    now_unix: i64,
) -> Result<RestoreReceipt, WriteError> {
    let name = backup
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    if backup_stamp_of(&name).is_none() {
        return Err(WriteError::NotABackup(name));
    }
    if !backup.is_file() {
        return Err(WriteError::NoBackup(backup.display().to_string()));
    }
    let dir = db.parent().unwrap_or_else(|| Path::new("."));
    let mut pre = None;
    if db.is_file() {
        let base = format!("{PRE_ROLLBACK_PREFIX}{}", backup_stamp(now_unix));
        let mut target = dir.join(&base);
        let mut n = 1u32;
        while target.exists() {
            target = dir.join(format!("{base}-{n}"));
            n += 1;
        }
        fs::copy(db, &target)
            .map_err(|e| WriteError::Backup(format!("{}: {e}", target.display())))?;
        pre = Some(target);
    }
    fs::copy(backup, db).map_err(|e| WriteError::Db(format!("restore {}: {e}", db.display())))?;
    Ok(RestoreReceipt { restored_from: backup.to_path_buf(), pre_rollback: pre })
}

// ── settings set / unset ────────────────────────────────────────────────

/// Settings keys are dotted identifiers (`downloads.concurrent_jobs`,
/// `posters_max_gb`, `ui_theme`): ASCII alphanumerics, `_`, `-`, `.`; must
/// start with an alphanumeric or `_`; at most [`MAX_KEY_LEN`] chars.
pub fn valid_setting_key(key: &str) -> bool {
    let mut chars = key.chars();
    let Some(first) = chars.next() else { return false };
    if !(first.is_ascii_alphanumeric() || first == '_') {
        return false;
    }
    key.len() <= MAX_KEY_LEN
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

/// Open hub.db read-write. A missing file is an honest error — the GPUI app
/// never creates a fresh hub.db (the Tauri app owns the schema).
fn open_rw(db: &Path) -> Result<Connection, WriteError> {
    if !db.is_file() {
        return Err(WriteError::DbMissing(db.display().to_string()));
    }
    Connection::open(db).map_err(|e| WriteError::Db(format!("{}: {e}", db.display())))
}

fn is_no_such_table(e: &rusqlite::Error) -> bool {
    e.to_string().contains("no such table")
}

fn lookup_setting(conn: &Connection, key: &str) -> Result<Option<String>, WriteError> {
    conn.query_row("SELECT value FROM settings WHERE key = ?1", params![key], |r| {
        r.get::<_, Option<String>>(0)
    })
    .optional()
    .map(|v| v.flatten())
    .or_else(|e| {
        if is_no_such_table(&e) {
            Ok(None)
        } else {
            Err(WriteError::Db(e.to_string()))
        }
    })
}

/// Upsert one `settings` row (`key` -> `value`). Gate closed ->
/// [`WriteError::Disabled`] without touching the file. Unchanged value ->
/// `changed: false`, no backup. Otherwise backs up hub.db first, creates the
/// `settings` table if an old hub.db lacks it, and writes with the reference
/// SQL.
pub fn settings_set(
    db: &Path,
    gate: WriteGate,
    key: &str,
    value: &str,
    now_unix: i64,
) -> Result<WriteReceipt, WriteError> {
    if !gate.is_allowed() {
        return Err(WriteError::Disabled);
    }
    if !valid_setting_key(key) {
        return Err(WriteError::BadKey(key.to_string()));
    }
    if value.len() > MAX_VALUE_LEN {
        return Err(WriteError::ValueTooLarge(value.len()));
    }
    let conn = open_rw(db)?;
    if lookup_setting(&conn, key)?.as_deref() == Some(value) {
        return Ok(WriteReceipt { backup: None, changed: false });
    }
    let backup = backup_db(db, now_unix)?;
    let sql = "INSERT INTO settings (key, value) VALUES (?1, ?2) \
               ON CONFLICT(key) DO UPDATE SET value = excluded.value";
    let res = conn.execute(sql, params![key, value]);
    let res = match res {
        Err(e) if is_no_such_table(&e) => {
            conn.execute_batch(SETTINGS_SCHEMA)
                .map_err(|e| WriteError::Db(format!("create settings table: {e}")))?;
            conn.execute(sql, params![key, value])
        }
        other => other,
    };
    res.map_err(|e| WriteError::Db(e.to_string()))?;
    Ok(WriteReceipt { backup: Some(backup), changed: true })
}

/// Delete one `settings` row so the documented default applies again. Gate
/// closed -> [`WriteError::Disabled`] without touching the file. Absent key
/// (or missing table) -> `changed: false`, no backup.
pub fn settings_unset(
    db: &Path,
    gate: WriteGate,
    key: &str,
    now_unix: i64,
) -> Result<WriteReceipt, WriteError> {
    if !gate.is_allowed() {
        return Err(WriteError::Disabled);
    }
    if !valid_setting_key(key) {
        return Err(WriteError::BadKey(key.to_string()));
    }
    let conn = open_rw(db)?;
    if lookup_setting(&conn, key)?.is_none() {
        return Ok(WriteReceipt { backup: None, changed: false });
    }
    let backup = backup_db(db, now_unix)?;
    conn.execute("DELETE FROM settings WHERE key = ?1", params![key])
        .map_err(|e| WriteError::Db(e.to_string()))?;
    Ok(WriteReceipt { backup: Some(backup), changed: true })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db(tag: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "galahub_writes_{tag}_{}_{}",
            std::process::id(),
            now_unix()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("hub.db");
        (dir, db)
    }

    /// Build a hub.db with the reference `settings` schema and a few rows.
    fn seed_db(db: &Path, rows: &[(&str, &str)]) {
        let conn = Connection::open(db).unwrap();
        conn.execute_batch("CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
            .unwrap();
        for (k, v) in rows {
            conn.execute("INSERT INTO settings (key, value) VALUES (?1, ?2)", params![k, v])
                .unwrap();
        }
    }

    fn read_row(db: &Path, key: &str) -> Option<String> {
        Connection::open(db)
            .unwrap()
            .query_row("SELECT value FROM settings WHERE key = ?1", params![key], |r| r.get(0))
            .optional()
            .unwrap()
    }

    const NOW: i64 = 1_798_000_000; // 2026-12-23 08:26:40 UTC

    #[test]
    fn gate_only_opens_for_explicit_truthy_values() {
        for v in ["1", " 1 ", "true", "TRUE", "yes", "on"] {
            assert_eq!(WriteGate::from_value(Some(v)), WriteGate::Allowed, "{v:?}");
            assert!(WriteGate::from_value(Some(v)).is_allowed());
        }
        for v in [None, Some(""), Some("0"), Some("false"), Some("no"), Some("2")] {
            assert_eq!(WriteGate::from_value(v), WriteGate::Disabled, "{v:?}");
        }
    }

    #[test]
    fn stamps_round_trip_utc() {
        assert_eq!(backup_stamp(0), "19700101-000000");
        assert_eq!(backup_stamp(1_709_200_096), "20240229-094816"); // leap day
        assert_eq!(backup_name(NOW), format!("{BACKUP_PREFIX}{}", backup_stamp(NOW)));
        for ts in [0, 1, 951_782_400, 1_709_200_096, 1_798_000_000, 4_102_444_800] {
            let name = backup_name(ts);
            assert_eq!(backup_stamp_of(&name), Some(ts), "{name}");
        }
        // Same-second collision suffix still parses.
        assert_eq!(backup_stamp_of(&format!("{}-2", backup_name(NOW))), Some(NOW));
        assert_eq!(backup_stamp_of("hub.db"), None);
        assert_eq!(backup_stamp_of("hub.db.bak-nope"), None);
        assert_eq!(backup_stamp_of("hub.db.bak-20261301-000000"), None); // month 13
        assert_eq!(backup_stamp_of("hub.db.bak-20260101-250000"), None); // hour 25
    }

    #[test]
    fn settings_set_upserts_and_backs_up_once_per_window() {
        let (dir, db) = temp_db("set");
        seed_db(&db, &[("downloads.concurrent_jobs", "8"), ("ui_theme", "ember")]);

        let r = settings_set(&db, WriteGate::Allowed, "downloads.concurrent_jobs", "2", NOW).unwrap();
        assert!(r.changed);
        let backup = r.backup.clone().expect("backup on first write");
        assert_eq!(
            backup.file_name().unwrap().to_string_lossy(),
            format!("hub.db.bak-{}", backup_stamp(NOW))
        );
        assert_eq!(read_row(&db, "downloads.concurrent_jobs").as_deref(), Some("2"));
        // The backup holds the pre-write value.
        let conn = Connection::open(&backup).unwrap();
        let old: String = conn
            .query_row(
                "SELECT value FROM settings WHERE key = 'downloads.concurrent_jobs'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(old, "8");

        // A brand-new key is inserted; within the window the same backup is reused.
        let r2 = settings_set(&db, WriteGate::Allowed, "downloads.source_priority", "quality_first", NOW + 60).unwrap();
        assert!(r2.changed);
        assert_eq!(r2.backup.as_deref(), Some(backup.as_path()));
        assert_eq!(read_row(&db, "downloads.source_priority").as_deref(), Some("quality_first"));
        assert_eq!(list_backups(&db).len(), 1);

        // After the window a fresh backup appears.
        let later = NOW + BACKUP_REUSE_SECS + 1;
        let r3 = settings_set(&db, WriteGate::Allowed, "ui_theme", "navy", later).unwrap();
        assert!(r3.changed);
        assert_ne!(r3.backup.as_deref(), Some(backup.as_path()));
        assert_eq!(list_backups(&db).len(), 2);
        // A second edit in the same second as the newest backup reuses it.
        let r4 = settings_set(&db, WriteGate::Allowed, "ui_theme", "navy2", later).unwrap();
        assert!(r4.changed);
        assert_eq!(r4.backup.as_deref(), r3.backup.as_deref());
        assert_eq!(list_backups(&db).len(), 2);
        // A name already taken by a non-file gets a -1 suffix rather than clobbering it.
        let clash = later + BACKUP_REUSE_SECS + 1;
        let taken = dir.join(backup_name(clash));
        fs::create_dir(&taken).unwrap();
        let r5 = settings_set(&db, WriteGate::Allowed, "ui_theme", "navy3", clash).unwrap();
        assert_eq!(
            r5.backup.unwrap().file_name().unwrap().to_string_lossy(),
            format!("{}-1", backup_name(clash))
        );
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_set_noop_when_value_unchanged() {
        let (dir, db) = temp_db("noop");
        seed_db(&db, &[("ui_theme", "navy")]);
        let r = settings_set(&db, WriteGate::Allowed, "ui_theme", "navy", NOW).unwrap();
        assert!(!r.changed);
        assert!(r.backup.is_none());
        assert!(list_backups(&db).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn gate_closed_writes_nothing() {
        let (dir, db) = temp_db("gate");
        seed_db(&db, &[("ui_theme", "navy")]);
        let before = fs::read(&db).unwrap();
        let e = settings_set(&db, WriteGate::Disabled, "ui_theme", "ember", NOW).unwrap_err();
        assert!(matches!(e, WriteError::Disabled));
        let e = settings_unset(&db, WriteGate::Disabled, "ui_theme", NOW).unwrap_err();
        assert!(matches!(e, WriteError::Disabled));
        assert_eq!(fs::read(&db).unwrap(), before);
        assert_ne!(read_row(&db, "ui_theme").as_deref(), Some("ember"));
        assert!(list_backups(&db).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_unset_deletes_and_reports_absent_keys() {
        let (dir, db) = temp_db("unset");
        seed_db(&db, &[("downloads.slow_lane_warning", "0"), ("ui_theme", "navy")]);
        let r = settings_unset(&db, WriteGate::Allowed, "downloads.slow_lane_warning", NOW).unwrap();
        assert!(r.changed);
        assert!(r.backup.is_some());
        assert_eq!(read_row(&db, "downloads.slow_lane_warning"), None);
        assert_eq!(read_row(&db, "ui_theme").as_deref(), Some("navy"));
        // Reset again: absent key is a no-op and takes no new backup.
        let again = settings_unset(&db, WriteGate::Allowed, "downloads.slow_lane_warning", NOW + 1).unwrap();
        assert!(!again.changed);
        assert!(again.backup.is_none());
        assert_eq!(list_backups(&db).len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_keys_and_oversized_values_are_rejected() {
        let (dir, db) = temp_db("keys");
        seed_db(&db, &[]);
        let long = "k".repeat(MAX_KEY_LEN + 1);
        for bad in ["", ".hidden", "has space", "line\nbreak", "semi;colon", long.as_str()] {
            assert!(
                matches!(settings_set(&db, WriteGate::Allowed, bad, "v", NOW), Err(WriteError::BadKey(_))),
                "{bad:?}"
            );
            assert!(
                matches!(settings_unset(&db, WriteGate::Allowed, bad, NOW), Err(WriteError::BadKey(_))),
                "{bad:?}"
            );
        }
        for good in ["ui_theme", "downloads.concurrent_jobs", "posters_max_gb", "igdb_client_secret", "a-b.c_d"] {
            assert!(valid_setting_key(good), "{good}");
        }
        let big = "x".repeat(MAX_VALUE_LEN + 1);
        assert!(matches!(
            settings_set(&db, WriteGate::Allowed, "ui_theme", &big, NOW),
            Err(WriteError::ValueTooLarge(_))
        ));
        assert!(list_backups(&db).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_database_is_an_honest_error() {
        let (dir, db) = temp_db("missing");
        assert!(matches!(
            settings_set(&db, WriteGate::Allowed, "ui_theme", "navy", NOW),
            Err(WriteError::DbMissing(_))
        ));
        assert!(matches!(backup_db(&db, NOW), Err(WriteError::DbMissing(_))));
        assert!(!db.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    fn has_settings_table(db: &Path) -> bool {
        Connection::open(db)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'settings'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
            > 0
    }

    #[test]
    fn old_db_without_settings_table_gets_it_created_on_first_set() {
        let (dir, db) = temp_db("oldtable");
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch("CREATE TABLE library_items (id INTEGER PRIMARY KEY, title TEXT);")
                .unwrap();
        }
        // Unset on a table-less db is a no-op, not a table creation.
        let r = settings_unset(&db, WriteGate::Allowed, "ui_theme", NOW).unwrap();
        assert!(!r.changed && r.backup.is_none());
        assert!(!has_settings_table(&db));
        let r = settings_set(&db, WriteGate::Allowed, "ui_theme", "navy", NOW).unwrap();
        assert!(r.changed);
        assert!(has_settings_table(&db));
        assert_eq!(read_row(&db, "ui_theme").as_deref(), Some("navy"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_backup_rolls_back_with_a_safety_copy() {
        let (dir, db) = temp_db("restore");
        seed_db(&db, &[("ui_theme", "navy")]);
        let w = settings_set(&db, WriteGate::Allowed, "ui_theme", "ember", NOW).unwrap();
        let backup = w.backup.unwrap();
        assert_eq!(read_row(&db, "ui_theme").as_deref(), Some("ember"));

        let r = restore_backup(&db, &backup, NOW + 10).unwrap();
        assert_eq!(r.restored_from, backup);
        let pre = r.pre_rollback.expect("pre-rollback copy");
        assert!(pre.file_name().unwrap().to_string_lossy().starts_with(PRE_ROLLBACK_PREFIX));
        assert_eq!(read_row(&db, "ui_theme").as_deref(), Some("navy"));
        // The pre-rollback copy still holds the post-write state.
        assert_eq!(read_row(&pre, "ui_theme").as_deref(), Some("ember"));

        // Only our backup names are accepted; a missing backup is reported.
        let junk = dir.join("something.db");
        fs::write(&junk, b"x").unwrap();
        assert!(matches!(restore_backup(&db, &junk, NOW), Err(WriteError::NotABackup(_))));
        let gone = dir.join("hub.db.bak-20200101-000000");
        assert!(matches!(restore_backup(&db, &gone, NOW), Err(WriteError::NoBackup(_))));
        let _ = fs::remove_dir_all(&dir);
    }
}
