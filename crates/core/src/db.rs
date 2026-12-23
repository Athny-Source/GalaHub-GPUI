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
pub fn settings_all(conn: &Connection) -> Result<BTreeMap<String, String>, DbError> {
    let mut stmt = conn
        .prepare("SELECT key, value FROM settings ORDER BY key")
        .map_err(|e| DbError::Query(e.to_string()))?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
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
}

