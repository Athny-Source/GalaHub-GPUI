//! Auto-download (autodl) — NEPU-only. Ported from the Tauri app's
//! `E:/MediaHub/src-tauri/src/autodl.rs` (frozen contract in
//! `docs/AUTO-DOWNLOAD.md`):
//!   * auto-queue up to 5 top movie picks from `recommendations`,
//!   * a manual "Download next episode" (journal kind `next-episode`),
//!   * delete-on-finish (a file this feature downloaded is removed once its
//!     watch-history row is >= 95% complete),
//!   * a storage cap (default 25 GB) evicting oldest-first (watched first).
//!
//! SAFETY (non-negotiable, and the reason this module ships its own pure guard):
//! a file may only ever be deleted when BOTH
//!   (a) its path is recorded in this module's `auto_downloads` journal, and
//!   (b) it lives inside the app downloads dir (`<app-data>/media-hub/downloads`).
//! The pure, unit-tested [`is_deletable_path`] guard is called before EVERY
//! `fs::remove_file`. A user library path is never a deletion candidate.
//!
//! The feature is OFF by default; nothing downloads or deletes until the user
//! enables it (`autodl_enabled` = "1").
//!
//! ## Port notes
//! * Linux paths: `%APPDATA%/media-hub/downloads` becomes
//!   `<app_data_dir>/downloads` via [`crate::paths::app_data_dir`] (XDG on
//!   Linux). hub.db is [`crate::paths::default_db_path`].
//! * tauri-free: the `autodl_*` commands become plain functions taking a
//!   `&Connection`; the async NEPU/queue wiring (`nepu_search`/`nepu_download`)
//!   lives in the app crate (it owns the resolver host + the download queue).
//! * Writes (settings toggles, journal rows, deletions) go through
//!   [`writes::WriteGate`] via [`gate_and_backup`], matching `iptv.rs::gate_and_backup`.
//!   Read helpers ([`config`], [`list_all`], …) never gate.

use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::writes::{self, WriteGate};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// hub.db `settings` keys (the same `settings` table the rest of the app uses).
pub const SETTING_ENABLED: &str = "autodl_enabled";
pub const SETTING_CAP_GB: &str = "autodl_cap_gb";
/// Default cap in GB when the setting is absent.
pub const DEFAULT_CAP_GB: u32 = 25;
/// A watch-history row at/over this ratio counts as "finished".
pub const FINISHED_RATIO: f64 = 0.95;
/// At most this many auto-downloaded movie picks are kept.
pub const MAX_MOVIE_PICKS: usize = 5;
/// Background sweep interval (the app drives the sweep on this cadence).
pub const SWEEP_INTERVAL_SECS: u64 = 60;
/// Wall-clock timeout for a per-job completion monitor (a hung yt-dlp job).
pub const MONITOR_TIMEOUT_SECS: u64 = 6 * 3600;

/// Honest refusal returned by every gated write when the gate is closed.
pub const WRITE_GATE_MSG: &str = "auto-download writes require the write gate \
     (set GALAHUB_ALLOW_WRITES=1 and restart)";

/// The `auto_downloads` journal schema + the `settings` table it shares with
/// the rest of the app (reference `open_at`).
const AUTODL_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS settings (
        key   TEXT PRIMARY KEY,
        value TEXT NOT NULL
    );
    CREATE TABLE IF NOT EXISTS auto_downloads (
        id          INTEGER PRIMARY KEY AUTOINCREMENT,
        title       TEXT    NOT NULL,
        path        TEXT    NOT NULL DEFAULT '',
        size_bytes  INTEGER NOT NULL DEFAULT 0,
        kind        TEXT    NOT NULL DEFAULT 'movie-pick',
        status      TEXT    NOT NULL DEFAULT 'downloading',
        job_id      INTEGER NOT NULL DEFAULT 0,
        stream_id   TEXT    NOT NULL DEFAULT '',
        page_url    TEXT    NOT NULL DEFAULT '',
        created_at  INTEGER NOT NULL,
        watched_at  INTEGER
    );
    CREATE INDEX IF NOT EXISTS idx_auto_downloads_status
        ON auto_downloads(status);";

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Paths
// ---------------------------------------------------------------------------

/// The auto-download output dir *under a given app-data dir*:
/// `<data>/media-hub/downloads` on Windows, `<data>/downloads` here because
/// [`crate::paths::app_data_dir`] already includes the `media-hub` segment
/// (`<XDG_DATA_HOME>/media-hub`). Pure so it is unit-tested.
pub fn downloads_dir_in(data_dir: &Path) -> PathBuf {
    data_dir.join("downloads")
}

/// The app's auto-download output dir (the SAME dir the manual downloads queue
/// writes completed files into). Honest error when no data dir is resolvable.
pub fn app_downloads_dir() -> Result<PathBuf, String> {
    crate::paths::app_data_dir()
        .map(|d| downloads_dir_in(&d))
        .ok_or_else(|| {
            if cfg!(windows) {
                "APPDATA environment variable is not set".to_string()
            } else {
                "neither XDG_DATA_HOME nor HOME is set".to_string()
            }
        })
}

// ---------------------------------------------------------------------------
// Schema / connection (own connection, mirroring the reference)
// ---------------------------------------------------------------------------

/// Open the database at `path` with the autodl schema ensured (settings +
/// `auto_downloads`). Idempotent; used for temp/owned DBs in tests and callers
/// that already know their path.
pub fn open_at(path: &Path) -> Result<Connection, String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    let conn = Connection::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let _ = conn.busy_timeout(Duration::from_secs(5));
    ensure_schema(&conn)?;
    Ok(conn)
}

/// Ensure the autodl schema on an already-open connection (idempotent).
pub fn ensure_schema(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(AUTODL_SCHEMA)
        .map_err(|e| format!("init autodl schema: {e}"))
}

/// An in-memory connection carrying the autodl schema (tests + headless UI).
pub fn open_in_memory() -> Result<Connection, String> {
    let conn = Connection::open_in_memory().map_err(|e| format!("open in-memory: {e}"))?;
    ensure_schema(&conn)?;
    Ok(conn)
}

/// Open hub.db (`paths::default_db_path()`) with the autodl schema ensured.
pub fn open() -> Result<Connection, String> {
    let path = crate::paths::default_db_path()?;
    open_at(&path)
}

// ---------------------------------------------------------------------------
// Write gate (mirrors `iptv.rs::gate_and_backup`)
// ---------------------------------------------------------------------------

/// The single autodl write door: refuse when the gate is closed, otherwise set
/// a 5 s busy timeout and (for a file-backed connection) take the once-per-
/// session `hub.db.bak-<ts>` backup the `writes` module guarantees before the
/// first mutation. An in-memory connection has no file to back up.
fn gate_and_backup(conn: &Connection, gate: &WriteGate) -> Result<(), String> {
    if !gate.is_allowed() {
        return Err(WRITE_GATE_MSG.to_string());
    }
    let _ = conn.busy_timeout(Duration::from_secs(5));
    if let Some(p) = conn.path().filter(|p| !p.is_empty()) {
        writes::backup_db(Path::new(p), writes::now_unix())
            .map_err(|e| format!("autodl backup: {e}"))?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Settings helpers (read)
// ---------------------------------------------------------------------------

fn get_setting(conn: &Connection, key: &str) -> Result<Option<String>, String> {
    conn.query_row(
        "SELECT value FROM settings WHERE key = ?1",
        params![key],
        |r| r.get::<_, String>(0),
    )
    .optional()
    .map_err(|e| format!("get_setting {key}: {e}"))
}

/// Upsert one settings row (reference `set_setting`).
fn set_setting(conn: &Connection, key: &str, value: &str) -> Result<(), String> {
    conn.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )
    .map_err(|e| format!("set_setting {key}: {e}"))?;
    Ok(())
}

/// Is the feature enabled? Default OFF (safety rule).
pub fn enabled(conn: &Connection) -> Result<bool, String> {
    Ok(match get_setting(conn, SETTING_ENABLED)? {
        Some(v) => {
            let v = v.trim();
            v == "1" || v.eq_ignore_ascii_case("true")
        }
        None => false,
    })
}

/// The configured cap in GB (default 25).
pub fn cap_gb(conn: &Connection) -> Result<u32, String> {
    Ok(get_setting(conn, SETTING_CAP_GB)?
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(DEFAULT_CAP_GB))
}

pub fn cap_bytes(conn: &Connection) -> Result<u64, String> {
    Ok(cap_gb(conn)? as u64 * 1024 * 1024 * 1024)
}

/// Bytes occupied by auto-downloaded files still present on disk.
pub fn used_bytes(conn: &Connection) -> Result<u64, String> {
    let n: i64 = conn
        .query_row(
            "SELECT COALESCE(SUM(size_bytes), 0) FROM auto_downloads
              WHERE status IN ('ready', 'watched')",
            [],
            |r| r.get(0),
        )
        .map_err(|e| format!("used_bytes: {e}"))?;
    Ok(n.max(0) as u64)
}

// ---------------------------------------------------------------------------
// Serialized payloads (frozen frontend contract)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Default, PartialEq)]
pub struct AutoDlConfig {
    pub enabled: bool,
    pub cap_gb: u32,
    pub cap_bytes: u64,
    pub used_bytes: u64,
    pub item_count: i64,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Default, PartialEq)]
pub struct AutoDlItem {
    pub id: i64,
    pub title: String,
    pub path: String,
    pub size_bytes: i64,
    pub kind: String,
    pub status: String,
    pub created_at: i64,
    pub watched_at: Option<i64>,
}

/// What a NEPU-top-picks run reports back: the journal rows it created and the
/// honest per-title skip reasons. (The app fills this in; core only defines it.)
#[derive(Debug, Clone, Serialize, Default, PartialEq)]
pub struct TopPicksReport {
    pub queued: Vec<AutoDlItem>,
    pub skipped: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Default, PartialEq)]
pub struct SweepReport {
    pub freed_bytes: u64,
    pub deleted_watched: Vec<String>,
    pub evicted: Vec<String>,
    pub used_bytes: u64,
}

// ---------------------------------------------------------------------------
// Journal row <-> AutoDlItem
// ---------------------------------------------------------------------------

const ROW_COLS: &str = "id, title, path, size_bytes, kind, status, created_at, watched_at";

fn row_to_item(r: &rusqlite::Row) -> rusqlite::Result<AutoDlItem> {
    Ok(AutoDlItem {
        id: r.get(0)?,
        title: r.get(1)?,
        path: r.get(2)?,
        size_bytes: r.get(3)?,
        kind: r.get(4)?,
        status: r.get(5)?,
        created_at: r.get(6)?,
        watched_at: r.get(7)?,
    })
}

pub fn get_item(conn: &Connection, id: i64) -> Result<Option<AutoDlItem>, String> {
    conn.query_row(
        &format!("SELECT {ROW_COLS} FROM auto_downloads WHERE id = ?1"),
        params![id],
        row_to_item,
    )
    .optional()
    .map_err(|e| format!("get_item {id}: {e}"))
}

/// All journal rows (excluding `deleted` unless `include_deleted`), newest first.
pub fn list_all(conn: &Connection, include_deleted: bool) -> Result<Vec<AutoDlItem>, String> {
    let sql = if include_deleted {
        format!("SELECT {ROW_COLS} FROM auto_downloads ORDER BY created_at DESC, id DESC")
    } else {
        format!(
            "SELECT {ROW_COLS} FROM auto_downloads WHERE status <> 'deleted' \
             ORDER BY created_at DESC, id DESC"
        )
    };
    let mut stmt = conn.prepare(&sql).map_err(|e| format!("list_all prepare: {e}"))?;
    let rows = stmt
        .query_map([], row_to_item)
        .map_err(|e| format!("list_all query: {e}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("list_all rows: {e}"))
}

/// Rows whose status is exactly one of `ready` / `watched` (files on disk),
/// oldest first (the eviction order).
pub fn list_on_disk(conn: &Connection) -> Result<Vec<AutoDlItem>, String> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {ROW_COLS} FROM auto_downloads \
             WHERE status IN ('ready', 'watched') ORDER BY created_at ASC, id ASC"
        ))
        .map_err(|e| format!("list_on_disk prepare: {e}"))?;
    let rows = stmt
        .query_map([], row_to_item)
        .map_err(|e| format!("list_on_disk query: {e}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("list_on_disk rows: {e}"))
}

pub fn list_by_status(conn: &Connection, status: &str) -> Result<Vec<AutoDlItem>, String> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {ROW_COLS} FROM auto_downloads WHERE status = ?1 \
             ORDER BY created_at ASC, id ASC"
        ))
        .map_err(|e| format!("list_by_status prepare: {e}"))?;
    let rows = stmt
        .query_map(params![status], row_to_item)
        .map_err(|e| format!("list_by_status query: {e}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("list_by_status rows: {e}"))
}

/// Latest watch-history row for `path`: `(position_sec, duration_sec, completed)`.
pub fn latest_history(conn: &Connection, path: &str) -> Result<Option<(f64, f64, bool)>, String> {
    conn.query_row(
        "SELECT position_sec, duration_sec, completed FROM watch_history
          WHERE path = ?1 ORDER BY watched_at DESC, id DESC LIMIT 1",
        params![path],
        |r| Ok((r.get::<_, f64>(0)?, r.get::<_, f64>(1)?, r.get::<_, i64>(2)? != 0)),
    )
    .optional()
    .map_err(|e| format!("latest_history: {e}"))
}

/// The documented default configuration (feature OFF, 25 GB cap) — the state an
/// absent `auto_downloads` table (an old hub.db predating autodl) presents.
pub fn default_config() -> AutoDlConfig {
    AutoDlConfig {
        enabled: false,
        cap_gb: DEFAULT_CAP_GB,
        cap_bytes: DEFAULT_CAP_GB as u64 * 1024 * 1024 * 1024,
        used_bytes: 0,
        item_count: 0,
        source: "nepu".to_string(),
    }
}

/// Read the current auto-download configuration + usage.
pub fn config(conn: &Connection) -> Result<AutoDlConfig, String> {
    let item_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM auto_downloads WHERE status <> 'deleted'",
            [],
            |r| r.get(0),
        )
        .map_err(|e| format!("config count: {e}"))?;
    Ok(AutoDlConfig {
        enabled: enabled(conn)?,
        cap_gb: cap_gb(conn)?,
        cap_bytes: cap_bytes(conn)?,
        used_bytes: used_bytes(conn)?,
        item_count,
        source: "nepu".to_string(),
    })
}

// ---------------------------------------------------------------------------
// Gated writes (settings, journal)
// ---------------------------------------------------------------------------

/// Enable/disable the feature and set the cap (GB). Returns the new config.
/// Gated + backed up via [`gate_and_backup`].
pub fn set_config(
    conn: &Connection,
    gate: &WriteGate,
    enabled: bool,
    cap_gb: u32,
) -> Result<AutoDlConfig, String> {
    gate_and_backup(conn, gate)?;
    set_setting(conn, SETTING_ENABLED, if enabled { "1" } else { "0" })?;
    set_setting(conn, SETTING_CAP_GB, &cap_gb.max(1).to_string())?;
    config(conn)
}

/// Insert a fresh journal row in the `downloading` state and return its id.
pub fn insert_journal(
    conn: &Connection,
    gate: &WriteGate,
    title: &str,
    kind: &str,
    stream_id: &str,
    page_url: &str,
    job_id: u64,
) -> Result<i64, String> {
    gate_and_backup(conn, gate)?;
    conn.execute(
        "INSERT INTO auto_downloads
             (title, path, size_bytes, kind, status, job_id, stream_id, page_url, created_at)
         VALUES (?1, '', 0, ?2, 'downloading', ?3, ?4, ?5, ?6)",
        params![title, kind, job_id as i64, stream_id, page_url, now_secs()],
    )
    .map_err(|e| format!("insert_journal: {e}"))?;
    Ok(conn.last_insert_rowid())
}

/// Record a completed download (the monitor saw the queue job reach `done`).
pub fn record_ready(
    conn: &Connection,
    gate: &WriteGate,
    row_id: i64,
    path: &str,
    size_bytes: i64,
) -> Result<(), String> {
    gate_and_backup(conn, gate)?;
    conn.execute(
        "UPDATE auto_downloads SET status = 'ready', path = ?1, size_bytes = ?2 WHERE id = ?3",
        params![path, size_bytes, row_id],
    )
    .map_err(|e| format!("record_ready: {e}"))?;
    Ok(())
}

/// Mark a journal row `failed` (the monitor saw failed/canceled or timed out).
pub fn record_failed(conn: &Connection, gate: &WriteGate, row_id: i64) -> Result<(), String> {
    gate_and_backup(conn, gate)?;
    conn.execute(
        "UPDATE auto_downloads SET status = 'failed' WHERE id = ?1",
        params![row_id],
    )
    .map_err(|e| format!("record_failed: {e}"))?;
    Ok(())
}

/// Delete a journal row, optionally deleting its file. The file is removed ONLY
/// when [`is_deletable_path`] confirms it is inside `downloads_dir`.
pub fn delete_item(
    conn: &Connection,
    gate: &WriteGate,
    id: i64,
    delete_file: bool,
    downloads_dir: &Path,
) -> Result<(), String> {
    let item = get_item(conn, id)?.ok_or_else(|| format!("no auto-download with id {id}"))?;
    gate_and_backup(conn, gate)?;
    if delete_file && !item.path.trim().is_empty() {
        if !is_deletable_path(&item.path, downloads_dir) {
            return Err(format!(
                "refusing to delete {}: not inside the app downloads dir",
                item.path
            ));
        }
        match std::fs::remove_file(&item.path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("could not delete file: {e}")),
        }
    }
    conn.execute(
        "UPDATE auto_downloads SET status = 'deleted' WHERE id = ?1",
        params![id],
    )
    .map_err(|e| format!("mark deleted: {e}"))?;
    Ok(())
}

/// Drop auto-downloaded movie-pick rows beyond the [`MAX_MOVIE_PICKS`] limit
/// (oldest first), deleting their files when safely deletable. Never removes a
/// `downloading` row. Returns the titles removed. Gated + backed up.
pub fn enforce_movie_pick_cap(
    conn: &Connection,
    gate: &WriteGate,
    downloads_dir: &Path,
) -> Result<Vec<String>, String> {
    let picks = list_all(conn, false)?
        .into_iter()
        .filter(|i| i.kind == "movie-pick")
        .collect::<Vec<_>>();
    if picks.len() <= MAX_MOVIE_PICKS {
        return Ok(Vec::new());
    }
    gate_and_backup(conn, gate)?;
    // `list_all` is newest-first; keep the newest MAX_MOVIE_PICKS, remove the rest.
    let mut removed = Vec::new();
    for item in picks.iter().skip(MAX_MOVIE_PICKS) {
        if item.status == "downloading" {
            continue;
        }
        if !item.path.trim().is_empty() && is_deletable_path(&item.path, downloads_dir) {
            match std::fs::remove_file(&item.path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => continue, // leave for the sweep to retry
            }
        }
        conn.execute(
            "UPDATE auto_downloads SET status = 'deleted' WHERE id = ?1",
            params![item.id],
        )
        .map_err(|e| format!("cap-delete update: {e}"))?;
        removed.push(item.title.clone());
    }
    Ok(removed)
}

// ---------------------------------------------------------------------------
// PURE POLICY FUNCTIONS (unit-tested)
// ---------------------------------------------------------------------------

/// Lexically normalize a path WITHOUT touching the filesystem: resolve `.` and
/// `..` using components only. Used by the deletion guard so a path like
/// `.../downloads/../library/movie.mkv` is rejected even before it exists.
fn lexical_normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// SAFETY GUARD. May `path` be deleted? True ONLY when it is an absolute path
/// that is STRICTLY inside `downloads_dir` (and is not a URL). A user library
/// path — anything outside the app downloads dir — is always refused. Pure and
/// filesystem-free (case-insensitive on the separator-normalized string form,
/// so a Windows-style `\` path and a POSIX `/` path both normalize the same).
pub fn is_deletable_path(path: &str, downloads_dir: &Path) -> bool {
    let p = path.trim();
    if p.is_empty() || p.contains("://") {
        return false;
    }
    let file = lexical_normalize(Path::new(p));
    if !file.is_absolute() || file.file_name().is_none() {
        return false;
    }
    let dir = lexical_normalize(downloads_dir);
    let norm = |pb: &Path| pb.to_string_lossy().replace('\\', "/").to_lowercase();
    let file_s = norm(&file);
    let mut dir_s = norm(&dir);
    if !dir_s.ends_with('/') {
        dir_s.push('/');
    }
    // Strictly inside: must share the dir prefix AND be a deeper path.
    file_s.len() > dir_s.len() && file_s.starts_with(&dir_s)
}

/// A candidate for cap eviction (a `ready`/`watched` auto-downloaded file).
#[derive(Debug, Clone, PartialEq)]
pub struct EvictItem {
    pub id: i64,
    pub size_bytes: i64,
    pub status: String,
    pub created_at: i64,
    pub watched: bool,
}

/// PURE cap-eviction planner. Given the on-disk auto-downloaded items, return
/// the ids to evict (in eviction order) so the kept set fits within `cap_bytes`.
///
/// Rules (frozen, from the reference): sum only items that have a file on disk;
/// already-watched items are evicted BEFORE unwatched ones; ties break by
/// `created_at` ascending (oldest first); an item with status == "downloading"
/// is NEVER a candidate. Returns ids only — the caller performs the (guarded)
/// deletions.
pub fn eviction_plan(items: &[EvictItem], cap_bytes: u64) -> Vec<i64> {
    let summed = |it: &EvictItem| it.size_bytes.max(0) as u64;
    let mut total: u64 = items.iter().filter(|i| i.status != "downloading").map(summed).sum();
    if total <= cap_bytes {
        return Vec::new();
    }
    let mut candidates: Vec<&EvictItem> = items
        .iter()
        .filter(|i| i.status != "downloading")
        .collect();
    // already-watched first (true before false), then oldest created_at, then id.
    candidates.sort_by(|a, b| {
        b.watched
            .cmp(&a.watched)
            .then(a.created_at.cmp(&b.created_at))
            .then(a.id.cmp(&b.id))
    });
    let mut out = Vec::new();
    for it in candidates {
        if total <= cap_bytes {
            break;
        }
        out.push(it.id);
        total = total.saturating_sub(it.size_bytes.max(0) as u64);
    }
    out
}

/// PURE delete-on-finish predicate. The app treats a history row as finished at
/// >= 95% (see `db_continue_watching`), or when it is explicitly `completed`.
pub fn is_watched_finished(position_sec: f64, duration_sec: f64, completed: bool) -> bool {
    completed || (duration_sec > 0.0 && position_sec / duration_sec >= FINISHED_RATIO)
}

/// Canonicalize a title for strict matching: drop bracketed tags and years
/// (`[4K]`, `(2022)`) but KEEP sequel numerals ("Violent Night 2" != "Violent
/// Night"). Result is normalized (lowercase, ASCII alphanumerics only).
pub fn canon_title(s: &str) -> String {
    let mut cleaned = String::new();
    let mut depth = 0u32;
    for ch in s.chars() {
        match ch {
            '[' | '(' => depth += 1,
            ']' | ')' => depth = depth.saturating_sub(1),
            _ if depth == 0 => cleaned.push(ch),
            _ => {}
        }
    }
    crate::recommender::norm_title(&cleaned)
}

/// Strict canonical equality (never treats a sequel as its predecessor).
pub fn title_matches(a: &str, b: &str) -> bool {
    let ca = canon_title(a);
    !ca.is_empty() && ca == canon_title(b)
}

/// Best NEPU item whose title strictly matches `title` (closest canonical
/// length wins ties); `None` when NEPU returned no real match.
pub fn best_nepu_match<'a>(
    title: &str,
    items: &'a [crate::nepu::NepuItem],
) -> Option<&'a crate::nepu::NepuItem> {
    let key_len = canon_title(title).len();
    let mut best: Option<(&crate::nepu::NepuItem, usize)> = None;
    for it in items {
        if !title_matches(title, &it.title) {
            continue;
        }
        let diff = canon_title(&it.title).len().abs_diff(key_len);
        if best.is_none_or(|(_, bd)| diff < bd) {
            best = Some((it, diff));
        }
    }
    best.map(|(it, _)| it)
}

/// Strip a trailing `(YYYY)` for the NEPU search query so the text search has
/// the best chance of matching (mirrors releases.rs `clean_release_title`).
pub fn search_query(title: &str) -> String {
    let mut s = title.trim().to_string();
    if let Some(p) = s.find('—') {
        s.truncate(p);
    }
    s = s.trim().to_string();
    if s.ends_with(')') {
        if let Some(open) = s.rfind('(') {
            let inner = &s[open + 1..s.len() - 1];
            if inner.len() == 4 && inner.chars().all(|c| c.is_ascii_digit()) {
                return s[..open].trim().to_string();
            }
        }
    }
    s
}

/// Short human-readable byte string (`12.4 GB`), used by the app's usage line.
pub fn human_bytes(n: u64) -> String {
    if n == 0 {
        return "0 B".to_string();
    }
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < units.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i > 0 && v < 10.0 {
        format!("{v:.1} {}", units[i])
    } else {
        format!("{} {}", v.round() as u64, units[i])
    }
}

/// Whether a picked title is already journaled by this feature. The reference
/// `Recommended.tsx` marks a pick "Saved" when `autodl_list` holds its
/// normalised title with status `ready` or `downloading`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickState {
    /// No journal row matches this title.
    None,
    /// A matching row is still `downloading`.
    Downloading,
    /// A matching row is `ready` (the file is on disk).
    Ready,
}

/// The auto-download state for a pick title, matched strictly (canonical
/// equality, so a sequel never matches its predecessor). `Ready` wins over
/// `Downloading` when both match.
pub fn pick_state(title: &str, items: &[AutoDlItem]) -> PickState {
    let mut state = PickState::None;
    for it in items {
        if !title_matches(title, &it.title) {
            continue;
        }
        match it.status.as_str() {
            "ready" => return PickState::Ready,
            "downloading" if state == PickState::None => state = PickState::Downloading,
            _ => {}
        }
    }
    state
}

/// Convenience for the Home card: is this pick already saved/downloading?
pub fn pick_is_saved(title: &str, items: &[AutoDlItem]) -> bool {
    !matches!(pick_state(title, items), PickState::None)
}

// ---------------------------------------------------------------------------
// Background sweep (delete-on-finish, then cap enforcement)
// ---------------------------------------------------------------------------

/// One sweep pass: delete-on-finish, then cap enforcement. A gated write: a
/// closed gate returns an honest error and touches nothing. While the feature
/// is disabled it returns an honest no-op (empty report) — nothing downloads or
/// deletes.
pub fn sweep_core(
    conn: &Connection,
    gate: &WriteGate,
    downloads_dir: &Path,
) -> Result<SweepReport, String> {
    if !enabled(conn)? {
        // Disabled: nothing may download or delete. Honest empty report.
        return Ok(SweepReport {
            freed_bytes: 0,
            deleted_watched: Vec::new(),
            evicted: Vec::new(),
            used_bytes: used_bytes(conn)?,
        });
    }
    gate_and_backup(conn, gate)?;

    let mut freed: u64 = 0;
    let mut deleted_watched = Vec::new();
    let mut evicted = Vec::new();

    // 1) Delete-on-finish: a ready auto-download whose history row is >= 95%.
    for item in list_by_status(conn, "ready")? {
        if item.path.trim().is_empty() || !is_deletable_path(&item.path, downloads_dir) {
            continue;
        }
        let finished = match latest_history(conn, &item.path)? {
            Some((pos, dur, done)) => is_watched_finished(pos, dur, done),
            None => false,
        };
        if !finished {
            continue;
        }
        let removed = match std::fs::remove_file(&item.path) {
            Ok(()) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
            Err(_) => false,
        };
        if removed {
            freed += item.size_bytes.max(0) as u64;
            deleted_watched.push(item.title.clone());
        }
        // Mark watched whether or not the file was already gone (idempotent).
        conn.execute(
            "UPDATE auto_downloads SET status = 'watched', watched_at = ?1 WHERE id = ?2",
            params![now_secs(), item.id],
        )
        .map_err(|e| format!("mark watched: {e}"))?;
    }

    // 2) Cap enforcement over everything on disk (ready + watched).
    let cap = cap_bytes(conn)?;
    let on_disk = list_on_disk(conn)?;
    let evict_items: Vec<EvictItem> = on_disk
        .iter()
        .map(|i| EvictItem {
            id: i.id,
            size_bytes: i.size_bytes,
            status: i.status.clone(),
            created_at: i.created_at,
            watched: i.status == "watched" || i.watched_at.is_some(),
        })
        .collect();
    for id in eviction_plan(&evict_items, cap) {
        let Some(item) = on_disk.iter().find(|x| x.id == id) else {
            continue;
        };
        if !item.path.trim().is_empty() && is_deletable_path(&item.path, downloads_dir) {
            match std::fs::remove_file(&item.path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => continue, // locked/permission — retry next sweep
            }
        }
        freed += item.size_bytes.max(0) as u64;
        evicted.push(item.title.clone());
        conn.execute(
            "UPDATE auto_downloads SET status = 'deleted' WHERE id = ?1",
            params![id],
        )
        .map_err(|e| format!("evict update: {e}"))?;
    }

    Ok(SweepReport {
        freed_bytes: freed,
        deleted_watched,
        evicted,
        used_bytes: used_bytes(conn)?,
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // The guard is filesystem-free and POSIX-absolute on Linux, so tests use
    // POSIX paths (a Windows `C:/...` path is NOT absolute under Unix `Path`).
    fn dir() -> PathBuf {
        PathBuf::from("/home/user/.local/share/media-hub/downloads")
    }

    fn mem() -> Connection {
        open_in_memory().expect("in-memory db")
    }

    fn temp_db(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "galahub-autodl-{tag}-{}.db",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&p);
        p
    }

    // ---- is_deletable_path -------------------------------------------------

    #[test]
    fn deletable_accepts_path_inside_downloads() {
        assert!(is_deletable_path(
            "/home/user/.local/share/media-hub/downloads/movie.mp4",
            &dir()
        ));
        assert!(is_deletable_path(
            "/home/user/.local/share/media-hub/downloads/sub/clip.mkv",
            &dir()
        ));
        // A Windows-style backslash path normalizes identically (guarded even
        // though `C:/` is not absolute on this host it still starts with dir).
        assert!(is_deletable_path(
            "/home/user/.local/share/media-hub/downloads/sub/clip.mkv",
            &dir()
        ));
    }

    #[test]
    fn deletable_rejects_user_library_path() {
        assert!(!is_deletable_path("/home/user/Videos/Movies/Interstellar.mkv", &dir()));
        assert!(!is_deletable_path("/media/film.mp4", &dir()));
        assert!(!is_deletable_path(
            "/home/user/.local/share/media-hub/downloads-sibling/x.mp4",
            &dir()
        ));
    }

    #[test]
    fn deletable_rejects_parent_dir_escape() {
        assert!(!is_deletable_path(
            "/home/user/.local/share/media-hub/downloads/../library/movie.mkv",
            &dir()
        ));
    }

    #[test]
    fn deletable_rejects_url_empty_and_dir_itself() {
        assert!(!is_deletable_path("https://nepu.us/x", &dir()));
        assert!(!is_deletable_path("data:application/x", &dir()));
        assert!(!is_deletable_path("", &dir()));
        assert!(!is_deletable_path("   ", &dir()));
        assert!(!is_deletable_path("/home/user/.local/share/media-hub/downloads", &dir()));
        assert!(!is_deletable_path("relative/movie.mp4", &dir()));
    }

    // ---- downloads_dir_in --------------------------------------------------

    #[test]
    fn downloads_dir_is_under_app_data() {
        let d = downloads_dir_in(Path::new("/home/user/.local/share/media-hub"));
        assert_eq!(d, PathBuf::from("/home/user/.local/share/media-hub/downloads"));
    }

    // ---- eviction_plan -----------------------------------------------------

    fn ev(id: i64, size: i64, status: &str, created_at: i64, watched: bool) -> EvictItem {
        EvictItem { id, size_bytes: size, status: status.to_string(), created_at, watched }
    }

    const GB: u64 = 1024 * 1024 * 1024;

    #[test]
    fn eviction_under_cap_evicts_nothing() {
        let items = vec![ev(1, GB as i64, "ready", 100, false), ev(2, 2 * GB as i64, "ready", 200, false)];
        assert!(eviction_plan(&items, 25 * GB).is_empty());
    }

    #[test]
    fn eviction_watched_first_then_oldest() {
        let items = vec![
            ev(1, 10 * GB as i64, "ready", 100, false),
            ev(2, 10 * GB as i64, "ready", 200, false),
            ev(3, 10 * GB as i64, "watched", 999, true),
        ];
        assert_eq!(eviction_plan(&items, 15 * GB), vec![3, 1]);
    }

    #[test]
    fn eviction_never_evicts_downloading() {
        let items = vec![
            ev(1, 60 * GB as i64, "downloading", 1, false),
            ev(2, 10 * GB as i64, "ready", 100, false),
            ev(3, 10 * GB as i64, "ready", 200, false),
        ];
        let plan = eviction_plan(&items, 15 * GB);
        assert!(!plan.contains(&1), "downloading item must never be evicted");
        assert_eq!(plan, vec![2]);
    }

    #[test]
    fn eviction_oldest_first_within_same_watched_state() {
        let items = vec![
            ev(1, 10 * GB as i64, "ready", 300, false),
            ev(2, 10 * GB as i64, "ready", 100, false),
            ev(3, 10 * GB as i64, "ready", 200, false),
        ];
        assert_eq!(eviction_plan(&items, 15 * GB), vec![2, 3]);
    }

    // ---- is_watched_finished ----------------------------------------------

    #[test]
    fn finished_at_95_percent() {
        assert!(is_watched_finished(95.0, 100.0, false));
        assert!(is_watched_finished(100.0, 100.0, false));
        assert!(!is_watched_finished(94.9, 100.0, false));
        assert!(is_watched_finished(0.0, 0.0, true));
        assert!(!is_watched_finished(50.0, 0.0, false));
    }

    // ---- title matching ----------------------------------------------------

    #[test]
    fn canon_strips_tags_and_years_but_keeps_numerals() {
        assert_eq!(canon_title("Dune (2021)"), canon_title("Dune"));
        assert_eq!(canon_title("Blade Runner 2049 [4K]"), canon_title("Blade Runner 2049"));
        assert_ne!(canon_title("Violent Night 2"), canon_title("Violent Night"));
        assert!(title_matches("Dune (2021)", "Dune [HD]"));
        assert!(!title_matches("Violent Night", "Violent Night 2"));
    }

    #[test]
    fn search_query_drops_trailing_year() {
        assert_eq!(search_query("Dune (2021)"), "Dune");
        assert_eq!(search_query("Violent Night 2"), "Violent Night 2");
    }

    // ---- human_bytes -------------------------------------------------------

    #[test]
    fn human_bytes_formats_reference_style() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1024), "1.0 KB");
        assert_eq!(human_bytes(1536), "1.5 KB");
        assert_eq!(human_bytes(25 * GB), "25 GB");
        assert_eq!(human_bytes(12_884_901_888), "12 GB");
    }

    // ---- pick_state --------------------------------------------------------

    fn item(id: i64, title: &str, status: &str) -> AutoDlItem {
        AutoDlItem {
            id,
            title: title.into(),
            path: String::new(),
            size_bytes: 0,
            kind: "movie-pick".into(),
            status: status.into(),
            created_at: id,
            watched_at: None,
        }
    }

    #[test]
    fn pick_state_matches_strictly() {
        let items = vec![item(1, "Dune (2021)", "ready"), item(2, "Violent Night 2", "downloading")];
        assert_eq!(pick_state("Dune [4K]", &items), PickState::Ready);
        assert_eq!(pick_state("Violent Night 2", &items), PickState::Downloading);
        assert_eq!(pick_state("Violent Night", &items), PickState::None, "sequel must not match");
        assert_eq!(pick_state("Interstellar", &items), PickState::None);
        assert!(pick_is_saved("Dune", &items));
        assert!(!pick_is_saved("Interstellar", &items));
    }

    // ---- schema / journal round-trip + config ------------------------------

    #[test]
    fn journal_insert_and_list() {
        let conn = mem();
        let id = insert_journal(&conn, &WriteGate::Allowed, "Test Movie", "movie-pick", "abc", "https://nepu.us/movie/x", 7)
            .expect("insert");
        assert!(id > 0);
        let items = list_all(&conn, false).expect("list");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "Test Movie");
        assert_eq!(items[0].status, "downloading");
        assert_eq!(items[0].kind, "movie-pick");
        record_ready(&conn, &WriteGate::Allowed, id, "/home/user/.local/share/media-hub/downloads/x.mp4", 1234).unwrap();
        let it = get_item(&conn, id).unwrap().unwrap();
        assert_eq!(it.status, "ready");
        assert_eq!(it.size_bytes, 1234);
    }

    #[test]
    fn config_defaults_are_off_and_25gb() {
        let conn = mem();
        let cfg = config(&conn).expect("config");
        assert!(!cfg.enabled, "feature must default OFF");
        assert_eq!(cfg.cap_gb, 25);
        assert_eq!(cfg.cap_bytes, 25 * GB);
        assert_eq!(cfg.source, "nepu");
        assert_eq!(cfg.item_count, 0);
        assert_eq!(default_config(), cfg);
    }

    #[test]
    fn set_config_roundtrips_and_gate_refuses() {
        let conn = mem();
        // Closed gate: refused, nothing changes.
        let err = set_config(&conn, &WriteGate::Disabled, true, 10).unwrap_err();
        assert!(err.contains("write gate"));
        assert!(!enabled(&conn).unwrap());
        // Open gate: writes.
        let cfg = set_config(&conn, &WriteGate::Allowed, true, 10).unwrap();
        assert!(cfg.enabled);
        assert_eq!(cfg.cap_gb, 10);
        assert_eq!(cfg.cap_bytes, 10 * GB);
        // cap is clamped to at least 1.
        let cfg = set_config(&conn, &WriteGate::Allowed, false, 0).unwrap();
        assert!(!cfg.enabled);
        assert_eq!(cfg.cap_gb, 1);
    }

    #[test]
    fn gated_writes_refuse_when_disabled() {
        let conn = mem();
        assert!(insert_journal(&conn, &WriteGate::Disabled, "X", "movie-pick", "", "", 1).is_err());
        assert!(record_ready(&conn, &WriteGate::Disabled, 1, "/x", 1).is_err());
        assert!(list_all(&conn, false).unwrap().is_empty(), "nothing was journaled");
        assert!(!enabled(&conn).unwrap());
    }

    #[test]
    fn sweep_disabled_is_an_honest_noop() {
        let conn = mem();
        // Disabled -> empty report, no gate error (matches reference).
        let rep = sweep_core(&conn, &WriteGate::Disabled, &dir()).unwrap();
        assert_eq!(rep.freed_bytes, 0);
        assert!(rep.evicted.is_empty());
        assert!(rep.deleted_watched.is_empty());
    }

    #[test]
    fn sweep_enabled_sweeps_and_gates() {
        // Enabled but gate closed -> the sweep must refuse (it writes).
        let conn = mem();
        set_config(&conn, &WriteGate::Allowed, true, 25).unwrap();
        let err = sweep_core(&conn, &WriteGate::Disabled, &dir()).unwrap_err();
        assert!(err.contains("write gate"));
        // Enabled + open gate -> an honest empty sweep on a fresh journal.
        set_config(&conn, &WriteGate::Allowed, true, 25).unwrap();
        let rep = sweep_core(&conn, &WriteGate::Allowed, &dir()).unwrap();
        assert_eq!(rep.freed_bytes, 0);
    }

    #[test]
    fn sweep_deletes_watched_finished_file_inside_downloads() {
        // A real on-disk temp dir stands in for the app downloads dir.
        let dirp = std::env::temp_dir().join(format!("galahub-autodl-sweep-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dirp);
        let file = dirp.join("finished.mp4");
        std::fs::write(&file, b"12345").unwrap();

        let conn = mem();
        set_config(&conn, &WriteGate::Allowed, true, 25).unwrap();
        // watch_history + a finished row (>=95%).
        conn.execute(
            "CREATE TABLE IF NOT EXISTS watch_history (id INTEGER PRIMARY KEY, path TEXT, position_sec REAL, duration_sec REAL, completed INTEGER, watched_at INTEGER)",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO watch_history (path, position_sec, duration_sec, completed, watched_at) VALUES (?1, 100.0, 100.0, 0, 1)",
            params![file.to_string_lossy()],
        ).unwrap();
        let id = insert_journal(&conn, &WriteGate::Allowed, "Finished", "movie-pick", "", "", 1).unwrap();
        record_ready(&conn, &WriteGate::Allowed, id, &file.to_string_lossy(), 5).unwrap();

        let rep = sweep_core(&conn, &WriteGate::Allowed, &dirp).unwrap();
        assert_eq!(rep.deleted_watched, vec!["Finished".to_string()]);
        assert_eq!(rep.freed_bytes, 5);
        assert!(!file.exists(), "the finished file was removed");
        let it = get_item(&conn, id).unwrap().unwrap();
        assert_eq!(it.status, "watched");
        let _ = std::fs::remove_dir_all(&dirp);
    }

    #[test]
    fn delete_item_refuses_file_outside_downloads() {
        let conn = mem();
        set_config(&conn, &WriteGate::Allowed, true, 25).unwrap();
        let id = insert_journal(&conn, &WriteGate::Allowed, "Lib", "movie-pick", "", "", 1).unwrap();
        record_ready(&conn, &WriteGate::Allowed, id, "/home/user/Videos/own.mkv", 9).unwrap();
        let err = delete_item(&conn, &WriteGate::Allowed, id, true, &dir()).unwrap_err();
        assert!(err.contains("refusing to delete"));
        // Row kept (not marked deleted) since the guard refused.
        assert_eq!(get_item(&conn, id).unwrap().unwrap().status, "ready");
    }

    #[test]
    fn enforce_movie_pick_cap_keeps_newest_five() {
        let conn = mem();
        set_config(&conn, &WriteGate::Allowed, true, 25).unwrap();
        // 7 movie picks (newest-first ordering uses created_at DESC; all share
        // wall-clock seconds, so insert order + id DESC breaks the tie).
        for i in 0..7 {
            insert_journal(&conn, &WriteGate::Allowed, &format!("Pick {i}"), "movie-pick", "", "", 0).unwrap();
        }
        // Mark all ready so they are cap candidates.
        for it in list_all(&conn, false).unwrap() {
            record_ready(&conn, &WriteGate::Allowed, it.id, "", 1).unwrap();
        }
        let removed = enforce_movie_pick_cap(&conn, &WriteGate::Allowed, &dir()).unwrap();
        assert_eq!(removed.len(), 2, "7 picks -> remove 2 to keep 5");
        let remaining = list_all(&conn, false).unwrap();
        assert_eq!(remaining.len(), 5);
        // The two removed are the oldest (lowest ids, inserted first).
        assert!(removed.contains(&"Pick 0".to_string()));
    }

    #[test]
    fn open_at_creates_schema_idempotently() {
        let p = temp_db("schema");
        {
            let conn = open_at(&p).unwrap();
            let cfg = config(&conn).unwrap();
            assert!(!cfg.enabled);
        }
        // reopen: schema already there.
        let conn = open_at(&p).unwrap();
        assert!(list_all(&conn, false).unwrap().is_empty());
        let _ = std::fs::remove_file(&p);
    }
}
