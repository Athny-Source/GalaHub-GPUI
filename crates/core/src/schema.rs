//! hub.db bootstrap — create the reference schema on a fresh install.
//!
//! The Tauri app created `%APPDATA%/media-hub/hub.db` on first launch; the GPUI
//! port opens the same file read-only for its pages, so on a machine where the
//! Tauri app never ran (a fresh Linux install) there is simply no database yet
//! and every page honestly reports "cannot open database … does not exist".
//!
//! [`ensure_schema`] creates the tables the app reads/writes, matching the
//! Tauri reference schema (plus the columns the port's own modules use:
//! `library_items.favourite`, the recommender's `poster` / `play_url` /
//! `play_stream_id`, the watchlist's `notify` / `notified`). Every statement
//! is `CREATE TABLE IF NOT EXISTS` / `CREATE INDEX IF NOT EXISTS`, and the
//! per-module ensure helpers are idempotent too, so running it against an
//! existing (Windows) hub.db changes nothing.
//!
//! [`ensure_default_db`] opens (creating parent dirs) `paths::default_db_path()`
//! and applies the schema. The app calls it once at startup.

use std::path::Path;

use rusqlite::Connection;

/// Base tables: everything the Tauri app created at first launch.
const BASE_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS watch_history (
        id           INTEGER PRIMARY KEY AUTOINCREMENT,
        source       TEXT    NOT NULL DEFAULT 'local',
        title        TEXT    NOT NULL,
        path         TEXT    NOT NULL,
        duration_sec REAL    NOT NULL DEFAULT 0,
        position_sec REAL    NOT NULL DEFAULT 0,
        watched_at   INTEGER NOT NULL,
        completed    INTEGER NOT NULL DEFAULT 0
    );
    CREATE INDEX IF NOT EXISTS idx_watch_history_path ON watch_history(path);

    CREATE TABLE IF NOT EXISTS library_items (
        id             INTEGER PRIMARY KEY AUTOINCREMENT,
        path           TEXT    NOT NULL UNIQUE,
        title          TEXT    NOT NULL,
        kind           TEXT    NOT NULL DEFAULT 'video',
        added_at       INTEGER NOT NULL,
        last_played_at INTEGER,
        favourite      INTEGER NOT NULL DEFAULT 0
    );

    CREATE TABLE IF NOT EXISTS settings (
        key   TEXT PRIMARY KEY,
        value TEXT NOT NULL
    );

    CREATE TABLE IF NOT EXISTS recommendations (
        id             INTEGER PRIMARY KEY AUTOINCREMENT,
        title          TEXT    NOT NULL,
        reason         TEXT    NOT NULL,
        source         TEXT    NOT NULL DEFAULT 'library',
        poster         TEXT,
        created_at     INTEGER NOT NULL,
        play_url       TEXT,
        play_stream_id TEXT
    );

    CREATE TABLE IF NOT EXISTS dismissed_recommendations (
        norm_key     TEXT PRIMARY KEY,
        title        TEXT NOT NULL,
        dismissed_at INTEGER NOT NULL
    );

    CREATE TABLE IF NOT EXISTS releases_watchlist (
        kind         TEXT    NOT NULL,
        id           INTEGER NOT NULL,
        title        TEXT    NOT NULL,
        poster_path  TEXT,
        release_date TEXT    NOT NULL DEFAULT '',
        watched      INTEGER NOT NULL DEFAULT 1,
        added_at     INTEGER NOT NULL,
        notify       INTEGER NOT NULL DEFAULT 0,
        notified     INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (kind, id)
    );
";

/// Make sure `conn` carries every table the app needs. Idempotent.
pub fn ensure_schema(conn: &Connection) -> Result<(), String> {
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
    conn.execute_batch(BASE_SCHEMA)
        .map_err(|e| format!("init hub.db schema: {e}"))?;
    // Per-module schemas already ported in galahub-core.
    crate::arbitration::ensure_schema(conn)?;
    crate::autodl::ensure_schema(conn)?;
    crate::posters::ensure_schema(conn)?;
    crate::poster_store::ensure_schema(conn)?;
    crate::twitch::ensure_schema(conn)?;
    crate::iptv::init(conn)?;
    crate::playlists::init(conn)?;
    // Column migrations for hub.db files created before those columns existed.
    // ADD COLUMN errors when the column is already there — ignored on purpose.
    for sql in [
        "ALTER TABLE library_items ADD COLUMN favourite INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE recommendations ADD COLUMN poster TEXT",
        "ALTER TABLE recommendations ADD COLUMN play_url TEXT",
        "ALTER TABLE recommendations ADD COLUMN play_stream_id TEXT",
        "ALTER TABLE releases_watchlist ADD COLUMN notify INTEGER NOT NULL DEFAULT 0",
        "ALTER TABLE releases_watchlist ADD COLUMN notified INTEGER NOT NULL DEFAULT 0",
    ] {
        let _ = conn.execute(sql, []);
    }
    Ok(())
}

/// Open (creating if needed) an explicit database path and ensure its schema.
pub fn ensure_db_at(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create_dir_all {}: {e}", parent.display()))?;
        }
    }
    let conn = Connection::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let _ = conn.pragma_update(None, "journal_mode", "WAL");
    ensure_schema(&conn)
}

/// Ensure the default hub.db (`paths::default_db_path()`) exists with schema.
/// Returns the path so the caller can log/display it.
pub fn ensure_default_db() -> Result<std::path::PathBuf, String> {
    let path = crate::paths::default_db_path()?;
    ensure_db_at(&path)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db(tag: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!(
            "galahub-schema-{tag}-{}.db",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&p);
        p
    }

    #[test]
    fn fresh_db_gets_every_read_table_and_is_idempotent() {
        let p = temp_db("fresh");
        ensure_db_at(&p).unwrap();
        ensure_db_at(&p).unwrap();
        let conn = Connection::open(&p).unwrap();
        for t in [
            "watch_history",
            "library_items",
            "settings",
            "recommendations",
            "releases_watchlist",
            "source_speed",
            "poster_cache",
            "backdrop_cache",
            "poster_files",
            "twitch_favorites",
        ] {
            let n: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
                    [t],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(n, 1, "missing table {t}");
        }
        // And the ported readers now work against it.
        let _ = crate::db::open_read_only(&p).unwrap();
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn schema_keeps_existing_rows() {
        let p = temp_db("existing");
        {
            let c = Connection::open(&p).unwrap();
            ensure_schema(&c).unwrap();
            c.execute(
                "INSERT INTO library_items (path, title, kind, added_at) VALUES (?1, ?2, 'local', 1)",
                ["/media/x.mkv", "X"],
            )
            .unwrap();
        }
        ensure_db_at(&p).unwrap();
        let c = Connection::open(&p).unwrap();
        let n: i64 = c
            .query_row("SELECT COUNT(*) FROM library_items", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
        let _ = std::fs::remove_file(&p);
    }
}
