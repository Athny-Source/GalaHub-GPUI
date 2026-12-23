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
use std::time::Duration;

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
    #[error("invalid value: {0}")]
    BadValue(String),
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

/// The hub.db lock wait for every write connection. hub.db is shared with the
/// app's main connection, so a concurrently-held lock must be waited out rather
/// than surfaced immediately as SQLITE_BUSY (finding A3-04).
pub const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Open hub.db read-write. A missing file is an honest error — the GPUI app
/// never creates a fresh hub.db (the Tauri app owns the schema). A
/// [`BUSY_TIMEOUT`] is set so a gated write waits for a concurrent writer
/// instead of failing with SQLITE_BUSY.
fn open_rw(db: &Path) -> Result<Connection, WriteError> {
    if !db.is_file() {
        return Err(WriteError::DbMissing(db.display().to_string()));
    }
    let conn = Connection::open(db).map_err(|e| WriteError::Db(format!("{}: {e}", db.display())))?;
    conn.busy_timeout(BUSY_TIMEOUT)
        .map_err(|e| WriteError::Db(format!("set busy_timeout: {e}")))?;
    Ok(conn)
}

/// Open hub.db read-write through the gate + backup path for a larger,
/// caller-driven operation (the organizer, P3c). Refuses with
/// [`WriteError::Disabled`] and touches nothing when the gate is closed;
/// otherwise opens hub.db (missing -> [`WriteError::DbMissing`]) and copies the
/// pre-write file to `hub.db.bak-<ts>`. The caller runs its own transaction(s)
/// on the returned connection, so a whole batch shares one backup.
pub fn open_write_session(
    db: &Path,
    gate: WriteGate,
    now_unix: i64,
) -> Result<(Connection, PathBuf), WriteError> {
    if !gate.is_allowed() {
        return Err(WriteError::Disabled);
    }
    let conn = open_rw(db)?;
    let backup = backup_db(db, now_unix)?;
    Ok((conn, backup))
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

// ── watch-state writes (U7b) ────────────────────────────────────────────
//
// Favourite toggle, watch_history append and the Calendar watchlist all go
// through the same gate + backup path as settings: gate closed = nothing is
// opened or written; a real change copies hub.db to `hub.db.bak-<ts>` first
// (reusing the newest backup inside the reuse window); an unchanged state is
// `changed: false` with no backup.

/// Outcome of [`favourite_set`]. `found == false` means no `library_items`
/// row has that path (the reference `set_favourite` returns `Ok(false)`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ToggleReceipt {
    pub backup: Option<PathBuf>,
    pub changed: bool,
    pub found: bool,
}

/// One playback-progress write (reference `record_progress`).
#[derive(Debug, Clone, PartialEq)]
pub struct HistoryWrite<'a> {
    pub path: &'a str,
    pub title: &'a str,
    pub position_sec: f64,
    pub duration_sec: f64,
    pub completed: bool,
}

/// Outcome of [`history_upsert`]: the new watch_history row id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HistoryReceipt {
    pub backup: PathBuf,
    pub id: i64,
}

/// One Calendar watchlist item (reference `watchlist_toggle` arguments).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchItemInput<'a> {
    pub kind: &'a str,
    pub id: i64,
    pub title: &'a str,
    pub poster_path: Option<&'a str>,
    pub release_date: &'a str,
}

/// Outcome of a watchlist write. `on_list` is the resulting watched flag
/// (reference semantics: untracking sets `watched = 0`, the row is kept).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WatchlistReceipt {
    pub backup: Option<PathBuf>,
    pub changed: bool,
    pub on_list: bool,
}

/// Reference watch_history schema (E:/MediaHub/src-tauri/src/db.rs init).
const WATCH_HISTORY_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS watch_history (
        id           INTEGER PRIMARY KEY AUTOINCREMENT,
        source       TEXT    NOT NULL DEFAULT 'local',
        title        TEXT    NOT NULL,
        path         TEXT    NOT NULL,
        duration_sec REAL    NOT NULL DEFAULT 0,
        position_sec REAL    NOT NULL DEFAULT 0,
        watched_at   INTEGER NOT NULL,
        completed    INTEGER NOT NULL DEFAULT 0
    );
    CREATE INDEX IF NOT EXISTS idx_watch_history_path ON watch_history(path);";

/// Reference releases_watchlist schema (E:/MediaHub/src-tauri/src/releases.rs).
const WATCHLIST_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS releases_watchlist (
        kind         TEXT    NOT NULL,
        id           INTEGER NOT NULL,
        title        TEXT    NOT NULL,
        poster_path  TEXT,
        release_date TEXT    NOT NULL DEFAULT '',
        watched      INTEGER NOT NULL DEFAULT 1,
        added_at     INTEGER NOT NULL,
        PRIMARY KEY (kind, id)
    );";

/// Reference `derive_source`: URL rows when the path carries a scheme.
pub fn derive_source(path: &str) -> &'static str {
    if path.contains("://") { "url" } else { "local" }
}

fn has_column(conn: &Connection, table: &str, column: &str) -> Result<bool, WriteError> {
    let sql = format!("PRAGMA table_info({table})");
    let mut stmt = conn.prepare(&sql).map_err(|e| WriteError::Db(format!("table_info {table}: {e}")))?;
    let mut rows = stmt
        .query_map([], |r| r.get::<_, String>(1))
        .map_err(|e| WriteError::Db(format!("table_info {table}: {e}")))?;
    for c in &mut rows {
        if c.map_err(|e| WriteError::Db(format!("table_info {table}: {e}")))? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn has_table(conn: &Connection, table: &str) -> Result<bool, WriteError> {
    conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        params![table],
        |r| r.get::<_, i64>(0),
    )
    .map(|n| n > 0)
    .map_err(|e| WriteError::Db(format!("sqlite_master {table}: {e}")))
}

/// Mark/unmark `library_items.favourite` for `path` (reference `set_favourite`:
/// a plain UPDATE, never a delete). An old hub.db without the `favourite`
/// column gets it added (reference additive migration) only when a row is
/// actually found and the value changes.
pub fn favourite_set(
    db: &Path,
    gate: WriteGate,
    path: &str,
    favourite: bool,
    now_unix: i64,
) -> Result<ToggleReceipt, WriteError> {
    if !gate.is_allowed() {
        return Err(WriteError::Disabled);
    }
    let path = path.trim();
    if path.is_empty() {
        return Err(WriteError::BadValue("favourite path is empty".into()));
    }
    let conn = open_rw(db)?;
    if !has_table(&conn, "library_items")? {
        return Ok(ToggleReceipt { backup: None, changed: false, found: false });
    }
    let has_col = has_column(&conn, "library_items", "favourite")?;
    let current: Option<i64> = if has_col {
        conn.query_row(
            "SELECT COALESCE(favourite, 0) FROM library_items WHERE path = ?1",
            params![path],
            |r| r.get::<_, i64>(0),
        )
        .optional()
        .map_err(|e| WriteError::Db(format!("favourite lookup: {e}")))?
    } else {
        conn.query_row("SELECT 0 FROM library_items WHERE path = ?1", params![path], |r| r.get::<_, i64>(0))
            .optional()
            .map_err(|e| WriteError::Db(format!("favourite lookup: {e}")))?
    };
    let Some(cur) = current else {
        return Ok(ToggleReceipt { backup: None, changed: false, found: false });
    };
    if (cur != 0) == favourite {
        return Ok(ToggleReceipt { backup: None, changed: false, found: true });
    }
    let backup = backup_db(db, now_unix)?;
    if !has_col {
        conn.execute_batch("ALTER TABLE library_items ADD COLUMN favourite INTEGER NOT NULL DEFAULT 0")
            .map_err(|e| WriteError::Db(format!("add library_items.favourite: {e}")))?;
    }
    conn.execute(
        "UPDATE library_items SET favourite = ?1 WHERE path = ?2",
        params![favourite as i64, path],
    )
    .map_err(|e| WriteError::Db(format!("set_favourite: {e}")))?;
    Ok(ToggleReceipt { backup: Some(backup), changed: true, found: true })
}

/// Append one playback-progress row (reference `record_progress`) and touch
/// `library_items.last_played_at` in the same transaction, both stamped
/// `now_unix`. A hub.db without `watch_history` gets the reference schema
/// created.
pub fn history_upsert(
    db: &Path,
    gate: WriteGate,
    w: &HistoryWrite,
    now_unix: i64,
) -> Result<HistoryReceipt, WriteError> {
    if !gate.is_allowed() {
        return Err(WriteError::Disabled);
    }
    let path = w.path.trim();
    if path.is_empty() {
        return Err(WriteError::BadValue("history path is empty".into()));
    }
    if !w.position_sec.is_finite() || w.position_sec < 0.0 {
        return Err(WriteError::BadValue(format!("invalid position_sec: {}", w.position_sec)));
    }
    if !w.duration_sec.is_finite() || w.duration_sec < 0.0 {
        return Err(WriteError::BadValue(format!("invalid duration_sec: {}", w.duration_sec)));
    }
    if w.duration_sec > 0.0 && w.position_sec > w.duration_sec {
        return Err(WriteError::BadValue(format!(
            "position_sec {} is past duration_sec {}",
            w.position_sec, w.duration_sec
        )));
    }
    let conn = open_rw(db)?;
    let backup = backup_db(db, now_unix)?;
    conn.execute_batch(WATCH_HISTORY_SCHEMA)
        .map_err(|e| WriteError::Db(format!("create watch_history: {e}")))?;
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| WriteError::Db(format!("history tx: {e}")))?;
    tx.execute(
        "INSERT INTO watch_history
             (source, title, path, duration_sec, position_sec, watched_at, completed)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            derive_source(path),
            w.title,
            path,
            w.duration_sec,
            w.position_sec,
            now_unix,
            w.completed as i64
        ],
    )
    .map_err(|e| WriteError::Db(format!("watch_history insert: {e}")))?;
    let id = tx.last_insert_rowid();
    // Keep the library's last_played_at fresh when the path is tracked there
    // (a hub.db with no library_items table simply skips the touch).
    if has_table(&tx, "library_items")? {
        tx.execute(
            "UPDATE library_items SET last_played_at = ?1 WHERE path = ?2",
            params![now_unix, path],
        )
        .map_err(|e| WriteError::Db(format!("library touch: {e}")))?;
    }
    tx.commit().map_err(|e| WriteError::Db(format!("history commit: {e}")))?;
    Ok(HistoryReceipt { backup, id })
}

fn validate_watch_item(item: &WatchItemInput) -> Result<(), WriteError> {
    if item.kind.is_empty()
        || item.kind.len() > 16
        || !item.kind.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
    {
        return Err(WriteError::BadValue(format!("invalid watchlist kind: {:?}", item.kind)));
    }
    if item.id <= 0 {
        return Err(WriteError::BadValue(format!("invalid watchlist id: {}", item.id)));
    }
    if item.title.trim().is_empty() {
        return Err(WriteError::BadValue("watchlist title is empty".into()));
    }
    Ok(())
}

/// Current `watched` flag for `(kind, id)`; `None` when the row or the table
/// does not exist yet.
fn watchlist_current(conn: &Connection, kind: &str, id: i64) -> Result<Option<bool>, WriteError> {
    if !has_table(conn, "releases_watchlist")? {
        return Ok(None);
    }
    let w: Option<Option<i64>> = conn
        .query_row(
            "SELECT watched FROM releases_watchlist WHERE kind = ?1 AND id = ?2",
            params![kind, id],
            |r| r.get::<_, Option<i64>>(0),
        )
        .optional()
        .map_err(|e| WriteError::Db(format!("watchlist lookup: {e}")))?;
    Ok(w.flatten().map(|v| v != 0))
}

/// Create `releases_watchlist` if absent and add the reference `notify` /
/// `notified` columns to an older table (reference migration, idempotent).
fn ensure_watchlist_schema(conn: &Connection) -> Result<(), WriteError> {
    conn.execute_batch(WATCHLIST_SCHEMA)
        .map_err(|e| WriteError::Db(format!("create releases_watchlist: {e}")))?;
    for column in ["notify", "notified"] {
        if !has_column(conn, "releases_watchlist", column)? {
            conn.execute_batch(&format!(
                "ALTER TABLE releases_watchlist ADD COLUMN {column} INTEGER NOT NULL DEFAULT 0"
            ))
            .map_err(|e| WriteError::Db(format!("add releases_watchlist.{column}: {e}")))?;
        }
    }
    Ok(())
}

fn watchlist_apply(
    db: &Path,
    conn: &Connection,
    item: &WatchItemInput,
    on: bool,
    existing: Option<bool>,
    now_unix: i64,
) -> Result<WatchlistReceipt, WriteError> {
    match existing {
        Some(cur) if cur == on => Ok(WatchlistReceipt { backup: None, changed: false, on_list: cur }),
        Some(_) => {
            let backup = backup_db(db, now_unix)?;
            ensure_watchlist_schema(conn)?;
            conn.execute(
                "UPDATE releases_watchlist SET watched = ?1 WHERE kind = ?2 AND id = ?3",
                params![on as i64, item.kind, item.id],
            )
            .map_err(|e| WriteError::Db(format!("watchlist update: {e}")))?;
            Ok(WatchlistReceipt { backup: Some(backup), changed: true, on_list: on })
        }
        None if !on => Ok(WatchlistReceipt { backup: None, changed: false, on_list: false }),
        None => {
            let backup = backup_db(db, now_unix)?;
            ensure_watchlist_schema(conn)?;
            conn.execute(
                "INSERT INTO releases_watchlist
                     (kind, id, title, poster_path, release_date, watched, added_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6)",
                params![item.kind, item.id, item.title, item.poster_path, item.release_date, now_unix],
            )
            .map_err(|e| WriteError::Db(format!("watchlist insert: {e}")))?;
            Ok(WatchlistReceipt { backup: Some(backup), changed: true, on_list: true })
        }
    }
}

/// Explicit Calendar Track (`on == true`) / untrack (`on == false`). Tracking
/// an untracked item inserts it with `watched = 1`; untracking sets
/// `watched = 0` (the row is kept, reference semantics). Asking for the state
/// it already has is `changed: false` with no backup.
pub fn watchlist_set(
    db: &Path,
    gate: WriteGate,
    item: &WatchItemInput,
    on: bool,
    now_unix: i64,
) -> Result<WatchlistReceipt, WriteError> {
    if !gate.is_allowed() {
        return Err(WriteError::Disabled);
    }
    validate_watch_item(item)?;
    let conn = open_rw(db)?;
    let existing = watchlist_current(&conn, item.kind, item.id)?;
    watchlist_apply(db, &conn, item, on, existing, now_unix)
}

/// Reference `watchlist_toggle`: flip the row's `watched` flag, inserting it
/// as tracked when absent. Returns the resulting state in `on_list`.
pub fn watchlist_toggle(
    db: &Path,
    gate: WriteGate,
    item: &WatchItemInput,
    now_unix: i64,
) -> Result<WatchlistReceipt, WriteError> {
    if !gate.is_allowed() {
        return Err(WriteError::Disabled);
    }
    validate_watch_item(item)?;
    let conn = open_rw(db)?;
    let existing = watchlist_current(&conn, item.kind, item.id)?;
    let on = !existing.unwrap_or(false);
    watchlist_apply(db, &conn, item, on, existing, now_unix)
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

    #[test]
    fn open_rw_sets_busy_timeout(/* A3-04 */) {
        let (dir, db) = temp_db("busy");
        seed_db(&db, &[]);
        let conn = open_rw(&db).unwrap();
        let ms: i64 = conn
            .pragma_query_value(None, "busy_timeout", |r| r.get(0))
            .unwrap();
        assert_eq!(ms, BUSY_TIMEOUT.as_millis() as i64);
        assert_eq!(ms, 5000);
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

    // ── U7b watch-state writes ─────────────────────────────────────────

    fn seed_library_no_fav(db: &Path) {
        let conn = Connection::open(db).unwrap();
        conn.execute_batch(
            "CREATE TABLE library_items (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 path TEXT NOT NULL UNIQUE,
                 title TEXT NOT NULL,
                 kind TEXT NOT NULL DEFAULT 'video',
                 added_at INTEGER NOT NULL,
                 last_played_at INTEGER);
             INSERT INTO library_items (path, title, kind, added_at)
             VALUES ('D:/media/a.mkv', 'A', 'video', 100), ('D:/media/b.mkv', 'B', 'video', 100);",
        )
        .unwrap();
    }

    fn fav_of(db: &Path, path: &str) -> Option<bool> {
        Connection::open(db)
            .unwrap()
            .query_row("SELECT favourite FROM library_items WHERE path = ?1", params![path], |r| {
                r.get::<_, i64>(0)
            })
            .optional()
            .unwrap()
            .map(|v| v != 0)
    }

    fn has_col(db: &Path, table: &str, column: &str) -> bool {
        has_column(&Connection::open(db).unwrap(), table, column).unwrap()
    }

    #[test]
    fn favourite_set_toggles_adds_the_column_and_backs_up() {
        let (dir, db) = temp_db("fav");
        seed_library_no_fav(&db);
        let r = favourite_set(&db, WriteGate::Allowed, "D:/media/a.mkv", true, NOW).unwrap();
        assert!(r.found && r.changed);
        let backup = r.backup.expect("backup");
        assert_eq!(backup.file_name().unwrap().to_string_lossy(), backup_name(NOW));
        assert_eq!(fav_of(&db, "D:/media/a.mkv"), Some(true));
        assert_eq!(fav_of(&db, "D:/media/b.mkv"), Some(false));
        // The backup holds the pre-column schema (rollback removes the migration).
        assert!(!has_col(&backup, "library_items", "favourite"));

        // Same value again: no-op, no new backup.
        let again = favourite_set(&db, WriteGate::Allowed, "D:/media/a.mkv", true, NOW + 400).unwrap();
        assert!(again.found && !again.changed && again.backup.is_none());
        assert_eq!(list_backups(&db).len(), 1);

        // Untick: back to false, fresh backup after the window.
        let off = favourite_set(&db, WriteGate::Allowed, "D:/media/a.mkv", false, NOW + 400).unwrap();
        assert!(off.changed);
        assert_eq!(fav_of(&db, "D:/media/a.mkv"), Some(false));
        assert_eq!(list_backups(&db).len(), 2);

        // Unknown path is reported honestly (found = false, nothing written).
        let missing = favourite_set(&db, WriteGate::Allowed, "D:/media/nope.mkv", true, NOW + 900).unwrap();
        assert!(!missing.found && !missing.changed && missing.backup.is_none());
        assert!(matches!(
            favourite_set(&db, WriteGate::Allowed, "  ", true, NOW),
            Err(WriteError::BadValue(_))
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn favourite_set_gate_closed_and_missing_table_write_nothing() {
        let (dir, db) = temp_db("favgate");
        seed_library_no_fav(&db);
        let before = fs::read(&db).unwrap();
        assert!(matches!(
            favourite_set(&db, WriteGate::Disabled, "D:/media/a.mkv", true, NOW),
            Err(WriteError::Disabled)
        ));
        assert_eq!(fs::read(&db).unwrap(), before);
        assert!(!has_col(&db, "library_items", "favourite"));

        // A db without library_items at all is a miss, not an error or a table creation.
        let (dir2, db2) = temp_db("favnotable");
        seed_db(&db2, &[]);
        let r = favourite_set(&db2, WriteGate::Allowed, "D:/x.mkv", true, NOW).unwrap();
        assert!(!r.found && !r.changed);
        assert!(list_backups(&db2).is_empty());
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&dir2);
    }

    fn history_rows(db: &Path) -> Vec<(String, String, String, f64, f64, i64, i64)> {
        Connection::open(db)
            .unwrap()
            .prepare("SELECT source, title, path, duration_sec, position_sec, watched_at, completed FROM watch_history ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    #[test]
    fn history_upsert_appends_touches_library_and_creates_the_table() {
        let (dir, db) = temp_db("hist");
        seed_library_no_fav(&db);
        let hw = HistoryWrite {
            path: "D:/media/a.mkv",
            title: "A",
            position_sec: 120.5,
            duration_sec: 3600.0,
            completed: false,
        };
        let r = history_upsert(&db, WriteGate::Allowed, &hw, NOW).unwrap();
        assert!(r.id > 0);
        assert_eq!(r.backup.file_name().unwrap().to_string_lossy(), backup_name(NOW));
        let rows = history_rows(&db);
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0],
            ("local".into(), "A".into(), "D:/media/a.mkv".into(), 3600.0, 120.5, NOW, 0)
        );
        // Library row touched with the same timestamp.
        let lp: Option<i64> = Connection::open(&db)
            .unwrap()
            .query_row("SELECT last_played_at FROM library_items WHERE path = 'D:/media/a.mkv'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(lp, Some(NOW));

        // A second write appends (reference appends per save) and reuses the backup window.
        let hw2 = HistoryWrite {
            path: "https://stream.example/ep1",
            title: "Ep 1",
            position_sec: 0.0,
            duration_sec: 0.0,
            completed: true,
        };
        let r2 = history_upsert(&db, WriteGate::Allowed, &hw2, NOW + 30).unwrap();
        assert!(r2.id > r.id);
        assert_eq!(r2.backup, r.backup);
        let rows = history_rows(&db);
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[1].0.as_str(), rows[1].6), ("url", 1));
        assert_eq!(list_backups(&db).len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn history_upsert_validates_and_respects_the_gate() {
        let (dir, db) = temp_db("histbad");
        let ok = HistoryWrite { path: "D:/m/a.mkv", title: "A", position_sec: 1.0, duration_sec: 10.0, completed: false };
        assert!(matches!(history_upsert(&db, WriteGate::Disabled, &ok, NOW), Err(WriteError::Disabled)));
        assert!(matches!(history_upsert(&db, WriteGate::Allowed, &ok, NOW), Err(WriteError::DbMissing(_))));
        // Create an empty db file so only validation can fail.
        Connection::open(&db).unwrap();
        let cases = [
            HistoryWrite { path: "  ", ..ok.clone() },
            HistoryWrite { position_sec: -1.0, ..ok.clone() },
            HistoryWrite { position_sec: f64::NAN, ..ok.clone() },
            HistoryWrite { duration_sec: -5.0, ..ok.clone() },
            HistoryWrite { position_sec: 11.0, ..ok.clone() },
        ];
        for c in &cases {
            assert!(matches!(history_upsert(&db, WriteGate::Allowed, c, NOW), Err(WriteError::BadValue(_))), "{c:?}");
        }
        assert!(list_backups(&db).is_empty());
        // A completed row at exactly duration is accepted.
        let done = HistoryWrite { position_sec: 10.0, completed: true, ..ok.clone() };
        assert!(history_upsert(&db, WriteGate::Allowed, &done, NOW).is_ok());
        let rows = history_rows(&db);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].6, 1);
        let _ = fs::remove_dir_all(&dir);
    }

    fn watch_item<'a>(kind: &'a str, id: i64, title: &'a str) -> WatchItemInput<'a> {
        WatchItemInput { kind, id, title, poster_path: Some("/p.jpg"), release_date: "2027-01-08" }
    }

    fn watch_watched(db: &Path, kind: &str, id: i64) -> Option<i64> {
        Connection::open(db)
            .unwrap()
            .query_row(
                "SELECT watched FROM releases_watchlist WHERE kind = ?1 AND id = ?2",
                params![kind, id],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten()
    }

    #[test]
    fn watchlist_toggle_creates_the_table_and_flips_the_flag() {
        let (dir, db) = temp_db("wl");
        seed_db(&db, &[]);
        let it = watch_item("movie", 42, "Some Movie");
        let r = watchlist_toggle(&db, WriteGate::Allowed, &it, NOW).unwrap();
        assert!(r.changed && r.on_list);
        assert!(r.backup.is_some());
        assert_eq!(watch_watched(&db, "movie", 42), Some(1));
        // Reference inserts added_at = now and the poster/date columns as given.
        let row: (String, Option<String>, String, i64) = Connection::open(&db)
            .unwrap()
            .query_row(
                "SELECT title, poster_path, release_date, added_at FROM releases_watchlist WHERE kind = 'movie' AND id = 42",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(row, ("Some Movie".into(), Some("/p.jpg".into()), "2027-01-08".into(), NOW));

        // Toggle again -> watched = 0, row kept, no new backup inside the window.
        let off = watchlist_toggle(&db, WriteGate::Allowed, &it, NOW + 10).unwrap();
        assert!(off.changed && !off.on_list);
        assert_eq!(watch_watched(&db, "movie", 42), Some(0));
        assert_eq!(list_backups(&db).len(), 1);
        // And back on.
        let on = watchlist_toggle(&db, WriteGate::Allowed, &it, NOW + 20).unwrap();
        assert!(on.changed && on.on_list);
        assert_eq!(watch_watched(&db, "movie", 42), Some(1));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn watchlist_set_is_an_explicit_track_untrack_with_noops() {
        let (dir, db) = temp_db("wlset");
        seed_db(&db, &[]);
        let it = watch_item("tv", 7, "Show");
        // Untrack something never tracked: no-op, no table created, no backup.
        let no = watchlist_set(&db, WriteGate::Allowed, &it, false, NOW).unwrap();
        assert!(!no.changed && !no.on_list && no.backup.is_none());
        assert!(watch_watched(&db, "tv", 7).is_none());
        assert!(!has_col(&db, "releases_watchlist", "watched"));

        let yes = watchlist_set(&db, WriteGate::Allowed, &it, true, NOW).unwrap();
        assert!(yes.changed && yes.on_list);
        // Asking again is a no-op.
        let again = watchlist_set(&db, WriteGate::Allowed, &it, true, NOW + 1).unwrap();
        assert!(!again.changed && again.on_list && again.backup.is_none());
        assert_eq!(list_backups(&db).len(), 1);
        let off = watchlist_set(&db, WriteGate::Allowed, &it, false, NOW + 2).unwrap();
        assert!(off.changed && !off.on_list);
        assert_eq!(watch_watched(&db, "tv", 7), Some(0));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn watchlist_tolerates_old_schema_and_validates_input() {
        let (dir, db) = temp_db("wlold");
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE releases_watchlist (
                     kind TEXT NOT NULL, id INTEGER NOT NULL, title TEXT NOT NULL,
                     poster_path TEXT, release_date TEXT NOT NULL DEFAULT '',
                     watched INTEGER NOT NULL DEFAULT 1, added_at INTEGER NOT NULL,
                     PRIMARY KEY (kind, id));
                 INSERT INTO releases_watchlist VALUES ('movie', 5, 'Old', NULL, '', 1, 10);",
            )
            .unwrap();
        }
        let it = watch_item("movie", 5, "Old");
        let r = watchlist_toggle(&db, WriteGate::Allowed, &it, NOW).unwrap();
        assert!(r.changed && !r.on_list);
        // Old table gained the reference notify/notified columns.
        assert!(has_col(&db, "releases_watchlist", "notify"));
        assert!(has_col(&db, "releases_watchlist", "notified"));

        let before = fs::read(&db).unwrap();
        assert!(matches!(watchlist_toggle(&db, WriteGate::Disabled, &it, NOW), Err(WriteError::Disabled)));
        for bad in [
            WatchItemInput { kind: "", ..it.clone() },
            WatchItemInput { kind: "movie;drop", ..it.clone() },
            WatchItemInput { kind: "a-very-long-kind-name", ..it.clone() },
            WatchItemInput { id: 0, ..it.clone() },
            WatchItemInput { id: -3, ..it.clone() },
            WatchItemInput { title: "  ", ..it.clone() },
        ] {
            assert!(matches!(watchlist_toggle(&db, WriteGate::Allowed, &bad, NOW), Err(WriteError::BadValue(_))), "{bad:?}");
            assert!(matches!(watchlist_set(&db, WriteGate::Allowed, &bad, true, NOW), Err(WriteError::BadValue(_))), "{bad:?}");
        }
        assert_eq!(fs::read(&db).unwrap(), before);
        let _ = fs::remove_dir_all(&dir);
    }
}
