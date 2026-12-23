//! Read-only snapshot reader for the existing hub.db (M0).
//!
//! The GPUI rework reads the Tauri app's database as-is. Writes are NOT done
//! here yet: opening read-only guarantees the port cannot corrupt the owner's
//! real library while the two apps coexist (see `docs/PORT-PLAN.md` — a write
//! story is a later, explicit milestone with a backup step).

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::Serialize;

#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("cannot open database: {0}")]
    Open(String),
    #[error("query failed: {0}")]
    Query(String),
}

/// One `library_items` row (same columns as the Tauri `db.rs` LibraryItem).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LibraryItem {
    pub id: i64,
    pub path: String,
    pub title: String,
    pub kind: String,
    pub added_at: i64,
    pub last_played_at: Option<i64>,
    /// `library_items.favourite` (0/1). `false` on an old hub.db that predates
    /// the additive column (see `has_column`).
    pub favourite: bool,
}

/// One `watch_history` row (same columns as the Tauri `db.rs` HistoryEntry).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HistoryEntry {
    pub id: i64,
    pub source: String,
    pub title: String,
    pub path: String,
    pub duration_sec: f64,
    pub position_sec: f64,
    pub watched_at: i64,
    pub completed: bool,
}

/// Open `path` read-only. Fails honestly when the file does not exist.
pub fn open_read_only(path: &Path) -> Result<Connection, DbError> {
    if !path.exists() {
        return Err(DbError::Open(format!(
            "{} does not exist",
            path.display()
        )));
    }
    Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| DbError::Open(format!("{}: {e}", path.display())))
}

/// Whether `table` has a column named `column` (old hub.db files predate the
/// additive `library_items.favourite` migration the Tauri app applies on open;
/// this reader is read-only so it tolerates the missing column instead).
fn has_column(conn: &Connection, table: &str, column: &str) -> bool {
    let Ok(mut stmt) = conn.prepare(&format!("PRAGMA table_info({table})")) else {
        return false;
    };
    let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(1)) else {
        return false;
    };
    for name in rows.flatten() {
        if name.eq_ignore_ascii_case(column) {
            return true;
        }
    }
    false
}

/// `favourite` select expression: the real column when present, else literal 0.
fn favourite_expr(conn: &Connection) -> &'static str {
    if has_column(conn, "library_items", "favourite") {
        "favourite"
    } else {
        "0"
    }
}

fn map_library_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<LibraryItem> {
    Ok(LibraryItem {
        id: r.get(0)?,
        path: r.get(1)?,
        title: r.get(2)?,
        kind: r.get(3)?,
        added_at: r.get(4)?,
        last_played_at: r.get(5)?,
        favourite: r.get::<_, i64>(6)? != 0,
    })
}

/// All library rows, newest first. A missing table is an honest error.
pub fn list_library(conn: &Connection) -> Result<Vec<LibraryItem>, DbError> {
    let fav = favourite_expr(conn);
    let sql = format!(
        "SELECT id, path, title, kind, added_at, last_played_at, {fav} FROM library_items ORDER BY added_at DESC, id DESC"
    );
    let mut stmt = conn.prepare(&sql).map_err(|e| DbError::Query(e.to_string()))?;
    let rows = stmt
        .query_map([], map_library_row)
        .map_err(|e| DbError::Query(e.to_string()))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|e| DbError::Query(e.to_string()))?);
    }
    Ok(out)
}

/// Per-path watch progress derived from `watch_history` (latest row per path,
/// `watched_at DESC, id DESC`). The Library page draws a gold bar from
/// [`WatchProgress::fraction`] and treats a started-but-unfinished row as
/// watched (not "Unwatched").
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WatchProgress {
    pub position_sec: f64,
    pub duration_sec: f64,
    pub completed: bool,
}

impl WatchProgress {
    /// 0.0..=1.0 progress fraction. A completed row is full; unknown duration is 0.
    pub fn fraction(&self) -> f32 {
        if self.completed {
            return 1.0;
        }
        if self.duration_sec <= 0.0 || self.position_sec <= 0.0 {
            return 0.0;
        }
        (self.position_sec / self.duration_sec).clamp(0.0, 1.0) as f32
    }

    /// Started but not finished (draws a partial gold bar).
    pub fn in_progress(&self) -> bool {
        !self.completed && self.fraction() > 0.0
    }
}

/// Look up one `settings` row. `Ok(None)` when the key is absent; a missing
/// `settings` table is an honest error (the Tauri app always creates it).
pub fn settings_get(conn: &Connection, key: &str) -> Result<Option<String>, DbError> {
    conn.query_row(
        "SELECT value FROM settings WHERE key = ?1",
        params![key],
        |r| r.get::<_, String>(0),
    )
    .optional()
    .map_err(|e| DbError::Query(e.to_string()))
}

/// Every `settings` row as a key-sorted map (raw stored values, unparsed).
/// A NULL value reads as the empty string (shown as "not set" by callers).
pub fn settings_all(conn: &Connection) -> Result<BTreeMap<String, String>, DbError> {
    let mut stmt = conn
        .prepare("SELECT key, value FROM settings ORDER BY key")
        .map_err(|e| DbError::Query(e.to_string()))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            ))
        })
        .map_err(|e| DbError::Query(e.to_string()))?;
    let mut out = BTreeMap::new();
    for row in rows {
        let (k, v) = row.map_err(|e| DbError::Query(e.to_string()))?;
        out.insert(k, v);
    }
    Ok(out)
}

/// The most recent `limit` `watch_history` rows, newest first (Tauri
/// `Db::list_history` parity: `watched_at DESC, id DESC`).
pub fn list_history(conn: &Connection, limit: i64) -> Result<Vec<HistoryEntry>, DbError> {
    let mut stmt = conn
        .prepare(
            "SELECT id, source, title, path, duration_sec, position_sec, watched_at, completed                FROM watch_history               ORDER BY watched_at DESC, id DESC               LIMIT ?1",
        )
        .map_err(|e| DbError::Query(e.to_string()))?;
    let rows = stmt
        .query_map(params![limit], |r| {
            Ok(HistoryEntry {
                id: r.get(0)?,
                source: r.get(1)?,
                title: r.get(2)?,
                path: r.get(3)?,
                duration_sec: r.get(4)?,
                position_sec: r.get(5)?,
                watched_at: r.get(6)?,
                completed: r.get::<_, i64>(7)? != 0,
            })
        })
        .map_err(|e| DbError::Query(e.to_string()))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|e| DbError::Query(e.to_string()))?);
    }
    Ok(out)
}

/// Number of rows in `library_items`.
pub fn count_library(conn: &Connection) -> Result<i64, DbError> {
    conn.query_row("SELECT COUNT(*) FROM library_items", [], |r| r.get(0))
        .map_err(|e| DbError::Query(e.to_string()))
}

/// Paged library query. `search` is a case-insensitive substring matched
/// against `title` OR `path` (empty/whitespace = no filter). Order matches
/// [`list_library`]: newest added first.
pub fn list_library_page(
    conn: &Connection,
    limit: i64,
    offset: i64,
    search: Option<&str>,
) -> Result<Vec<LibraryItem>, DbError> {
    let needle = search.map(str::trim).filter(|s| !s.is_empty());
    let fav = favourite_expr(conn);
    let sql = match needle {
        Some(_) => format!(
            "SELECT id, path, title, kind, added_at, last_played_at, {fav} FROM library_items WHERE instr(lower(title), lower(?1)) > 0 OR instr(lower(path), lower(?1)) > 0 ORDER BY added_at DESC, id DESC LIMIT ?2 OFFSET ?3"
        ),
        None => format!(
            "SELECT id, path, title, kind, added_at, last_played_at, {fav} FROM library_items ORDER BY added_at DESC, id DESC LIMIT ?1 OFFSET ?2"
        ),
    };
    let mut stmt = conn.prepare(&sql).map_err(|e| DbError::Query(e.to_string()))?;
    let rows = match needle {
        Some(n) => stmt
            .query_map(params![n, limit, offset], map_library_row)
            .map_err(|e| DbError::Query(e.to_string()))?,
        None => stmt
            .query_map(params![limit, offset], map_library_row)
            .map_err(|e| DbError::Query(e.to_string()))?,
    };
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|e| DbError::Query(e.to_string()))?);
    }
    Ok(out)
}

/// Latest `watch_history` row for every path that has ever been played. A
/// missing `watch_history` table yields an empty map (older/partial hub.db —
/// the library still renders, just without progress bars), other errors
/// propagate honestly.
pub fn watch_progress(conn: &Connection) -> Result<HashMap<String, WatchProgress>, DbError> {
    let mut out = HashMap::new();
    let mut stmt = match conn.prepare(
        "SELECT path, duration_sec, position_sec, completed FROM watch_history ORDER BY watched_at DESC, id DESC",
    ) {
        Ok(s) => s,
        Err(e) if e.to_string().contains("no such table") => return Ok(out),
        Err(e) => return Err(DbError::Query(e.to_string())),
    };
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                WatchProgress {
                    duration_sec: r.get(1)?,
                    position_sec: r.get(2)?,
                    completed: r.get::<_, i64>(3)? != 0,
                },
            ))
        })
        .map_err(|e| DbError::Query(e.to_string()))?;
    for row in rows {
        let (path, prog) = row.map_err(|e| DbError::Query(e.to_string()))?;
        out.entry(path).or_insert(prog);
    }
    Ok(out)
}

/// One `recommendations` row (Tauri `recommender::Recommendation` parity).
/// `poster` / `play_url` / `play_stream_id` are additive columns — `None` on
/// an older hub.db that predates them (see [`has_column`]).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Recommendation {
    pub id: i64,
    pub title: String,
    pub reason: String,
    pub source: String,
    pub poster: Option<String>,
    pub created_at: i64,
    pub play_url: Option<String>,
    pub play_stream_id: Option<String>,
}

/// The top stored pick — the Spotlight hero. Reference parity: the Tauri
/// recommender lists `ORDER BY created_at DESC, id ASC` and the UI surfaces
/// `picks[0]` (the first row of the newest run). `Ok(None)` when the table is
/// empty OR absent (an older hub.db without the recommender); a broken schema
/// is otherwise an honest error.
pub fn top_recommendation(conn: &Connection) -> Result<Option<Recommendation>, DbError> {
    let poster = if has_column(conn, "recommendations", "poster") { "poster" } else { "NULL" };
    let play_url = if has_column(conn, "recommendations", "play_url") { "play_url" } else { "NULL" };
    let stream = if has_column(conn, "recommendations", "play_stream_id") { "play_stream_id" } else { "NULL" };
    let sql = format!(
        "SELECT id, title, reason, source, {poster}, created_at, {play_url}, {stream} FROM recommendations ORDER BY created_at DESC, id ASC LIMIT 1"
    );
    let mut stmt = match conn.prepare(&sql) {
        Ok(s) => s,
        Err(e) if e.to_string().contains("no such table") => return Ok(None),
        Err(e) => return Err(DbError::Query(e.to_string())),
    };
    let mut rows = stmt
        .query_map([], |r| {
            Ok(Recommendation {
                id: r.get(0)?,
                title: r.get(1)?,
                reason: r.get(2)?,
                source: r.get(3)?,
                poster: r.get(4)?,
                created_at: r.get(5)?,
                play_url: r.get(6)?,
                play_stream_id: r.get(7)?,
            })
        })
        .map_err(|e| DbError::Query(e.to_string()))?;
    match rows.next() {
        Some(row) => row.map(Some).map_err(|e| DbError::Query(e.to_string())),
        None => Ok(None),
    }
}

/// ALL stored picks, newest run first — the Home "Picked for you" lane.
/// Same order as the Tauri recommender (`created_at DESC, id ASC`) that
/// [`top_recommendation`] reads with `LIMIT 1`; the optional `poster` /
/// `play_url` / `play_stream_id` columns are tolerated via [`has_column`]. An
/// empty OR absent `recommendations` table yields an empty Vec (never an
/// error, same contract as [`top_recommendation`]); a broken schema (a table
/// missing a required column) is an honest error.
pub fn recommendations(conn: &Connection) -> Result<Vec<Recommendation>, DbError> {
    let poster = if has_column(conn, "recommendations", "poster") { "poster" } else { "NULL" };
    let play_url = if has_column(conn, "recommendations", "play_url") { "play_url" } else { "NULL" };
    let stream = if has_column(conn, "recommendations", "play_stream_id") { "play_stream_id" } else { "NULL" };
    let sql = format!(
        "SELECT id, title, reason, source, {poster}, created_at, {play_url}, {stream} FROM recommendations ORDER BY created_at DESC, id ASC"
    );
    let mut stmt = match conn.prepare(&sql) {
        Ok(s) => s,
        Err(e) if e.to_string().contains("no such table") => return Ok(Vec::new()),
        Err(e) => return Err(DbError::Query(e.to_string())),
    };
    let rows = stmt
        .query_map([], |r| {
            Ok(Recommendation {
                id: r.get(0)?,
                title: r.get(1)?,
                reason: r.get(2)?,
                source: r.get(3)?,
                poster: r.get(4)?,
                created_at: r.get(5)?,
                play_url: r.get(6)?,
                play_stream_id: r.get(7)?,
            })
        })
        .map_err(|e| DbError::Query(e.to_string()))?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| DbError::Query(e.to_string()))
}

/// "Continue watching" rows: the newest `watch_history` row per path that is
/// actually in progress — `position_sec > 0`, not `completed`, and under 95%
/// watched (the reference Dashboard's `continueWatching` filter). Newest
/// first, capped at `limit`. A missing `watch_history` table yields an empty
/// list (same tolerance as [`watch_progress`]).
pub fn continue_watching(conn: &Connection, limit: i64) -> Result<Vec<HistoryEntry>, DbError> {
    if limit <= 0 {
        return Ok(Vec::new());
    }
    let all = match list_history(conn, 5000) {
        Ok(v) => v,
        Err(DbError::Query(m)) if m.contains("no such table") => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for e in all {
        // Only the newest row for each path counts (a path reset to 0 or
        // finished most recently must not resurface an older partial row).
        if !seen.insert(e.path.clone()) {
            continue;
        }
        if e.position_sec <= 0.0 || e.completed {
            continue;
        }
        if e.duration_sec > 0.0 && e.position_sec / e.duration_sec >= 0.95 {
            continue;
        }
        out.push(e);
        if out.len() as i64 >= limit {
            break;
        }
    }
    Ok(out)
}

/// One `source_speed` row (`docs/design/DOWNLOAD-ARBITRATION.md`): the EWMA
/// throughput table the MP4 arbitration layer will maintain. Read-only here
/// so the Discover lane pane can show measured speeds when the table exists.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SpeedRow {
    pub source: String,
    pub lane: String,
    pub ewma_mib_s: f64,
    pub samples: i64,
    pub last_probe: i64,
    /// Unix seconds until which this lane is in cooldown after errors / 429.
    pub fail_until: i64,
}

/// Rows of the `source_speed` table, sorted by `(source, lane)`. A hub.db that
/// predates the arbitration table yields an empty list (honest "not measured
/// yet" — the pane shows no fabricated speeds); other schema errors surface.
pub fn source_speeds(conn: &Connection) -> Result<Vec<SpeedRow>, DbError> {
    let fail_until = if has_column(conn, "source_speed", "fail_until") { "fail_until" } else { "0" };
    let sql = format!(
        "SELECT source, lane, ewma_mib_s, samples, last_probe, {fail_until} FROM source_speed ORDER BY source ASC, lane ASC"
    );
    let mut stmt = match conn.prepare(&sql) {
        Ok(s) => s,
        Err(e) if e.to_string().contains("no such table") => return Ok(Vec::new()),
        Err(e) => return Err(DbError::Query(e.to_string())),
    };
    let rows = stmt
        .query_map([], |r| {
            Ok(SpeedRow {
                source: r.get(0)?,
                lane: r.get(1)?,
                ewma_mib_s: r.get::<_, Option<f64>>(2)?.unwrap_or(0.0),
                samples: r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                last_probe: r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                fail_until: r.get::<_, Option<i64>>(5)?.unwrap_or(0),
            })
        })
        .map_err(|e| DbError::Query(e.to_string()))?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| DbError::Query(e.to_string()))
}

/// One `releases_watchlist` row (the Tauri `releases::WatchItem` shape): a
/// followed/upcoming release. `kind` is `movie` | `tv` (the reference also
/// accepts `anime`); `release_date` is `YYYY-MM-DD` or empty ("TBA").
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WatchItem {
    pub kind: String,
    pub id: i64,
    pub title: String,
    pub poster_path: Option<String>,
    pub release_date: String,
    /// Reference `watched` flag: true when the row is on the user's watchlist.
    pub watched: bool,
    pub added_at: i64,
    pub notify: bool,
    pub notified: bool,
}

/// Rows of `releases_watchlist`, newest-added first (reference
/// `watchlist_list`). A hub.db whose releases feature was never opened has no
/// such table -> empty list (honest "nothing tracked yet"); the additive
/// `notify`/`notified` columns are tolerated when absent.
pub fn watchlist_rows(conn: &Connection) -> Result<Vec<WatchItem>, DbError> {
    let notify = if has_column(conn, "releases_watchlist", "notify") { "notify" } else { "0" };
    let notified = if has_column(conn, "releases_watchlist", "notified") { "notified" } else { "0" };
    let sql = format!(
        "SELECT kind, id, title, poster_path, release_date, watched, added_at, {notify}, {notified}
           FROM releases_watchlist
          ORDER BY added_at DESC, kind ASC, id ASC"
    );
    let mut stmt = match conn.prepare(&sql) {
        Ok(s) => s,
        Err(e) if e.to_string().contains("no such table") => return Ok(Vec::new()),
        Err(e) => return Err(DbError::Query(e.to_string())),
    };
    let rows = stmt
        .query_map([], |r| {
            Ok(WatchItem {
                kind: r.get(0)?,
                id: r.get(1)?,
                title: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                poster_path: r.get(3)?,
                release_date: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                watched: r.get::<_, Option<i64>>(5)?.unwrap_or(0) != 0,
                added_at: r.get::<_, Option<i64>>(6)?.unwrap_or(0),
                notify: r.get::<_, Option<i64>>(7)?.unwrap_or(0) != 0,
                notified: r.get::<_, Option<i64>>(8)?.unwrap_or(0) != 0,
            })
        })
        .map_err(|e| DbError::Query(e.to_string()))?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| DbError::Query(e.to_string()))
}

/// Art keys the poster tiles need: `library_items.path` (or a NEPU / URL row
/// path) -> TMDB image stem, read from the Tauri `poster_cache` /
/// `backdrop_cache` tables (`status = 'ok'` rows with a TMDB image URL only).
/// A hub.db that predates those tables yields empty maps (honest "no poster
/// yet"); the stem is the same key `galahub-core::poster_store` stores files
/// under (`posters/w342/<key>.jpg`, `posters/w780/<key>.jpg`).
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ArtKeys {
    pub posters: HashMap<String, String>,
    pub backdrops: HashMap<String, String>,
}

pub fn art_keys_by_path(conn: &Connection) -> Result<ArtKeys, DbError> {
    let mut out = ArtKeys::default();
    for (table, url_col, backdrop) in [
        ("poster_cache", "poster_url", false),
        ("backdrop_cache", "backdrop_url", true),
    ] {
        let sql = format!(
            "SELECT path, {url_col} FROM {table} WHERE status = 'ok' AND {url_col} IS NOT NULL ORDER BY path ASC"
        );
        let mut stmt = match conn.prepare(&sql) {
            Ok(s) => s,
            Err(e) if e.to_string().contains("no such table") => continue,
            Err(e) => return Err(DbError::Query(e.to_string())),
        };
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(|e| DbError::Query(e.to_string()))?;
        for row in rows {
            let (path, url) = row.map_err(|e| DbError::Query(e.to_string()))?;
            let Some(key) = crate::poster_store::key_from_url(&url) else { continue };
            let map = if backdrop { &mut out.backdrops } else { &mut out.posters };
            map.entry(path).or_insert(key);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE library_items (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                path TEXT NOT NULL UNIQUE,
                title TEXT NOT NULL,
                kind TEXT NOT NULL DEFAULT 'video',
                added_at INTEGER NOT NULL,
                last_played_at INTEGER
             );
             INSERT INTO library_items (path, title, kind, added_at) VALUES
               ('a.mp4', 'Older', 'video', 100),
               ('b.mkv', 'Newer', 'video', 200),
               ('c', 'NEPU row', 'nepu', 150);",
        )
        .unwrap();
        c
    }

    #[test]
    fn list_library_is_newest_first() {
        let c = fixture();
        let rows = list_library(&c).unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].title, "Newer");
        assert_eq!(rows[1].title, "NEPU row");
        assert_eq!(rows[2].title, "Older");
        assert_eq!(rows[0].last_played_at, None);
    }

    fn fixture_full() -> Connection {
        // Schema copied from E:/MediaHub/src-tauri/src/db.rs + connectors.rs
        // (`settings`), only the tables P2 reads.
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO settings (key, value) VALUES
               ('theme', 'ember'), ('autodl_cap_gb', '25'), ('alpha', 'raw-value');
             CREATE TABLE watch_history (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 source TEXT NOT NULL DEFAULT 'local',
                 title TEXT NOT NULL,
                 path TEXT NOT NULL,
                 duration_sec REAL NOT NULL DEFAULT 0,
                 position_sec REAL NOT NULL DEFAULT 0,
                 watched_at INTEGER NOT NULL,
                 completed INTEGER NOT NULL DEFAULT 0
             );
             INSERT INTO watch_history (source, title, path, duration_sec, position_sec, watched_at, completed) VALUES
               ('local', 'Old Film', 'a.mp4', 100.0, 20.0, 1000, 0),
               ('nepu', 'Ep 1', 'https://nepu/1', 1440.0, 1440.0, 3000, 1),
               ('local', 'Tie A', 'tie-a.mp4', 60.0, 5.0, 2000, 0),
               ('local', 'Tie B', 'tie-b.mp4', 60.0, 0.0, 2000, 0);",
        )
        .unwrap();
        c
    }

    #[test]
    fn settings_get_present_and_absent() {
        let c = fixture_full();
        assert_eq!(settings_get(&c, "theme").unwrap().as_deref(), Some("ember"));
        assert_eq!(settings_get(&c, "autodl_cap_gb").unwrap().as_deref(), Some("25"));
        assert_eq!(settings_get(&c, "nope").unwrap(), None);
    }

    #[test]
    fn settings_all_is_key_sorted_raw_map() {
        let c = fixture_full();
        let all = settings_all(&c).unwrap();
        let keys: Vec<&str> = all.keys().map(String::as_str).collect();
        assert_eq!(keys, vec!["alpha", "autodl_cap_gb", "theme"]);
        assert_eq!(all["alpha"], "raw-value");
    }

    #[test]
    fn settings_all_reads_null_value_as_empty() {
        // A nullable `value` column (the real Tauri schema has no NOT NULL
        // here): a NULL row must not break the whole settings read.
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT);
             INSERT INTO settings (key, value) VALUES ('a', '1'), ('nullable', NULL);",
        )
        .unwrap();
        let all = settings_all(&c).unwrap();
        assert_eq!(all.get("a").map(String::as_str), Some("1"));
        assert_eq!(all.get("nullable").map(String::as_str), Some(""));
    }

    #[test]
    fn missing_settings_table_is_an_honest_error() {
        let c = fixture(); // library_items only
        assert!(matches!(settings_get(&c, "x"), Err(DbError::Query(_))));
        assert!(matches!(settings_all(&c), Err(DbError::Query(_))));
    }

    #[test]
    fn history_is_newest_first_with_limit_and_id_tiebreak() {
        let c = fixture_full();
        let rows = list_history(&c, 10).unwrap();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].title, "Ep 1");
        assert_eq!(rows[1].title, "Tie B");
        assert_eq!(rows[2].title, "Tie A");
        assert_eq!(rows[3].title, "Old Film");
        assert!(rows[0].completed);
        assert_eq!(rows[0].duration_sec, 1440.0);
        assert_eq!(rows[0].position_sec, 1440.0);
        assert_eq!(rows[0].source, "nepu");
        assert!(!rows[3].completed);

        let top2 = list_history(&c, 2).unwrap();
        assert_eq!(top2.len(), 2);
        assert_eq!(top2[0].title, "Ep 1");
        assert_eq!(top2[1].title, "Tie B");
    }

    #[test]
    fn count_library_matches_rows() {
        let c = fixture();
        assert_eq!(count_library(&c).unwrap(), 3);
        let empty = Connection::open_in_memory().unwrap();
        empty
            .execute_batch(
                "CREATE TABLE library_items (id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE,
                 title TEXT NOT NULL, kind TEXT NOT NULL, added_at INTEGER NOT NULL, last_played_at INTEGER);",
            )
            .unwrap();
        assert_eq!(count_library(&empty).unwrap(), 0);
    }

    #[test]
    fn library_page_paging_and_search() {
        let c = fixture();
        // Newest-first: Newer (200), NEPU row (150), Older (100).
        let p1 = list_library_page(&c, 2, 0, None).unwrap();
        assert_eq!(p1.iter().map(|r| r.title.as_str()).collect::<Vec<_>>(), vec!["Newer", "NEPU row"]);
        let p2 = list_library_page(&c, 2, 2, None).unwrap();
        assert_eq!(p2.iter().map(|r| r.title.as_str()).collect::<Vec<_>>(), vec!["Older"]);
        let past_end = list_library_page(&c, 10, 10, None).unwrap();
        assert!(past_end.is_empty());

        // Case-insensitive title substring.
        let hit = list_library_page(&c, 10, 0, Some("nepu")).unwrap();
        assert_eq!(hit.len(), 1);
        assert_eq!(hit[0].title, "NEPU row");
        // Matches path too.
        let by_path = list_library_page(&c, 10, 0, Some("B.MKV")).unwrap();
        assert_eq!(by_path.len(), 1);
        assert_eq!(by_path[0].title, "Newer");
        // Whitespace/empty search = no filter; wildcard chars are literal.
        assert_eq!(list_library_page(&c, 10, 0, Some("   ")).unwrap().len(), 3);
        assert!(list_library_page(&c, 10, 0, Some("%")).unwrap().is_empty());
    }

    #[test]
    fn open_missing_file_is_an_honest_error() {
        let err = open_read_only(Path::new("Z:/definitely/missing/hub.db")).unwrap_err();
        assert!(matches!(err, DbError::Open(_)));
    }

    #[test]
    fn read_only_connection_refuses_writes() {
        let dir = std::env::temp_dir().join("galahub-gpui-test-ro");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(format!("hub-{}.db", std::process::id()));
        {
            let c = Connection::open(&p).unwrap();
            c.execute_batch(
                "CREATE TABLE library_items (id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE,
                 title TEXT NOT NULL, kind TEXT NOT NULL DEFAULT 'video',
                 added_at INTEGER NOT NULL, last_played_at INTEGER);",
            )
            .unwrap();
        }
        let ro = open_read_only(&p).unwrap();
        assert!(ro
            .execute("INSERT INTO library_items (path,title,added_at) VALUES ('x','x',1)", [])
            .is_err());
        drop(ro);
        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn favourite_is_read_and_missing_column_is_tolerated() {
        // Old schema: no `favourite` column at all -> all false, no error.
        let c = fixture();
        assert!(list_library(&c).unwrap().iter().all(|i| !i.favourite));
        assert!(list_library_page(&c, 10, 0, None).unwrap().iter().all(|i| !i.favourite));

        // Current schema: the column is read.
        let cur = Connection::open_in_memory().unwrap();
        cur.execute_batch(
            "CREATE TABLE library_items (id INTEGER PRIMARY KEY AUTOINCREMENT,
                path TEXT NOT NULL UNIQUE, title TEXT NOT NULL,
                kind TEXT NOT NULL DEFAULT 'video', added_at INTEGER NOT NULL,
                last_played_at INTEGER, favourite INTEGER NOT NULL DEFAULT 0);
             INSERT INTO library_items (path, title, kind, added_at, last_played_at, favourite) VALUES
               ('a.mp4', 'Starred', 'local', 10, NULL, 1),
               ('b.mp4', 'Plain', 'local', 20, 5, 0);",
        )
        .unwrap();
        let all = list_library(&cur).unwrap();
        assert_eq!(all[0].title, "Plain");
        assert!(!all[0].favourite);
        assert_eq!(all[1].title, "Starred");
        assert!(all[1].favourite);
        let page = list_library_page(&cur, 10, 0, Some("star")).unwrap();
        assert_eq!(page.len(), 1);
        assert!(page[0].favourite);
    }

    #[test]
    fn watch_progress_keeps_latest_row_per_path() {
        let c = fixture_full();
        let p = watch_progress(&c).unwrap();
        // 'a.mp4' has one row (20/100, incomplete).
        assert!((p["a.mp4"].fraction() - 0.2).abs() < 1e-6);
        assert!(p["a.mp4"].in_progress());
        // 'https://nepu/1' completed -> full, not in progress.
        assert!(p["https://nepu/1"].completed);
        assert_eq!(p["https://nepu/1"].fraction(), 1.0);
        assert!(!p["https://nepu/1"].in_progress());
        // tie-a / tie-b each present; tie-b has position 0 -> not started.
        assert!(p["tie-a.mp4"].in_progress());
        assert_eq!(p["tie-b.mp4"].fraction(), 0.0);
        assert!(!p["tie-b.mp4"].in_progress());
    }

    #[test]
    fn watch_progress_latest_wins_and_missing_table_is_empty() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE watch_history (id INTEGER PRIMARY KEY AUTOINCREMENT,
                source TEXT NOT NULL DEFAULT 'local', title TEXT NOT NULL, path TEXT NOT NULL,
                duration_sec REAL NOT NULL DEFAULT 0, position_sec REAL NOT NULL DEFAULT 0,
                watched_at INTEGER NOT NULL, completed INTEGER NOT NULL DEFAULT 0);
             INSERT INTO watch_history (title, path, duration_sec, position_sec, watched_at, completed) VALUES
               ('x', 'x.mp4', 100.0, 10.0, 100, 0),
               ('x', 'x.mp4', 100.0, 60.0, 200, 0),
               ('x', 'x.mp4', 100.0, 100.0, 50, 1);",
        )
        .unwrap();
        let p = watch_progress(&c).unwrap();
        assert_eq!(p.len(), 1);
        assert!((p["x.mp4"].fraction() - 0.6).abs() < 1e-6);

        // Missing table -> empty map, not an error.
        let bare = Connection::open_in_memory().unwrap();
        assert!(watch_progress(&bare).unwrap().is_empty());
    }

    fn rec_fixture() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE recommendations (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 title TEXT NOT NULL, reason TEXT NOT NULL,
                 source TEXT NOT NULL DEFAULT 'library',
                 poster TEXT, created_at INTEGER NOT NULL,
                 play_url TEXT, play_stream_id TEXT);
             INSERT INTO recommendations (title, reason, source, poster, created_at, play_url, play_stream_id) VALUES
               ('Old Pick', 'older run', 'tmdb', 'https://img/old.jpg', 1000, NULL, NULL),
               ('Top Pick', 'newest run first', 'taste', 'https://img/top.jpg', 2000, NULL, NULL),
               ('Second Pick', 'newest run second', 'nepu-release', NULL, 2000, 'https://nepu/x', '1574163');",
        )
        .unwrap();
        c
    }

    #[test]
    fn top_recommendation_is_newest_run_first_row() {
        let c = rec_fixture();
        let r = top_recommendation(&c).unwrap().unwrap();
        assert_eq!(r.title, "Top Pick");
        assert_eq!(r.source, "taste");
        assert_eq!(r.reason, "newest run first");
        assert_eq!(r.poster.as_deref(), Some("https://img/top.jpg"));
        assert_eq!(r.created_at, 2000);
        assert_eq!(r.play_url, None);
        assert_eq!(r.play_stream_id, None);
        // The NEPU-release row's play columns are read too.
        let c2 = Connection::open_in_memory().unwrap();
        c2.execute_batch(
            "CREATE TABLE recommendations (id INTEGER PRIMARY KEY, title TEXT NOT NULL, reason TEXT NOT NULL,
                source TEXT NOT NULL, poster TEXT, created_at INTEGER NOT NULL, play_url TEXT, play_stream_id TEXT);
             INSERT INTO recommendations VALUES (1, 'Release', 'why', 'nepu-release', NULL, 5, 'https://nepu/r', '99');",
        )
        .unwrap();
        let r = top_recommendation(&c2).unwrap().unwrap();
        assert_eq!(r.play_url.as_deref(), Some("https://nepu/r"));
        assert_eq!(r.play_stream_id.as_deref(), Some("99"));
    }

    #[test]
    fn top_recommendation_empty_or_missing_table_is_none() {
        let empty = Connection::open_in_memory().unwrap();
        assert!(top_recommendation(&empty).unwrap().is_none());
        empty
            .execute_batch(
                "CREATE TABLE recommendations (id INTEGER PRIMARY KEY, title TEXT NOT NULL, reason TEXT NOT NULL,
                    source TEXT NOT NULL, created_at INTEGER NOT NULL);",
            )
            .unwrap();
        assert!(top_recommendation(&empty).unwrap().is_none());
        // Old schema (no poster/play columns) still reads, with None extras.
        empty
            .execute_batch(
                "INSERT INTO recommendations (title, reason, source, created_at) VALUES ('Legacy', 'old db', 'library', 42);",
            )
            .unwrap();
        let r = top_recommendation(&empty).unwrap().unwrap();
        assert_eq!(r.title, "Legacy");
        assert_eq!(r.poster, None);
        assert_eq!(r.play_url, None);
        assert_eq!(r.play_stream_id, None);
    }

    #[test]
    fn recommendations_are_newest_run_first_with_id_tiebreak() {
        let c = rec_fixture();
        let rows = recommendations(&c).unwrap();
        // created_at DESC (2000, 2000, 1000), then id ASC within the run.
        assert_eq!(
            rows.iter().map(|r| r.title.as_str()).collect::<Vec<_>>(),
            vec!["Top Pick", "Second Pick", "Old Pick"]
        );
        assert_eq!(rows.iter().map(|r| r.id).collect::<Vec<_>>(), vec![2, 3, 1]);
        assert_eq!(rows[0].source, "taste");
        assert_eq!(rows[0].poster.as_deref(), Some("https://img/top.jpg"));
        // The NEPU-release row's play columns are read too.
        let rel = rows.iter().find(|r| r.title == "Second Pick").unwrap();
        assert_eq!(rel.play_url.as_deref(), Some("https://nepu/x"));
        assert_eq!(rel.play_stream_id.as_deref(), Some("1574163"));
        assert_eq!(rel.poster, None);
        assert_eq!(rows[2].created_at, 1000);
    }

    #[test]
    fn recommendations_tolerate_missing_optional_columns_and_missing_table() {
        // Old schema (no poster/play columns): still reads, with None extras.
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE recommendations (id INTEGER PRIMARY KEY, title TEXT NOT NULL,
                reason TEXT NOT NULL, source TEXT NOT NULL, created_at INTEGER NOT NULL);
             INSERT INTO recommendations VALUES (1, 'Legacy', 'old db', 'library', 42);",
        )
        .unwrap();
        let rows = recommendations(&c).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title, "Legacy");
        assert_eq!(rows[0].poster, None);
        assert_eq!(rows[0].play_url, None);
        assert_eq!(rows[0].play_stream_id, None);

        // Empty table -> empty Vec, not an error.
        let empty = Connection::open_in_memory().unwrap();
        empty
            .execute_batch(
                "CREATE TABLE recommendations (id INTEGER PRIMARY KEY, title TEXT NOT NULL,
                    reason TEXT NOT NULL, source TEXT NOT NULL, created_at INTEGER NOT NULL);",
            )
            .unwrap();
        assert!(recommendations(&empty).unwrap().is_empty());

        // No table at all -> honest empty Vec (same contract as top_recommendation).
        let bare = Connection::open_in_memory().unwrap();
        assert!(recommendations(&bare).unwrap().is_empty());
    }

    #[test]
    fn recommendations_broken_schema_is_an_honest_error() {
        // A table missing the required `title`/`reason` columns -> prepare fails.
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE recommendations (id INTEGER PRIMARY KEY, created_at INTEGER NOT NULL);
             INSERT INTO recommendations VALUES (1, 10);",
        )
        .unwrap();
        assert!(matches!(recommendations(&c), Err(DbError::Query(_))));
    }

    #[test]
    fn continue_watching_keeps_unfinished_newest_per_path() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE watch_history (id INTEGER PRIMARY KEY AUTOINCREMENT,
                source TEXT NOT NULL DEFAULT 'local', title TEXT NOT NULL, path TEXT NOT NULL,
                duration_sec REAL NOT NULL DEFAULT 0, position_sec REAL NOT NULL DEFAULT 0,
                watched_at INTEGER NOT NULL, completed INTEGER NOT NULL DEFAULT 0);
             INSERT INTO watch_history (source, title, path, duration_sec, position_sec, watched_at, completed) VALUES
               ('local', 'Mid Film', 'mid.mp4', 100.0, 40.0, 100, 0),
               ('local', 'Mid Film', 'mid.mp4', 100.0, 60.0, 200, 0),
               ('local', 'Done Film', 'done.mp4', 100.0, 100.0, 300, 1),
               ('local', 'Almost', 'almost.mp4', 100.0, 96.0, 400, 0),
               ('local', 'Reset', 'reset.mp4', 100.0, 50.0, 500, 0),
               ('local', 'Reset', 'reset.mp4', 100.0, 0.0, 600, 0),
               ('nepu', 'Ep 1', 'https://nepu/1', 1440.0, 300.0, 700, 0),
               ('local', 'Unknown length', 'stream.mkv', 0.0, 12.0, 50, 0);",
        )
        .unwrap();
        let rows = continue_watching(&c, 10).unwrap();
        let titles: Vec<&str> = rows.iter().map(|r| r.title.as_str()).collect();
        // Newest first; done/almost/reset(0) dropped; mid.mp4 keeps position 60.
        assert_eq!(titles, vec!["Ep 1", "Mid Film", "Unknown length"]);
        assert_eq!(rows[1].position_sec, 60.0);
        // Limit applies.
        assert_eq!(continue_watching(&c, 1).unwrap().len(), 1);
        assert!(continue_watching(&c, 0).unwrap().is_empty());
        // Missing table -> empty, not an error.
        let bare = Connection::open_in_memory().unwrap();
        assert!(continue_watching(&bare, 10).unwrap().is_empty());
    }

    #[test]
    fn source_speeds_reads_rows_or_is_empty_without_table() {
        let c = Connection::open_in_memory().unwrap();
        // No table yet -> honest empty list, not an error.
        assert!(source_speeds(&c).unwrap().is_empty());
        c.execute_batch(
            "CREATE TABLE source_speed (
                source TEXT NOT NULL,
                lane TEXT NOT NULL,
                ewma_mib_s REAL NOT NULL,
                samples INTEGER NOT NULL,
                last_probe INTEGER NOT NULL,
                fail_until INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (source, lane)
             );
             INSERT INTO source_speed VALUES
               ('movy', 'seattle', 4.7, 12, 1700000000, 0),
               ('cinejoy', 'polaris', 4.8, 30, 1700000100, 0),
               ('nepu', 'default', 0.57, 4, 1700000200, 1700000900);",
        )
        .unwrap();
        let rows = source_speeds(&c).unwrap();
        assert_eq!(rows.len(), 3);
        // Sorted by (source, lane).
        assert_eq!(
            rows.iter().map(|r| (r.source.as_str(), r.lane.as_str())).collect::<Vec<_>>(),
            vec![("cinejoy", "polaris"), ("movy", "seattle"), ("nepu", "default")]
        );
        assert_eq!(rows[0].ewma_mib_s, 4.8);
        assert_eq!(rows[0].samples, 30);
        assert_eq!(rows[2].fail_until, 1700000900);
    }

    #[test]
    fn source_speeds_tolerates_missing_fail_until_column() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE source_speed (
                source TEXT NOT NULL, lane TEXT NOT NULL, ewma_mib_s REAL NOT NULL,
                samples INTEGER NOT NULL, last_probe INTEGER NOT NULL,
                PRIMARY KEY (source, lane)
             );
             INSERT INTO source_speed VALUES ('cinejoy', 'polaris', 4.8, 30, 1700000100);",
        )
        .unwrap();
        let rows = source_speeds(&c).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].fail_until, 0);
    }

    #[test]
    fn watchlist_rows_reads_rows_or_is_empty_without_table() {
        let c = Connection::open_in_memory().unwrap();
        assert!(watchlist_rows(&c).unwrap().is_empty());
        c.execute_batch(
            "CREATE TABLE releases_watchlist (
                 kind TEXT NOT NULL, id INTEGER NOT NULL, title TEXT NOT NULL,
                 poster_path TEXT, release_date TEXT NOT NULL DEFAULT '',
                 watched INTEGER NOT NULL DEFAULT 1, added_at INTEGER NOT NULL,
                 notify INTEGER NOT NULL DEFAULT 0, notified INTEGER NOT NULL DEFAULT 0,
                 PRIMARY KEY (kind, id)
             );
             INSERT INTO releases_watchlist VALUES
               ('movie', 10, 'Old Film', '/a.jpg', '2026-12-25', 1, 100, 1, 0),
               ('tv', 20, 'Show S5', NULL, '2026-12-31', 0, 300, 0, 0),
               ('movie', 30, 'New Film', '/c.jpg', '', 1, 200, 1, 1);",
        )
        .unwrap();
        let rows = watchlist_rows(&c).unwrap();
        assert_eq!(rows.iter().map(|r| r.id).collect::<Vec<_>>(), vec![20, 30, 10]);
        let tv = &rows[0];
        assert_eq!((tv.kind.as_str(), tv.title.as_str(), tv.release_date.as_str()), ("tv", "Show S5", "2026-12-31"));
        assert!(!tv.watched && !tv.notify && tv.poster_path.is_none());
        let new = &rows[1];
        assert!(new.watched && new.notify && new.notified && new.release_date.is_empty());
        assert_eq!(rows[2].poster_path.as_deref(), Some("/a.jpg"));
    }

    #[test]
    fn watchlist_rows_tolerates_missing_notify_columns() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE releases_watchlist (
                 kind TEXT NOT NULL, id INTEGER NOT NULL, title TEXT NOT NULL,
                 poster_path TEXT, release_date TEXT NOT NULL DEFAULT '',
                 watched INTEGER NOT NULL DEFAULT 1, added_at INTEGER NOT NULL,
                 PRIMARY KEY (kind, id)
             );
             INSERT INTO releases_watchlist VALUES ('movie', 7, 'Bare', NULL, '2027-01-08', 1, 5);",
        )
        .unwrap();
        let rows = watchlist_rows(&c).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title, "Bare");
        assert!(!rows[0].notify && !rows[0].notified);
    }
    #[test]
    fn art_keys_map_ok_tmdb_rows_by_path_and_ignore_misses() {
        let c = Connection::open_in_memory().unwrap();
        // Empty / old hub.db: no cache tables -> honest empty maps.
        assert_eq!(art_keys_by_path(&c).unwrap(), ArtKeys::default());
        c.execute_batch(
            "CREATE TABLE poster_cache (path TEXT PRIMARY KEY, poster_url TEXT, title TEXT, status TEXT, updated_at INTEGER);
             CREATE TABLE backdrop_cache (path TEXT PRIMARY KEY, backdrop_url TEXT, title TEXT, status TEXT, updated_at INTEGER);
             INSERT INTO poster_cache VALUES
               ('nepu:1', 'https://image.tmdb.org/t/p/w342/kWZ7RkvFqxjgmSzveIF4NwOG9qW.jpg', 'A', 'ok', 10),
               ('nepu:2', 'https://image.tmdb.org/t/p/w342/q8IS76HrmnjwGAvMwcanxohNja4.jpg', 'B', 'miss', 11),
               ('nepu:3', NULL, 'C', 'ok', 12),
               ('nepu:4', 'https://example.com/w342/notmdb.jpg', 'D', 'ok', 13);
             INSERT INTO backdrop_cache VALUES
               ('nepu:1', 'https://image.tmdb.org/t/p/w780/abcDEF123.jpg', 'A', 'ok', 20),
               ('nepu:2', 'https://image.tmdb.org/t/p/w780/xyz987.jpg', 'B', 'blocked', 21);",
        )
        .unwrap();
        let keys = art_keys_by_path(&c).unwrap();
        assert_eq!(
            keys.posters.get("nepu:1").map(String::as_str),
            Some("kWZ7RkvFqxjgmSzveIF4NwOG9qW")
        );
        assert_eq!(keys.posters.len(), 1, "miss / NULL / non-TMDB rows are not art");
        assert!(keys.posters.get("nepu:4").is_none());
        assert_eq!(
            keys.backdrops.get("nepu:1").map(String::as_str),
            Some("abcDEF123")
        );
        assert_eq!(keys.backdrops.len(), 1, "blocked backdrops are not art");
    }
}
