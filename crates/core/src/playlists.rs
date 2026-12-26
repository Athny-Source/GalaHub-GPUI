//! Playlists — ordered queues mixing local files and URLs, exportable and
//! importable as JSON files.
//!
//! Tauri-free port of `E:/MediaHub/src-tauri/src/playlists.rs`. Every Tauri
//! command becomes a plain function taking an open `&Connection`, exactly like
//! [`crate::iptv`], so the GPUI shell opens one read-only connection to the
//! shared `hub.db` and calls straight in, and the write path opens one gated
//! connection via [`crate::writes::open_write_session`].
//!
//! Schema (created on first use via [`init`], additive to the existing db):
//!   playlists(id, name, created_at)
//!   playlist_items(id, playlist_id, position, path, title, kind)
//! where `kind` is `"local"` or `"url"`.
//!
//! Write gate: every INSERT/UPDATE/DELETE goes through the [`crate::writes`]
//! single door. The gated doors are [`create_playlist_gated`],
//! [`rename_playlist_gated`], [`add_to_playlist_gated`],
//! [`remove_from_playlist_gated`], [`move_playlist_item_gated`],
//! [`delete_playlist_gated`] and [`import_playlist_gated`]; each checks
//! [`crate::writes::WriteGate`], backs `hub.db` up once per session and sets a
//! busy timeout. The ungated `create_playlist` / `rename_playlist` /
//! `add_to_playlist` / `remove_from_playlist` / `move_playlist_item` /
//! `delete_playlist` / `import_playlist` entry points return [`WRITE_GATE_MSG`].
//! Reads ([`list_playlists`], [`list_playlist_items`], [`playlist_by_id`]) and
//! the export/play helpers (which write only JSON / `.m3u` files outside hub.db)
//! are ungated.
//!
//! `play_playlist` in the reference loaded a temporary `.m3u` into mpv; here the
//! mpv hand-off lives in the app shell, so the core exposes
//! [`build_playlist_m3u`] (pure) and [`prepare_playlist_play`] (writes the file
//! and returns its path for `loadfile`).

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::writes::{self, WriteGate};

/// Honest refusal returned by every *ungated* playlist write door. Writes only
/// pass through the `_gated` variants, which check [`writes::WriteGate`], take
/// the pre-write `hub.db.bak-<ts>` backup and set a busy timeout first.
pub const WRITE_GATE_MSG: &str =
    "playlist writes require the write gate (use create_playlist_gated / \
     rename_playlist_gated / add_to_playlist_gated / remove_from_playlist_gated / \
     move_playlist_item_gated / delete_playlist_gated / import_playlist_gated)";

/// Version stamped into exported JSON so the format can evolve.
pub const EXPORT_VERSION: u32 = 1;

/// The single playlist write door: refuse when the gate is closed, otherwise
/// set a 5 s busy timeout and (for a file-backed connection) take the backup the
/// `writes` module guarantees before the first mutation. An in-memory
/// connection has no file to back up, so the backup is skipped there.
fn gate_and_backup(conn: &Connection, gate: &WriteGate) -> Result<(), String> {
    if !gate.is_allowed() {
        return Err(WRITE_GATE_MSG.to_string());
    }
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
    if let Some(p) = conn.path().filter(|p| !p.is_empty()) {
        writes::backup_db(Path::new(p), writes::now_unix())
            .map_err(|e| format!("playlist backup: {e}"))?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Serialized row types
// ---------------------------------------------------------------------------

/// A playlist row plus its current item count (for the list view).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Playlist {
    pub id: i64,
    pub name: String,
    pub created_at: i64,
    pub count: i64,
}

/// One ordered entry in a playlist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaylistItem {
    pub id: i64,
    pub playlist_id: i64,
    pub position: i64,
    pub path: String,
    pub title: String,
    /// `"local"` or `"url"`.
    pub kind: String,
}

/// JSON export envelope (versioned so the format can evolve).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportFile {
    pub version: u32,
    pub name: String,
    pub items: Vec<ExportItem>,
}

/// One entry inside an [`ExportFile`] (no row ids — a playlist is portable).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportItem {
    pub path: String,
    pub title: String,
    pub kind: String,
}

// ---------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------

/// Derive a `kind` (`"url"` / `"local"`) from a path when the caller left it
/// blank — a scheme (`://`) marks a URL, everything else is a local file.
pub fn derive_kind(path: &str) -> &'static str {
    if path.contains("://") {
        "url"
    } else {
        "local"
    }
}

/// The stored title for an added item: the caller's title when non-blank, else
/// the path itself (reference `add_to_playlist` default).
pub fn clean_title(title: &str, path: &str) -> String {
    let t = title.trim();
    if t.is_empty() {
        path.trim().to_string()
    } else {
        t.to_string()
    }
}

/// Sanitize a playlist name into a filename stem (reference `file_stem`):
/// keep alphanumerics, spaces, `-` and `_`; anything else becomes `_`;
/// blank/absent falls back to `"playlist"`.
pub fn file_stem(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == ' ' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let t = s.trim();
    if t.is_empty() {
        "playlist".to_string()
    } else {
        t.to_string()
    }
}

/// The default export file name for a playlist (`"<stem>.json"`).
pub fn export_file_name(name: &str) -> String {
    format!("{}.json", file_stem(name))
}

/// Reorder an ordered id list by moving `item_id` to `new_position`
/// (clamped to `0..=len-1`), returning the new order. `None` when `item_id` is
/// not in the list. Pure — the SQL `move_playlist_item` uses it for its target.
pub fn reordered(ids: &[i64], item_id: i64, new_position: i64) -> Option<Vec<i64>> {
    let cur = ids.iter().position(|&x| x == item_id)?;
    let mut v = ids.to_vec();
    v.remove(cur);
    let dst = new_position.clamp(0, v.len() as i64) as usize;
    v.insert(dst, item_id);
    Some(v)
}

/// Build the mpv `.m3u` text for a playlist. Every item's title has CR/LF
/// stripped (an unescaped newline would break the `#EXTINF` line).
pub fn build_playlist_m3u(items: &[PlaylistItem]) -> String {
    let mut m3u = String::from("#EXTM3U\n");
    for it in items {
        let title = it.title.replace(['\r', '\n'], " ");
        m3u.push_str(&format!("#EXTINF:-1,{title}\n{}\n", it.path));
    }
    m3u
}

/// Serialize a playlist + its items to pretty JSON (reference JSON shape).
pub fn export_json(pl: &Playlist, items: &[PlaylistItem]) -> Result<String, String> {
    let export = ExportFile {
        version: EXPORT_VERSION,
        name: pl.name.clone(),
        items: items
            .iter()
            .map(|it| ExportItem {
                path: it.path.clone(),
                title: it.title.clone(),
                kind: it.kind.clone(),
            })
            .collect(),
    };
    serde_json::to_string_pretty(&export).map_err(|e| format!("serialize playlist: {e}"))
}

/// Parse an exported playlist JSON body. Blank/absent item kinds are derived
/// from the path so a hand-written file still imports cleanly.
pub fn parse_export_json(raw: &str) -> Result<ExportFile, String> {
    let mut parsed: ExportFile =
        serde_json::from_str(raw).map_err(|e| format!("parse playlist JSON: {e}"))?;
    if parsed.name.trim().is_empty() {
        parsed.name = "Imported playlist".to_string();
    }
    for it in &mut parsed.items {
        if it.kind.trim().is_empty() {
            it.kind = derive_kind(&it.path).to_string();
        }
    }
    Ok(parsed)
}

// ---------------------------------------------------------------------------
// DB helpers
// ---------------------------------------------------------------------------

fn now_secs() -> i64 {
    writes::now_unix()
}

/// Create the playlists schema (idempotent — `CREATE TABLE IF NOT EXISTS`). Call
/// once on startup with an open connection to hub.db (see
/// [`crate::schema::ensure_schema`]).
pub fn init(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "PRAGMA foreign_keys = ON;

         CREATE TABLE IF NOT EXISTS playlists (
             id         INTEGER PRIMARY KEY AUTOINCREMENT,
             name       TEXT    NOT NULL,
             created_at INTEGER NOT NULL
         );

         CREATE TABLE IF NOT EXISTS playlist_items (
             id          INTEGER PRIMARY KEY AUTOINCREMENT,
             playlist_id INTEGER NOT NULL,
             position    INTEGER NOT NULL,
             path        TEXT    NOT NULL,
             title       TEXT    NOT NULL,
             kind        TEXT    NOT NULL DEFAULT 'local',
             FOREIGN KEY (playlist_id) REFERENCES playlists(id) ON DELETE CASCADE
         );

         CREATE INDEX IF NOT EXISTS idx_playlist_items_playlist
             ON playlist_items(playlist_id, position);",
    )
    .map_err(|e| format!("init playlists schema: {e}"))?;
    Ok(())
}

/// Re-number a playlist's items to `0..n` in their current order (reference
/// `resequence`).
fn resequence(conn: &Connection, playlist_id: i64) -> Result<(), String> {
    let ids = item_ids(conn, playlist_id)?;
    for (i, id) in ids.iter().enumerate() {
        conn.execute(
            "UPDATE playlist_items SET position = ?1 WHERE id = ?2",
            params![i as i64, id],
        )
        .map_err(|e| format!("resequence update: {e}"))?;
    }
    Ok(())
}

/// The ordered item ids of a playlist.
fn item_ids(conn: &Connection, playlist_id: i64) -> Result<Vec<i64>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id FROM playlist_items
              WHERE playlist_id = ?1
              ORDER BY position ASC, id ASC",
        )
        .map_err(|e| format!("item_ids prepare: {e}"))?;
    let rows = stmt
        .query_map(params![playlist_id], |r| r.get::<_, i64>(0))
        .map_err(|e| format!("item_ids query: {e}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("item_ids rows: {e}"))
}

/// One playlist row with its live item count, or `None` when absent (or when
/// the hub.db predates the playlists tables).
pub fn playlist_by_id(conn: &Connection, id: i64) -> Result<Option<Playlist>, String> {
    let res = conn
        .query_row(
            "SELECT p.id, p.name, p.created_at,
                    (SELECT COUNT(*) FROM playlist_items i WHERE i.playlist_id = p.id)
               FROM playlists p
              WHERE p.id = ?1",
            params![id],
            |r| {
                Ok(Playlist {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    created_at: r.get(2)?,
                    count: r.get(3)?,
                })
            },
        )
        .optional();
    match res {
        Ok(v) => Ok(v),
        Err(e) if is_no_such_table(&e) => Ok(None),
        Err(e) => Err(format!("playlist_by_id: {e}")),
    }
}

/// Read helpers tolerate a hub.db without the playlists tables (a fresh Linux
/// install predating the port) by reporting an honest empty result rather than
/// an error page.
fn is_no_such_table(e: &rusqlite::Error) -> bool {
    e.to_string().contains("no such table")
}

// ---------------------------------------------------------------------------
// Reads
// ---------------------------------------------------------------------------

/// List every playlist, newest first, each with its item count.
pub fn list_playlists(conn: &Connection) -> Result<Vec<Playlist>, String> {
    let mut stmt = match conn.prepare(
        "SELECT p.id, p.name, p.created_at,
                (SELECT COUNT(*) FROM playlist_items i WHERE i.playlist_id = p.id)
           FROM playlists p
          ORDER BY p.created_at DESC, p.id DESC",
    ) {
        Ok(s) => s,
        Err(e) if is_no_such_table(&e) => return Ok(Vec::new()),
        Err(e) => return Err(format!("list_playlists prepare: {e}")),
    };
    let rows = stmt
        .query_map([], |r| {
            Ok(Playlist {
                id: r.get(0)?,
                name: r.get(1)?,
                created_at: r.get(2)?,
                count: r.get(3)?,
            })
        })
        .map_err(|e| format!("list_playlists query: {e}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("list_playlists rows: {e}"))
}

/// List a playlist's items in order (position, then id).
pub fn list_playlist_items(conn: &Connection, id: i64) -> Result<Vec<PlaylistItem>, String> {
    let mut stmt = match conn.prepare(
        "SELECT id, playlist_id, position, path, title, kind
           FROM playlist_items
          WHERE playlist_id = ?1
          ORDER BY position ASC, id ASC",
    ) {
        Ok(s) => s,
        Err(e) if is_no_such_table(&e) => return Ok(Vec::new()),
        Err(e) => return Err(format!("list_playlist_items prepare: {e}")),
    };
    let rows = stmt
        .query_map(params![id], |r| {
            Ok(PlaylistItem {
                id: r.get(0)?,
                playlist_id: r.get(1)?,
                position: r.get(2)?,
                path: r.get(3)?,
                title: r.get(4)?,
                kind: r.get(5)?,
            })
        })
        .map_err(|e| format!("list_playlist_items query: {e}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("list_playlist_items rows: {e}"))
}

// ---------------------------------------------------------------------------
// Gated writes
// ---------------------------------------------------------------------------

/// Create a playlist with `name` (trimmed; blank is refused).
///
/// **Ungated — writes nothing.** Use [`create_playlist_gated`].
pub fn create_playlist(_conn: &Connection, _name: String) -> Result<Playlist, String> {
    Err(WRITE_GATE_MSG.to_string())
}

/// Gated [`create_playlist`] — the only door that may INSERT a playlist row.
pub fn create_playlist_gated(
    conn: &Connection,
    gate: &WriteGate,
    name: &str,
) -> Result<Playlist, String> {
    gate_and_backup(conn, gate)?;
    let name = name.trim().to_string();
    if name.is_empty() {
        return Err("playlist name is empty".into());
    }
    init(conn)?;
    let created_at = now_secs();
    conn.execute(
        "INSERT INTO playlists (name, created_at) VALUES (?1, ?2)",
        params![name, created_at],
    )
    .map_err(|e| format!("create_playlist: {e}"))?;
    let id = conn.last_insert_rowid();
    Ok(Playlist { id, name, created_at, count: 0 })
}

/// Rename a playlist (trimmed; blank is refused).
///
/// **Ungated — writes nothing.** Use [`rename_playlist_gated`].
pub fn rename_playlist(_conn: &Connection, _id: i64, _name: String) -> Result<(), String> {
    Err(WRITE_GATE_MSG.to_string())
}

/// Gated [`rename_playlist`].
pub fn rename_playlist_gated(
    conn: &Connection,
    gate: &WriteGate,
    id: i64,
    name: &str,
) -> Result<(), String> {
    gate_and_backup(conn, gate)?;
    let name = name.trim().to_string();
    if name.is_empty() {
        return Err("playlist name is empty".into());
    }
    if playlist_by_id(conn, id)?.is_none() {
        return Err(format!("playlist {id} not found"));
    }
    conn.execute(
        "UPDATE playlists SET name = ?1 WHERE id = ?2",
        params![name, id],
    )
    .map_err(|e| format!("rename_playlist: {e}"))?;
    Ok(())
}

/// Append an item to a playlist (`kind` is derived when blank).
///
/// **Ungated — writes nothing.** Use [`add_to_playlist_gated`].
pub fn add_to_playlist(
    _conn: &Connection,
    _id: i64,
    _path: String,
    _title: String,
    _kind: String,
) -> Result<PlaylistItem, String> {
    Err(WRITE_GATE_MSG.to_string())
}

/// Gated [`add_to_playlist`].
pub fn add_to_playlist_gated(
    conn: &Connection,
    gate: &WriteGate,
    id: i64,
    path: &str,
    title: &str,
    kind: &str,
) -> Result<PlaylistItem, String> {
    gate_and_backup(conn, gate)?;
    let path = path.trim().to_string();
    if path.is_empty() {
        return Err("path is empty".into());
    }
    let title = clean_title(title, &path);
    let kind = if kind.trim().is_empty() {
        derive_kind(&path).to_string()
    } else {
        kind.trim().to_string()
    };
    if playlist_by_id(conn, id)?.is_none() {
        return Err(format!("playlist {id} not found"));
    }
    let next_pos: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(position), -1) + 1 FROM playlist_items WHERE playlist_id = ?1",
            params![id],
            |r| r.get(0),
        )
        .map_err(|e| format!("add_to_playlist pos: {e}"))?;
    conn.execute(
        "INSERT INTO playlist_items (playlist_id, position, path, title, kind)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![id, next_pos, path, title, kind],
    )
    .map_err(|e| format!("add_to_playlist insert: {e}"))?;
    let item_id = conn.last_insert_rowid();
    Ok(PlaylistItem {
        id: item_id,
        playlist_id: id,
        position: next_pos,
        path,
        title,
        kind,
    })
}

/// Remove one item and re-number the rest.
///
/// **Ungated — writes nothing.** Use [`remove_from_playlist_gated`].
pub fn remove_from_playlist(
    _conn: &Connection,
    _playlist_id: i64,
    _item_id: i64,
) -> Result<(), String> {
    Err(WRITE_GATE_MSG.to_string())
}

/// Gated [`remove_from_playlist`].
pub fn remove_from_playlist_gated(
    conn: &Connection,
    gate: &WriteGate,
    playlist_id: i64,
    item_id: i64,
) -> Result<(), String> {
    gate_and_backup(conn, gate)?;
    let n = conn
        .execute(
            "DELETE FROM playlist_items WHERE playlist_id = ?1 AND id = ?2",
            params![playlist_id, item_id],
        )
        .map_err(|e| format!("remove_from_playlist: {e}"))?;
    if n == 0 {
        return Err(format!("item {item_id} not in playlist {playlist_id}"));
    }
    resequence(conn, playlist_id)
}

/// Move one item to `new_position` (clamped).
///
/// **Ungated — writes nothing.** Use [`move_playlist_item_gated`].
pub fn move_playlist_item(
    _conn: &Connection,
    _playlist_id: i64,
    _item_id: i64,
    _new_position: i64,
) -> Result<(), String> {
    Err(WRITE_GATE_MSG.to_string())
}

/// Gated [`move_playlist_item`].
pub fn move_playlist_item_gated(
    conn: &Connection,
    gate: &WriteGate,
    playlist_id: i64,
    item_id: i64,
    new_position: i64,
) -> Result<(), String> {
    gate_and_backup(conn, gate)?;
    let ids = item_ids(conn, playlist_id)?;
    let order = reordered(&ids, item_id, new_position)
        .ok_or_else(|| format!("item {item_id} not in playlist {playlist_id}"))?;
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| format!("move tx: {e}"))?;
    for (i, id) in order.iter().enumerate() {
        tx.execute(
            "UPDATE playlist_items SET position = ?1 WHERE id = ?2",
            params![i as i64, id],
        )
        .map_err(|e| format!("move update: {e}"))?;
    }
    tx.commit().map_err(|e| format!("move commit: {e}"))?;
    Ok(())
}

/// Delete a playlist and all its items.
///
/// **Ungated — writes nothing.** Use [`delete_playlist_gated`].
pub fn delete_playlist(_conn: &Connection, _id: i64) -> Result<(), String> {
    Err(WRITE_GATE_MSG.to_string())
}

/// Gated [`delete_playlist`]. Items are removed explicitly first so this is
/// correct even when FK enforcement is off.
pub fn delete_playlist_gated(conn: &Connection, gate: &WriteGate, id: i64) -> Result<(), String> {
    gate_and_backup(conn, gate)?;
    conn.execute(
        "DELETE FROM playlist_items WHERE playlist_id = ?1",
        params![id],
    )
    .map_err(|e| format!("delete items: {e}"))?;
    conn.execute("DELETE FROM playlists WHERE id = ?1", params![id])
        .map_err(|e| format!("delete playlist: {e}"))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Export / import
// ---------------------------------------------------------------------------

/// Write a playlist to `dest` as JSON. Touches no hub.db row, so it is ungated.
/// Returns the path written.
pub fn export_playlist(conn: &Connection, id: i64, dest: &Path) -> Result<PathBuf, String> {
    let pl = playlist_by_id(conn, id)?.ok_or_else(|| format!("playlist {id} not found"))?;
    let items = list_playlist_items(conn, id)?;
    let json = export_json(&pl, &items)?;
    if let Some(parent) = dest.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
    }
    std::fs::write(dest, json).map_err(|e| format!("write {}: {e}", dest.display()))?;
    Ok(dest.to_path_buf())
}

/// Import a playlist from a JSON file written by [`export_playlist`] (or any
/// compatible file). Creates a new playlist with the file's items.
///
/// **Ungated — writes nothing.** Use [`import_playlist_gated`].
pub fn import_playlist(_conn: &Connection, _path: &Path) -> Result<Playlist, String> {
    Err(WRITE_GATE_MSG.to_string())
}

/// Gated [`import_playlist`] — the only door that may INSERT an imported
/// playlist into hub.db.
pub fn import_playlist_gated(
    conn: &Connection,
    gate: &WriteGate,
    path: &Path,
) -> Result<Playlist, String> {
    gate_and_backup(conn, gate)?;
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    let parsed = parse_export_json(&raw)?;
    init(conn)?;
    let name = parsed.name.clone();
    let created_at = now_secs();
    conn.execute(
        "INSERT INTO playlists (name, created_at) VALUES (?1, ?2)",
        params![name, created_at],
    )
    .map_err(|e| format!("import playlist insert: {e}"))?;
    let id = conn.last_insert_rowid();
    for (i, it) in parsed.items.iter().enumerate() {
        conn.execute(
            "INSERT INTO playlist_items (playlist_id, position, path, title, kind)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, i as i64, it.path, it.title, it.kind],
        )
        .map_err(|e| format!("import item {i}: {e}"))?;
    }
    Ok(Playlist {
        id,
        name,
        created_at,
        count: parsed.items.len() as i64,
    })
}

// ---------------------------------------------------------------------------
// Playback hand-off
// ---------------------------------------------------------------------------

/// Write an mpv `.m3u` for the playlist under `dir` and return its path so the
/// app shell can `loadfile` it (Next/Prev then work natively). Touches no hub.db
/// row, so it is ungated. Errors honestly on an unknown or empty playlist.
pub fn prepare_playlist_play(conn: &Connection, id: i64, dir: &Path) -> Result<PathBuf, String> {
    if playlist_by_id(conn, id)?.is_none() {
        return Err(format!("playlist {id} not found"));
    }
    let items = list_playlist_items(conn, id)?;
    if items.is_empty() {
        return Err("playlist is empty".into());
    }
    let m3u = build_playlist_m3u(&items);
    std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let m3u_path = dir.join(format!("playlist_{id}.m3u"));
    std::fs::write(&m3u_path, m3u).map_err(|e| format!("write {}: {e}", m3u_path.display()))?;
    Ok(m3u_path)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_path(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "galahub_playlists_{tag}_{}_{}",
            std::process::id(),
            nanos
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("hub.db")
    }

    fn open(path: &Path) -> Connection {
        let c = Connection::open(path).unwrap();
        init(&c).unwrap();
        c
    }

    #[test]
    fn derive_kind_and_clean_title_are_pure() {
        assert_eq!(derive_kind("https://y/x"), "url");
        assert_eq!(derive_kind("http://y/x"), "url");
        assert_eq!(derive_kind("/media/a.mkv"), "local");
        assert_eq!(derive_kind("C:/media/a.mkv"), "local");
        assert_eq!(clean_title("", "/media/a.mkv"), "/media/a.mkv");
        assert_eq!(clean_title("  ", "https://y/x"), "https://y/x");
        assert_eq!(clean_title("Real Title", "/media/a.mkv"), "Real Title");
        assert_eq!(clean_title("  Trimmed  ", "x"), "Trimmed");
    }

    #[test]
    fn file_stem_matches_the_reference() {
        assert_eq!(file_stem("My Mix"), "My Mix");
        assert_eq!(file_stem("a/b:c*d"), "a_b_c_d");
        assert_eq!(file_stem("  "), "playlist");
        assert_eq!(file_stem(""), "playlist");
        assert_eq!(export_file_name("Road Trip"), "Road Trip.json");
        assert_eq!(export_file_name(""), "playlist.json");
    }

    #[test]
    fn reordered_moves_and_clamps() {
        let ids = [10, 20, 30, 40];
        assert_eq!(reordered(&ids, 30, 0), Some(vec![30, 10, 20, 40]));
        assert_eq!(reordered(&ids, 10, 3), Some(vec![20, 30, 40, 10]));
        // Out-of-range target clamps to the end / start.
        assert_eq!(reordered(&ids, 20, 99), Some(vec![10, 30, 40, 20]));
        assert_eq!(reordered(&ids, 20, -5), Some(vec![20, 10, 30, 40]));
        // A no-op move preserves order.
        assert_eq!(reordered(&ids, 20, 1), Some(vec![10, 20, 30, 40]));
        assert_eq!(reordered(&ids, 999, 0), None);
    }

    #[test]
    fn build_m3u_strips_newlines_and_keeps_order() {
        let items = vec![
            PlaylistItem { id: 1, playlist_id: 1, position: 0, path: "/a.mkv".into(), title: "A\nB".into(), kind: "local".into() },
            PlaylistItem { id: 2, playlist_id: 1, position: 1, path: "https://y/x".into(), title: "Stream".into(), kind: "url".into() },
        ];
        let m3u = build_playlist_m3u(&items);
        assert_eq!(
            m3u,
            "#EXTM3U\n#EXTINF:-1,A B\n/a.mkv\n#EXTINF:-1,Stream\nhttps://y/x\n"
        );
        assert_eq!(build_playlist_m3u(&[]), "#EXTM3U\n");
    }

    #[test]
    fn export_json_round_trips_through_parse() {
        let pl = Playlist { id: 7, name: "Mix".into(), created_at: 100, count: 2 };
        let items = vec![
            PlaylistItem { id: 1, playlist_id: 7, position: 0, path: "/a.mkv".into(), title: "A".into(), kind: "local".into() },
            PlaylistItem { id: 2, playlist_id: 7, position: 1, path: "https://y/x".into(), title: "S".into(), kind: "url".into() },
        ];
        let json = export_json(&pl, &items).unwrap();
        let parsed = parse_export_json(&json).unwrap();
        assert_eq!(parsed.version, EXPORT_VERSION);
        assert_eq!(parsed.name, "Mix");
        assert_eq!(parsed.items.len(), 2);
        assert_eq!(parsed.items[0], ExportItem { path: "/a.mkv".into(), title: "A".into(), kind: "local".into() });
        assert_eq!(parsed.items[1].kind, "url");
    }

    #[test]
    fn parse_fills_blank_name_and_kind() {
        let raw = r#"{"version":1,"name":"  ","items":[{"path":"/x.mkv","title":"X","kind":""},{"path":"https://y","title":"Y","kind":"url"}]}"#;
        let parsed = parse_export_json(raw).unwrap();
        assert_eq!(parsed.name, "Imported playlist");
        assert_eq!(parsed.items[0].kind, "local");
        assert_eq!(parsed.items[1].kind, "url");
        assert!(parse_export_json("not json").is_err());
    }

    #[test]
    fn create_list_add_and_count_round_trip() {
        let path = temp_path("round");
        let conn = open(&path);

        let pl = create_playlist_gated(&conn, &WriteGate::Allowed, "  My Mix  ").unwrap();
        assert_eq!(pl.name, "My Mix");
        assert_eq!(pl.count, 0);

        let it = add_to_playlist_gated(&conn, &WriteGate::Allowed, pl.id, "/media/a.mkv", "", "").unwrap();
        assert_eq!(it.position, 0);
        assert_eq!(it.title, "/media/a.mkv");
        assert_eq!(it.kind, "local");
        let it2 = add_to_playlist_gated(&conn, &WriteGate::Allowed, pl.id, "https://y/x", "", "url").unwrap();
        assert_eq!(it2.position, 1);
        let it3 = add_to_playlist_gated(&conn, &WriteGate::Allowed, pl.id, "/media/b.mkv", "B", "local").unwrap();
        assert_eq!(it3.position, 2);
        assert_eq!(it3.title, "B");

        let lists = list_playlists(&conn).unwrap();
        assert_eq!(lists.len(), 1);
        assert_eq!(lists[0].count, 3);
        assert_eq!(list_playlist_items(&conn, pl.id).unwrap().len(), 3);

        // Unknown playlist is refused.
        assert!(add_to_playlist_gated(&conn, &WriteGate::Allowed, 999, "/x", "", "").is_err());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn remove_resequences_and_move_reorders() {
        let path = temp_path("move");
        let conn = open(&path);
        let pl = create_playlist_gated(&conn, &WriteGate::Allowed, "P").unwrap();
        let a = add_to_playlist_gated(&conn, &WriteGate::Allowed, pl.id, "/a", "", "").unwrap();
        let b = add_to_playlist_gated(&conn, &WriteGate::Allowed, pl.id, "/b", "", "").unwrap();
        let c = add_to_playlist_gated(&conn, &WriteGate::Allowed, pl.id, "/c", "", "").unwrap();

        // Move c to the top.
        move_playlist_item_gated(&conn, &WriteGate::Allowed, pl.id, c.id, 0).unwrap();
        let paths: Vec<String> = list_playlist_items(&conn, pl.id).unwrap().into_iter().map(|i| i.path).collect();
        assert_eq!(paths, ["/c", "/a", "/b"]);
        // Positions are contiguous 0..n.
        let pos: Vec<i64> = list_playlist_items(&conn, pl.id).unwrap().into_iter().map(|i| i.position).collect();
        assert_eq!(pos, [0, 1, 2]);

        // Remove the middle item; the rest re-number.
        remove_from_playlist_gated(&conn, &WriteGate::Allowed, pl.id, a.id).unwrap();
        let items = list_playlist_items(&conn, pl.id).unwrap();
        assert_eq!(items.iter().map(|i| i.path.clone()).collect::<Vec<_>>(), ["/c", "/b"]);
        assert_eq!(items.iter().map(|i| i.position).collect::<Vec<_>>(), [0, 1]);
        assert_eq!(list_playlists(&conn).unwrap()[0].count, 2);

        // Removing an absent item errors.
        assert!(remove_from_playlist_gated(&conn, &WriteGate::Allowed, pl.id, b.id).is_ok());
        assert!(remove_from_playlist_gated(&conn, &WriteGate::Allowed, pl.id, b.id).is_err());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn rename_and_delete() {
        let path = temp_path("renamedel");
        let conn = open(&path);
        let pl = create_playlist_gated(&conn, &WriteGate::Allowed, "Old").unwrap();
        add_to_playlist_gated(&conn, &WriteGate::Allowed, pl.id, "/a", "", "").unwrap();

        rename_playlist_gated(&conn, &WriteGate::Allowed, pl.id, "New").unwrap();
        assert_eq!(playlist_by_id(&conn, pl.id).unwrap().unwrap().name, "New");
        assert!(rename_playlist_gated(&conn, &WriteGate::Allowed, pl.id, "  ").is_err());
        assert!(rename_playlist_gated(&conn, &WriteGate::Allowed, 999, "X").is_err());

        delete_playlist_gated(&conn, &WriteGate::Allowed, pl.id).unwrap();
        assert!(playlist_by_id(&conn, pl.id).unwrap().is_none());
        assert!(list_playlists(&conn).unwrap().is_empty());
        let items: i64 = conn
            .query_row("SELECT COUNT(*) FROM playlist_items", [], |r| r.get(0))
            .unwrap();
        assert_eq!(items, 0, "items cascade-deleted");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn export_writes_file_and_import_reads_it_back() {
        let path = temp_path("export");
        let conn = open(&path);
        let pl = create_playlist_gated(&conn, &WriteGate::Allowed, "Road Trip").unwrap();
        add_to_playlist_gated(&conn, &WriteGate::Allowed, pl.id, "/a.mkv", "A", "").unwrap();
        add_to_playlist_gated(&conn, &WriteGate::Allowed, pl.id, "https://y/x", "", "").unwrap();

        let dest = path.parent().unwrap().join("out").join(export_file_name("Road Trip"));
        let written = export_playlist(&conn, pl.id, &dest).unwrap();
        assert_eq!(written, dest);
        assert!(dest.is_file());

        // Import creates a new playlist with the same items.
        let imported = import_playlist_gated(&conn, &WriteGate::Allowed, &dest).unwrap();
        assert_ne!(imported.id, pl.id);
        assert_eq!(imported.name, "Road Trip");
        assert_eq!(imported.count, 2);
        let items = list_playlist_items(&conn, imported.id).unwrap();
        assert_eq!(items.iter().map(|i| i.path.clone()).collect::<Vec<_>>(), ["/a.mkv", "https://y/x"]);
        assert_eq!(items[1].kind, "url");
        assert_eq!(list_playlists(&conn).unwrap().len(), 2);

        assert!(export_playlist(&conn, 999, &dest).is_err());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn prepare_play_play_writes_m3u() {
        let path = temp_path("play");
        let conn = open(&path);
        let pl = create_playlist_gated(&conn, &WriteGate::Allowed, "P").unwrap();
        // Nothing to play on an empty playlist.
        assert!(prepare_playlist_play(&conn, pl.id, path.parent().unwrap()).is_err());
        add_to_playlist_gated(&conn, &WriteGate::Allowed, pl.id, "/a.mkv", "A", "").unwrap();
        let m3u = prepare_playlist_play(&conn, pl.id, path.parent().unwrap()).unwrap();
        assert!(m3u.is_file());
        let body = std::fs::read_to_string(&m3u).unwrap();
        assert!(body.starts_with("#EXTM3U\n"));
        assert!(body.contains("/a.mkv"));
        assert!(prepare_playlist_play(&conn, 999, path.parent().unwrap()).is_err());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn ungated_doors_refuse_and_gate_closed_writes_nothing() {
        let path = temp_path("gate");
        let conn = open(&path);
        // Every ungated door refuses with the write-gate message.
        assert!(create_playlist(&conn, "X".into()).unwrap_err().contains("write gate"));
        assert!(rename_playlist(&conn, 1, "X".into()).unwrap_err().contains("write gate"));
        assert!(add_to_playlist(&conn, 1, "/x".into(), "".into(), "".into())
            .unwrap_err()
            .contains("write gate"));
        assert!(remove_from_playlist(&conn, 1, 1).unwrap_err().contains("write gate"));
        assert!(move_playlist_item(&conn, 1, 1, 0).unwrap_err().contains("write gate"));
        assert!(delete_playlist(&conn, 1).unwrap_err().contains("write gate"));
        assert!(import_playlist(&conn, &path).unwrap_err().contains("write gate"));

        // Gate closed: the gated doors refuse and write nothing.
        assert!(create_playlist_gated(&conn, &WriteGate::Disabled, "X").is_err());
        assert!(list_playlists(&conn).unwrap().is_empty());
        assert!(writes::list_backups(&path).is_empty());

        // Gate open: a backup is taken and the row lands.
        let pl = create_playlist_gated(&conn, &WriteGate::Allowed, "X").unwrap();
        assert_eq!(pl.name, "X");
        assert_eq!(writes::list_backups(&path).len(), 1);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn reads_tolerate_a_hub_without_the_tables() {
        let path = temp_path("notable");
        // A plain db with none of our tables.
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
            .unwrap();
        assert!(list_playlists(&conn).unwrap().is_empty());
        assert!(list_playlist_items(&conn, 1).unwrap().is_empty());
        assert!(playlist_by_id(&conn, 1).unwrap().is_none());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn init_is_idempotent() {
        let path = temp_path("idem");
        let conn = open(&path);
        init(&conn).unwrap();
        init(&conn).unwrap();
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('playlists','playlist_items')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 2);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
