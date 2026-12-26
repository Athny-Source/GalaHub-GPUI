//! NEPU new-release watcher support — the write half of "hearted release → NEPU
//! pick" (`E:/MediaHub/src-tauri/src/releases.rs` `check_hearted_impl` plus
//! `recommender::add_nepu_release`).
//!
//! The Tauri build wrote `source = 'nepu-release'` rows into the shared
//! `recommendations` table through the recommender module. On this branch the
//! recommender module does not exist yet, so this module owns its own SQL
//! against `recommendations` (columns `title`, `reason`, `source`, `poster`,
//! `created_at`, `play_url`, `play_stream_id`; `db::recommendations` already
//! tolerates these).
//!
//! HONESTY: a row is only ever inserted for a title NEPU genuinely returned and
//! a real stream id that was resolved; nothing here invents a match. Writes go
//! through the shared [`writes`] gate + backup path, so a closed gate touches
//! nothing.
//!
//! The title-matching / dedupe / cap logic is pure and unit-tested; the insert
//! is exercised against a temp-file hub.db fixture with the gate both closed
//! and open.

use std::collections::HashSet;
use std::path::Path;

use rusqlite::{params, Connection};
use serde::Serialize;

use crate::writes::{self, WriteError, WriteGate};

/// How many `nepu-release` rows to keep (reference `MAX_NEPU_RELEASE`).
pub const MAX_NEPU_RELEASE: usize = 40;

/// Reference `recommendations` schema (`E:/MediaHub/src-tauri/src/recommender.rs`).
const RECOMMENDATIONS_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS recommendations (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    title      TEXT    NOT NULL,
    reason     TEXT    NOT NULL,
    source     TEXT    NOT NULL DEFAULT 'library',
    poster     TEXT,
    created_at INTEGER NOT NULL,
    play_url        TEXT,
    play_stream_id  TEXT
)";

/// Normalize a title for dedupe/compare: lowercase, ASCII alphanumerics only
/// (reference `recommender::norm_title`).
pub fn norm_title(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Strip a trailing `(YYYY)` and any `— …` suffix from a title so the NEPU text
/// search has the best chance of matching (reference `clean_release_title`).
pub fn clean_release_title(t: &str) -> String {
    let mut s = t.trim().to_string();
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

/// Canonicalize a NEPU/TMDB title for matching: drop bracketed tags and years
/// (`[4K]`, `(2022)`) but KEEP sequel numerals ("Violent Night 2" ≠ "Violent
/// Night"). Result is normalized via [`norm_title`].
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
    norm_title(&cleaned)
}

/// Does a NEPU catalogue title genuinely match the hearted release title? Strict
/// equality of the canonical forms — never a fuzzy/prefix match.
pub fn nepu_title_match(hearted: &str, candidate: &str) -> bool {
    let a = canon_title(hearted);
    !a.is_empty() && a == canon_title(candidate)
}

/// A NEPU catalogue item reduced to the fields the watcher needs (keeps this
/// module independent of `nepu::NepuItem`, so it stays unit-testable offline).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NepuCandidate {
    pub title: String,
    pub href: String,
    pub year: String,
}

/// Pick the index of the best matching NEPU candidate among ties (closest
/// canonical title length), or `None` when nothing matches.
pub fn best_match_index(title: &str, items: &[NepuCandidate]) -> Option<usize> {
    let key_len = canon_title(title).len();
    let mut best: Option<(usize, usize)> = None;
    for (i, it) in items.iter().enumerate() {
        if !nepu_title_match(title, &it.title) {
            continue;
        }
        let diff = canon_title(&it.title).len().abs_diff(key_len);
        if best.map_or(true, |(_, bd)| diff < bd) {
            best = Some((i, diff));
        }
    }
    best.map(|(i, _)| i)
}

/// One candidate NEPU-release row the caller wants stored (built only after
/// NEPU genuinely returned the title + a real stream id).
#[derive(Debug, Clone, PartialEq)]
pub struct NewRelease {
    pub title: String,
    pub reason: String,
    pub poster: Option<String>,
    pub play_url: String,
    pub play_stream_id: String,
}

impl NewRelease {
    /// A row is only valid with a non-empty title, play URL and stream id.
    pub fn is_valid(&self) -> bool {
        !self.title.trim().is_empty()
            && !self.play_url.trim().is_empty()
            && !self.play_stream_id.trim().is_empty()
    }
}

/// Which of `incoming` are genuinely new: not already stored (by normalized
/// title) and not duplicated within this batch. Returns the surviving indices,
/// preserving input order. Pure so it is unit-tested directly.
pub fn select_new_indices(existing: &[String], incoming: &[String]) -> Vec<usize> {
    let mut seen: HashSet<String> = existing.iter().map(|t| norm_title(t)).collect();
    let mut out = Vec::new();
    for (i, t) in incoming.iter().enumerate() {
        let key = norm_title(t);
        if key.is_empty() || !seen.insert(key) {
            continue;
        }
        out.push(i);
    }
    out
}

/// A hearted watchlist row (title + poster path).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeartedTitle {
    pub title: String,
    pub poster_path: Option<String>,
}

/// The stored `nepu-release` titles (raw, as inserted) — used to skip titles the
/// watcher has already surfaced. A hub.db whose `recommendations` table is
/// absent yields an empty list (honest "nothing surfaced yet").
pub fn nepu_release_titles(conn: &Connection) -> Result<Vec<String>, String> {
    let mut stmt = match conn
        .prepare("SELECT title FROM recommendations WHERE source = 'nepu-release'")
    {
        Ok(s) => s,
        Err(e) if e.to_string().contains("no such table") => return Ok(Vec::new()),
        Err(e) => return Err(format!("prepare nepu titles: {e}")),
    };
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|e| format!("query nepu titles: {e}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("collect nepu titles: {e}"))
}

/// The hearted (`watched = 1`) release rows with a usable title (reference
/// `read_hearted`). A missing `releases_watchlist` table yields an empty list.
pub fn hearted_titles(conn: &Connection) -> Result<Vec<HeartedTitle>, String> {
    let mut stmt = match conn.prepare(
        "SELECT title, poster_path
           FROM releases_watchlist
          WHERE watched = 1 AND title <> ''
          ORDER BY added_at DESC",
    ) {
        Ok(s) => s,
        Err(e) if e.to_string().contains("no such table") => return Ok(Vec::new()),
        Err(e) => return Err(format!("hearted prepare: {e}")),
    };
    let rows = stmt
        .query_map([], |r| {
            Ok(HeartedTitle {
                title: r.get(0)?,
                poster_path: r.get(1)?,
            })
        })
        .map_err(|e| format!("hearted query: {e}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("hearted rows: {e}"))
}

/// Upsert on the `recommendations` table — insert the incoming NEPU-release
/// rows that are new (deduped by normalized title), then trim the table to the
/// newest [`MAX_NEPU_RELEASE`] `nepu-release` rows. Gate closed →
/// [`WriteError::Disabled`] and nothing is opened; otherwise hub.db is backed up
/// once and the whole batch runs in one transaction.
pub fn insert_nepu_releases(
    db: &Path,
    gate: WriteGate,
    new: &[NewRelease],
    now_unix: i64,
) -> Result<ReleaseWriteReceipt, WriteError> {
    if !gate.is_allowed() {
        return Err(WriteError::Disabled);
    }
    let (mut conn, backup) = writes::open_write_session(db, gate, now_unix)?;

    // The recommendations table may be absent on a partial hub.db.
    if !writes::has_table(&conn, "recommendations")? {
        conn.execute_batch(RECOMMENDATIONS_SCHEMA)
            .map_err(|e| WriteError::Db(format!("create recommendations table: {e}")))?;
    }

    let existing = read_nepu_titles(&conn)?;
    let titles: Vec<String> = new.iter().map(|r| r.title.clone()).collect();
    let chosen = select_new_indices(&existing, &titles);

    let mut inserted = 0usize;
    // Titles not chosen were duplicates of an existing / batch row (or had an
    // empty normalized form): honestly reported as skipped.
    let mut skipped = new.len() - chosen.len();
    let tx = conn
        .transaction()
        .map_err(|e| WriteError::Db(format!("begin tx: {e}")))?;
    for i in chosen {
        let r = &new[i];
        if !r.is_valid() {
            skipped += 1;
            continue;
        }
        tx.execute(
            "INSERT INTO recommendations
                 (title, reason, source, poster, created_at, play_url, play_stream_id)
             VALUES (?1, ?2, 'nepu-release', ?3, ?4, ?5, ?6)",
            params![
                r.title.trim(),
                r.reason,
                r.poster,
                now_unix,
                r.play_url,
                r.play_stream_id
            ],
        )
        .map_err(|e| WriteError::Db(format!("insert nepu-release: {e}")))?;
        inserted += 1;
    }
    // Enforce the nepu-release cap (drop the oldest beyond the limit).
    tx.execute(
        "DELETE FROM recommendations
          WHERE source = 'nepu-release'
            AND id NOT IN (
                SELECT id FROM recommendations
                 WHERE source = 'nepu-release'
                 ORDER BY created_at DESC, id DESC
                 LIMIT ?1
            )",
        params![MAX_NEPU_RELEASE as i64],
    )
    .map_err(|e| WriteError::Db(format!("trim nepu-release: {e}")))?;
    tx.commit()
        .map_err(|e| WriteError::Db(format!("commit: {e}")))?;

    Ok(ReleaseWriteReceipt {
        backup,
        inserted,
        skipped,
    })
}

fn read_nepu_titles(conn: &Connection) -> Result<Vec<String>, WriteError> {
    let mut stmt = conn
        .prepare("SELECT title FROM recommendations WHERE source = 'nepu-release'")
        .map_err(|e| WriteError::Db(format!("prepare dedupe: {e}")))?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|e| WriteError::Db(format!("query dedupe: {e}")))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| WriteError::Db(format!("collect dedupe: {e}")))
}

/// Receipt for a NEPU-release batch write.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ReleaseWriteReceipt {
    pub backup: std::path::PathBuf,
    /// Rows actually inserted this run.
    pub inserted: usize,
    /// Rows that were already stored (deduped) — and thus not re-inserted.
    pub skipped: usize,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_db(tag: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "galahub_release_watch_{tag}_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("hub.db");
        (dir, db)
    }

    fn seed(db: &Path) {
        let c = Connection::open(db).unwrap();
        c.execute_batch(&format!(
            "{RECOMMENDATIONS_SCHEMA};
             CREATE TABLE releases_watchlist (
                 kind TEXT NOT NULL, id INTEGER NOT NULL, title TEXT NOT NULL,
                 poster_path TEXT, release_date TEXT NOT NULL DEFAULT '',
                 watched INTEGER NOT NULL DEFAULT 1, added_at INTEGER NOT NULL,
                 PRIMARY KEY (kind, id));"
        ))
        .unwrap();
    }

    const NOW: i64 = 1_798_000_000;

    fn release(title: &str, sid: &str) -> NewRelease {
        NewRelease {
            title: title.to_string(),
            reason: "Hearted release — now on NEPU".to_string(),
            poster: Some("https://image.tmdb.org/t/p/w342/x.jpg".to_string()),
            play_url: format!("https://nepu.us/film/{sid}"),
            play_stream_id: sid.to_string(),
        }
    }

    #[test]
    fn norm_and_canon_titles() {
        assert_eq!(norm_title("Violent Night 2!"), "violentnight2");
        assert_eq!(clean_release_title("Dune: Part Two (2024)"), "Dune: Part Two");
        assert_eq!(clean_release_title("Heat — Director's Cut"), "Heat");
        assert_eq!(clean_release_title("No Year"), "No Year");
        // Bracketed tags + year are dropped; sequel numerals kept.
        assert_eq!(canon_title("[4K] Violent Night 2"), "violentnight2");
        assert_eq!(canon_title("Heat (1995)"), "heat");
        assert!(nepu_title_match("[DUB] Violent Night 2", "Violent Night 2"));
        // A sequel is NOT the same as its predecessor.
        assert!(!nepu_title_match("Violent Night", "Violent Night 2"));
        assert!(!nepu_title_match("Heat", "The Heat"));
        assert!(!nepu_title_match("", "anything"));
    }

    #[test]
    fn best_match_prefers_closest_length_tiebreak() {
        let items = vec![
            NepuCandidate { title: "Heat".into(), href: "/a".into(), year: "1995".into() },
            NepuCandidate { title: "[4K] Heat (1995)".into(), href: "/b".into(), year: "1995".into() },
            NepuCandidate { title: "Heatwave".into(), href: "/c".into(), year: "2020".into() },
        ];
        // "Heat" matches items 0 and 1 (both canon "heat"); the exact-length one
        // (canon len 4 vs "heat" key len 4 -> diff 0) wins over the extra "4kheat".
        assert_eq!(best_match_index("Heat", &items), Some(0));
        // No genuine match -> None.
        assert_eq!(best_match_index("Interstellar", &items), None);
    }

    #[test]
    fn select_new_dedupes_against_existing_and_within_batch() {
        let existing = vec!["Heat".to_string(), "[4K] Heat".to_string()];
        let incoming = vec![
            "Heat".to_string(),      // dup of existing
            "Dune".to_string(),      // new
            "dune".to_string(),      // dup within batch
            "Alien: Romulus".to_string(), // new
            "".to_string(),          // invalid
        ];
        assert_eq!(select_new_indices(&existing, &incoming), vec![1, 3]);
    }

    #[test]
    fn closed_gate_writes_nothing() {
        let (_dir, db) = temp_db("closed");
        seed(&db);
        let err = insert_nepu_releases(&db, WriteGate::Disabled, &[release("Heat", "1")], NOW)
            .unwrap_err();
        assert!(matches!(err, WriteError::Disabled));
        let c = Connection::open(&db).unwrap();
        assert_eq!(c.query_row("SELECT COUNT(*) FROM recommendations", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
    }

    #[test]
    fn open_gate_inserts_dedupes_and_backs_up() {
        let (_dir, db) = temp_db("open");
        seed(&db);
        // Seed one existing nepu-release row.
        {
            let c = Connection::open(&db).unwrap();
            c.execute(
                "INSERT INTO recommendations (title, reason, source, created_at, play_url, play_stream_id)
                 VALUES ('Heat', 'already', 'nepu-release', 1, 'https://nepu/old', '9')",
                [],
            )
            .unwrap();
        }
        let batch = vec![
            release("Heat", "1"),          // dup -> skipped
            release("Dune", "2"),          // new
            release("Dune: Part Two", "3"),// new (different canon)
        ];
        let r = insert_nepu_releases(&db, WriteGate::Allowed, &batch, NOW).unwrap();
        assert_eq!(r.inserted, 2);
        assert_eq!(r.skipped, 1);
        assert!(r.backup.exists(), "hub.db was backed up");

        let c = Connection::open(&db).unwrap();
        let rows: Vec<String> = c
            .prepare("SELECT title FROM recommendations WHERE source = 'nepu-release' ORDER BY id")
            .unwrap()
            .query_map([], |x| x.get::<_, String>(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(rows, vec!["Heat", "Dune", "Dune: Part Two"]);
        // The play columns are stored.
        let sid: String = c
            .query_row("SELECT play_stream_id FROM recommendations WHERE title = 'Dune'", [], |x| x.get(0))
            .unwrap();
        assert_eq!(sid, "2");
    }

    #[test]
    fn cap_drops_oldest_beyond_limit() {
        let (_dir, db) = temp_db("cap");
        seed(&db);
        // Pre-fill with MAX rows at increasing created_at.
        {
            let c = Connection::open(&db).unwrap();
            for i in 0..MAX_NEPU_RELEASE {
                c.execute(
                    "INSERT INTO recommendations (title, reason, source, created_at, play_url, play_stream_id)
                     VALUES (?1, 'x', 'nepu-release', ?2, 'u', 's')",
                    params![format!("Old {i}"), i as i64],
                )
                .unwrap();
            }
        }
        // Insert one newer row -> the oldest must be evicted, keeping the cap.
        let r = insert_nepu_releases(&db, WriteGate::Allowed, &[release("Brand New", "new")], NOW).unwrap();
        assert_eq!(r.inserted, 1);
        let c = Connection::open(&db).unwrap();
        let n: i64 = c
            .query_row("SELECT COUNT(*) FROM recommendations WHERE source = 'nepu-release'", [], |x| x.get(0))
            .unwrap();
        assert_eq!(n, MAX_NEPU_RELEASE as i64);
        // "Old 0" (oldest created_at) is gone; the newest survives.
        let has_old0: i64 = c
            .query_row("SELECT COUNT(*) FROM recommendations WHERE title = 'Old 0'", [], |x| x.get(0))
            .unwrap();
        assert_eq!(has_old0, 0);
        let has_new: i64 = c
            .query_row("SELECT COUNT(*) FROM recommendations WHERE title = 'Brand New'", [], |x| x.get(0))
            .unwrap();
        assert_eq!(has_new, 1);
    }

    #[test]
    fn readers_tolerate_missing_tables() {
        let (_dir, db) = temp_db("missing");
        {
            let c = Connection::open(&db).unwrap();
            c.execute_batch("CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
                .unwrap();
        }
        let c = Connection::open(&db).unwrap();
        assert!(nepu_release_titles(&c).unwrap().is_empty());
        assert!(hearted_titles(&c).unwrap().is_empty());
    }

    #[test]
    fn hearted_titles_reads_only_watched() {
        let (_dir, db) = temp_db("hearted");
        seed(&db);
        {
            let c = Connection::open(&db).unwrap();
            c.execute_batch(
                "INSERT INTO releases_watchlist (kind,id,title,poster_path,release_date,watched,added_at) VALUES
                   ('movie',10,'Watched Film','/a.jpg','2026-12-25',1,100),
                   ('tv',20,'Untracked Show',NULL,'2026-12-31',0,200),
                   ('movie',30,'','/c.jpg','',1,300);",
            )
            .unwrap();
        }
        let c = Connection::open(&db).unwrap();
        let rows = hearted_titles(&c).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title, "Watched Film");
        assert_eq!(rows[0].poster_path.as_deref(), Some("/a.jpg"));
    }
}
