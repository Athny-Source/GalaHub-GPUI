//! Read-only snapshot reader for the existing hub.db (M0).
//!
//! The GPUI rework reads the Tauri app's database as-is. Writes are NOT done
//! here yet: opening read-only guarantees the port cannot corrupt the owner's
//! real library while the two apps coexist (see `docs/PORT-PLAN.md` — a write
//! story is a later, explicit milestone with a backup step).

use std::path::Path;

use rusqlite::{Connection, OpenFlags};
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

/// All library rows, newest first. A missing table is an honest error.
pub fn list_library(conn: &Connection) -> Result<Vec<LibraryItem>, DbError> {
    let mut stmt = conn
        .prepare(
            "SELECT id, path, title, kind, added_at, last_played_at \
             FROM library_items ORDER BY added_at DESC, id DESC",
        )
        .map_err(|e| DbError::Query(e.to_string()))?;
    let rows = stmt
        .query_map([], |r| {
            Ok(LibraryItem {
                id: r.get(0)?,
                path: r.get(1)?,
                title: r.get(2)?,
                kind: r.get(3)?,
                added_at: r.get(4)?,
                last_played_at: r.get(5)?,
            })
        })
        .map_err(|e| DbError::Query(e.to_string()))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|e| DbError::Query(e.to_string()))?);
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
}
