//! On-disk poster/backdrop content store (U8, `docs/design/POSTER-STORAGE.md`).
//!
//! Posters and backdrops are immutable per (TMDB image, size), so they live as
//! plain files under `<data dir>/posters/` with a disposable SQLite index in
//! `<data dir>/poster-cache.db` (separate from hub.db so a cache wipe never
//! touches user data):
//!
//! ```text
//! posters/w342/<key>.jpg    posters keyed by the TMDB image stem
//! posters/w780/<key>.jpg    backdrops
//! ```
//!
//! **Key choice (honest deviation from the design note):** hub.db stores only
//! `poster_cache(path, poster_url, ...)` — there is no numeric `tmdb_id` column
//! and no match cache, so a numeric id cannot be recovered from real data.
//! The key used here is the TMDB CDN image stem (`image.tmdb.org/t/p/w342/
//! <key>.jpg` -> `<key>`), which is immutable per image and dedupes the same
//! way one numeric id would (one file serves every row that resolved to that
//! image).
//!
//! Rules kept from the design note:
//! - **Atomic writes**: download bytes are validated first (JPEG magic
//!   `FF D8`, size > 1 KB), written to `<file>.part`, then renamed into place,
//!   and only then is the index row upserted as `ok`.
//! - **Misses** are rows with `status = 'miss'` and keep the 30-day fresh-miss
//!   TTL from [`crate::posters`] (`CacheOp` rule); an HTTP 404 is a miss, a
//!   429/5xx/transport failure is NOT persisted so the item is retried.
//! - **Resumable prefetch**: a worker pool (1-8, default 6) walks the seeded
//!   items; `status='ok'` + file on disk -> skipped, fresh miss -> skipped. The
//!   status column is the checkpoint, so a crash mid-run just resumes.
//! - **LRU eviction**: [`ArtIndex::evict_lru`] only ever removes rows whose
//!   key is not in the caller's keep set (the library keys), oldest
//!   `fetched_at` first, down to a byte cap.
//!
//! Not ported yet (U8b): GPUI texture loading + in-memory LRU, embedded local
//! art (`local_art` table is created but unused), the one-shot Tauri
//! `poster_cache` -> disk migration (seeding reads those rows directly).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection};

use crate::posters::MISS_TTL;

/// Poster CDN width stored on disk (2:3 cards).
pub const POSTER_SIZE: &str = "w342";
/// Backdrop CDN width stored on disk (16:9 hero).
pub const BACKDROP_SIZE: &str = "w780";
/// Smallest byte count accepted as a real image.
pub const MIN_ART_BYTES: usize = 1024;
/// Largest worker pool the prefetch queue will run.
pub const MAX_WORKERS: usize = 8;
/// Default worker pool size (POSTER-STORAGE.md: 6-8).
pub const DEFAULT_WORKERS: usize = 6;
/// Bytes in one gibibyte (posters_max_gb is stored in whole GB).
pub const GB: u64 = 1024 * 1024 * 1024;

/// Byte cap for a stored posters_max_gb value (U8c: callers pass the
/// effective cap, so a missing/0 setting is the Settings model default).
pub fn cap_bytes_for_gb(gb: u32) -> u64 {
    gb as u64 * GB
}

/// Which art slot an entry occupies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ArtKind {
    Poster,
    Backdrop,
}

impl ArtKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ArtKind::Poster => "poster",
            ArtKind::Backdrop => "backdrop",
        }
    }

    pub fn size(self) -> &'static str {
        match self {
            ArtKind::Poster => POSTER_SIZE,
            ArtKind::Backdrop => BACKDROP_SIZE,
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "poster" => Some(ArtKind::Poster),
            "backdrop" => Some(ArtKind::Backdrop),
            _ => None,
        }
    }
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Layout
// ---------------------------------------------------------------------------

/// `<data dir>/poster-cache.db` — the disposable index.
pub fn index_db_path(data_dir: &Path) -> PathBuf {
    data_dir.join("poster-cache.db")
}

/// `<data dir>/posters` — the content root.
pub fn posters_root(data_dir: &Path) -> PathBuf {
    data_dir.join("posters")
}

/// A key is the TMDB image stem (or a 12-hex local hash): ASCII alnum, `_`,
/// `-`, 1..=64 chars. Anything else is rejected so a key can never escape the
/// poster root.
pub fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Relative file path for a key: `w342/<key>.jpg` or `w780/<key>.jpg`.
pub fn rel_path(kind: ArtKind, key: &str) -> Option<String> {
    if !valid_key(key) {
        return None;
    }
    Some(format!("{}/{}.jpg", kind.size(), key))
}

/// The image key inside a TMDB CDN URL (`https://image.tmdb.org/t/p/w342/
/// <stem>.jpg` -> `<stem>`). Non-TMDB URLs and bad stems yield `None`.
pub fn key_from_url(url: &str) -> Option<String> {
    let u = reqwest::Url::parse(url.trim()).ok()?;
    if u.host_str() != Some("image.tmdb.org") {
        return None;
    }
    let seg = u.path_segments()?.last()?;
    let stem = match seg.rsplit_once('.') {
        Some((s, _ext)) => s,
        None => seg,
    };
    valid_key(stem).then(|| stem.to_string())
}

/// Index schema (idempotent). Mirrors POSTER-STORAGE.md with `key` in place of
/// the unavailable numeric `tmdb_id`.
pub fn ensure_schema(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS poster_files (
             key        TEXT    NOT NULL,
             kind       TEXT    NOT NULL,
             size       TEXT    NOT NULL,
             path       TEXT    NOT NULL,
             bytes      INTEGER NOT NULL,
             fetched_at INTEGER NOT NULL,
             status     TEXT    NOT NULL
         );
         CREATE UNIQUE INDEX IF NOT EXISTS poster_files_key
             ON poster_files(key, kind, size);
         CREATE TABLE IF NOT EXISTS local_art (
             file_hash  TEXT PRIMARY KEY,
             path       TEXT,
             bytes      INTEGER,
             fetched_at INTEGER,
             status     TEXT
         );",
    )
    .map_err(|e| format!("poster-cache schema: {e}"))
}

// ---------------------------------------------------------------------------
// Index + content store
// ---------------------------------------------------------------------------

/// A stored image: where it landed and how big it is.
#[derive(Debug, Clone, PartialEq)]
pub struct ArtWrite {
    pub key: String,
    pub path: PathBuf,
    pub bytes: usize,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct EvictReport {
    pub removed: usize,
    pub bytes_freed: u64,
    pub remaining_bytes: u64,
}

/// Real numbers for the Settings cache line: ok rows on disk and their size.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArtStats {
    pub files: usize,
    pub bytes: u64,
}

/// The on-disk store: a connection to `poster-cache.db` plus the `posters/`
/// root it indexes.
pub struct ArtIndex {
    conn: Mutex<Connection>,
    root: PathBuf,
}

impl ArtIndex {
    /// Open (creating dirs + schema) at `index_db` indexing `root`.
    pub fn open(index_db: &Path, root: &Path) -> Result<Self, String> {
        if let Some(parent) = index_db.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create dir {}: {e}", parent.display()))?;
        }
        fs::create_dir_all(root).map_err(|e| format!("create dir {}: {e}", root.display()))?;
        let conn = Connection::open(index_db).map_err(|e| format!("open {}: {e}", index_db.display()))?;
        ensure_schema(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
            root: root.to_path_buf(),
        })
    }

    /// Open an index that already exists; Ok(None) when index_db is not on
    /// disk (so reading stats never creates the cache file).
    pub fn open_existing(index_db: &Path, root: &Path) -> Result<Option<Self>, String> {
        if !index_db.is_file() {
            return Ok(None);
        }
        let conn = Connection::open(index_db).map_err(|e| format!("open {}: {e}", index_db.display()))?;
        ensure_schema(&conn)?;
        Ok(Some(Self {
            conn: Mutex::new(conn),
            root: root.to_path_buf(),
        }))
    }

    /// In-memory index over a real `root` (tests).
    pub fn open_in_memory(root: &Path) -> Result<Self, String> {
        fs::create_dir_all(root).map_err(|e| format!("create dir {}: {e}", root.display()))?;
        let conn = Connection::open_in_memory().map_err(|e| format!("mem index: {e}"))?;
        ensure_schema(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
            root: root.to_path_buf(),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Connection>, String> {
        self.conn.lock().map_err(|e| e.to_string())
    }

    /// Validate + atomically store `bytes` for (kind, key) and upsert the index
    /// row as `ok`. Bad bytes fail before anything is written (no `.part`, no
    /// row).
    pub fn put(&self, kind: ArtKind, key: &str, bytes: &[u8], now: i64) -> Result<ArtWrite, String> {
        let rel = rel_path(kind, key).ok_or_else(|| format!("invalid poster key {key:?}"))?;
        if bytes.len() <= MIN_ART_BYTES {
            return Err(format!("image too small ({} bytes)", bytes.len()));
        }
        if bytes.len() < 2 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
            return Err("not a JPEG (bad magic)".into());
        }
        let final_path = self.root.join(&rel);
        if let Some(parent) = final_path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create dir {}: {e}", parent.display()))?;
        }
        let mut part = final_path.clone().into_os_string();
        part.push(".part");
        let part = PathBuf::from(part);
        let write = (|| -> Result<(), String> {
            let mut f = fs::File::create(&part).map_err(|e| format!("create {}: {e}", part.display()))?;
            f.write_all(bytes).map_err(|e| format!("write {}: {e}", part.display()))?;
            f.flush().map_err(|e| format!("flush {}: {e}", part.display()))?;
            drop(f);
            fs::rename(&part, &final_path).map_err(|e| format!("rename into place: {e}"))
        })();
        if let Err(e) = write {
            let _ = fs::remove_file(&part);
            return Err(e);
        }
        let g = self.lock()?;
        g.execute(
            "INSERT INTO poster_files (key, kind, size, path, bytes, fetched_at, status)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'ok')
             ON CONFLICT(key, kind, size) DO UPDATE SET
                 path       = excluded.path,
                 bytes      = excluded.bytes,
                 fetched_at = excluded.fetched_at,
                 status     = excluded.status",
            params![key, kind.as_str(), kind.size(), rel, bytes.len() as i64, now],
        )
        .map_err(|e| format!("poster_files upsert: {e}"))?;
        Ok(ArtWrite {
            key: key.to_string(),
            path: final_path,
            bytes: bytes.len(),
        })
    }

    /// Real file for (kind, key): only when the index row is `ok` AND the file
    /// is actually on disk.
    pub fn file_for(&self, kind: ArtKind, key: &str) -> Result<Option<PathBuf>, String> {
        let Some(rel) = rel_path(kind, key) else {
            return Ok(None);
        };
        let g = self.lock()?;
        let row: Option<(String, String)> = g
            .query_row(
                "SELECT path, status FROM poster_files WHERE key = ?1 AND kind = ?2 AND size = ?3",
                params![key, kind.as_str(), kind.size()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok();
        drop(g);
        Ok(match row {
            Some((p, st)) if st == "ok" => {
                let _ = rel;
                let full = self.root.join(p);
                full.is_file().then_some(full)
            }
            _ => None,
        })
    }

    /// Batch lookup for a page of cards: one `IN (...)` query, only `ok` rows
    /// whose file exists.
    pub fn files_for(&self, kind: ArtKind, keys: &[String]) -> Result<HashMap<String, PathBuf>, String> {
        let mut out = HashMap::new();
        let valid: Vec<&String> = keys.iter().filter(|k| valid_key(k)).collect();
        if valid.is_empty() {
            return Ok(out);
        }
        let placeholders = vec!["?"; valid.len()].join(",");
        let sql = format!(
            "SELECT key, path FROM poster_files
             WHERE kind = ?1 AND size = ?2 AND status = 'ok' AND key IN ({placeholders})"
        );
        let mut pairs = Vec::new();
        {
            let g = self.lock()?;
            let mut stmt = g.prepare(&sql).map_err(|e| format!("files_for prepare: {e}"))?;
            let kind_s = kind.as_str();
            let size_s = kind.size();
            let mut params_vec: Vec<&dyn rusqlite::ToSql> = vec![&kind_s, &size_s];
            for k in &valid {
                params_vec.push(*k as &dyn rusqlite::ToSql);
            }
            let rows = stmt
                .query_map(params_vec.as_slice(), |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(|e| format!("files_for query: {e}"))?;
            for r in rows {
                pairs.push(r.map_err(|e| format!("files_for row: {e}"))?);
            }
        }
        for (key, rel) in pairs {
            let full = self.root.join(rel);
            if full.is_file() {
                out.insert(key, full);
            }
        }
        Ok(out)
    }

    /// Persist a negative verdict (`miss` / `blocked`) with 0 bytes.
    pub fn record_status(&self, kind: ArtKind, key: &str, status: &str, now: i64) -> Result<(), String> {
        if status != "miss" && status != "blocked" {
            return Err(format!("record_status: bad status {status:?}"));
        }
        let rel = rel_path(kind, key).ok_or_else(|| format!("invalid poster key {key:?}"))?;
        let g = self.lock()?;
        g.execute(
            "INSERT INTO poster_files (key, kind, size, path, bytes, fetched_at, status)
             VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6)
             ON CONFLICT(key, kind, size) DO UPDATE SET
                 path       = excluded.path,
                 bytes      = 0,
                 fetched_at = excluded.fetched_at,
                 status     = excluded.status",
            params![key, kind.as_str(), kind.size(), rel, now, status],
        )
        .map_err(|e| format!("poster_files status upsert: {e}"))?;
        Ok(())
    }

    /// A `miss` row younger than `MISS_TTL` is fresh (skip retrying it).
    pub fn fresh_miss(&self, kind: ArtKind, key: &str, now: i64) -> Result<bool, String> {
        let g = self.lock()?;
        let row: Option<(String, i64)> = g
            .query_row(
                "SELECT status, fetched_at FROM poster_files WHERE key = ?1 AND kind = ?2 AND size = ?3",
                params![key, kind.as_str(), kind.size()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok();
        Ok(is_fresh_miss_row(row, now))
    }

    /// Bytes accounted to `ok` rows.
    pub fn total_bytes(&self) -> Result<u64, String> {
        let g = self.lock()?;
        let n: i64 = g
            .query_row(
                "SELECT COALESCE(SUM(bytes), 0) FROM poster_files WHERE status = 'ok'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| format!("total_bytes: {e}"))?;
        Ok(n.max(0) as u64)
    }

    /// ok row count + bytes (the Settings cache stats line).
    pub fn stats(&self) -> Result<ArtStats, String> {
        let g = self.lock()?;
        let (files, bytes): (i64, i64) = g
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(bytes), 0) FROM poster_files WHERE status = 'ok'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|e| format!("stats: {e}"))?;
        Ok(ArtStats {
            files: files.max(0) as usize,
            bytes: bytes.max(0) as u64,
        })
    }

    /// LRU-evict `ok` rows whose key is not in `keep` (library art is never
    /// evicted), oldest `fetched_at` first, until the total is <= `cap_bytes`.
    pub fn evict_lru(&self, keep: &[String], cap_bytes: u64) -> Result<EvictReport, String> {
        let mut total = self.total_bytes()?;
        let mut report = EvictReport {
            removed: 0,
            bytes_freed: 0,
            remaining_bytes: total,
        };
        if total <= cap_bytes {
            return Ok(report);
        }
        let keep_set: HashSet<&str> = keep.iter().map(|s| s.as_str()).collect();
        let rows: Vec<(String, String, String, i64)> = {
            let g = self.lock()?;
            let mut stmt = g
                .prepare(
                    "SELECT key, kind, path, bytes FROM poster_files
                     WHERE status = 'ok' ORDER BY fetched_at ASC, key ASC",
                )
                .map_err(|e| format!("evict prepare: {e}"))?;
            let mapped = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .map_err(|e| format!("evict query: {e}"))?;
            let mut v = Vec::new();
            for r in mapped {
                v.push(r.map_err(|e| format!("evict row: {e}"))?);
            }
            v
        };
        for (key, kind_s, rel, bytes) in rows {
            if total <= cap_bytes {
                break;
            }
            if keep_set.contains(key.as_str()) {
                continue;
            }
            let full = self.root.join(&rel);
            let _ = fs::remove_file(&full);
            {
                let g = self.lock()?;
                g.execute(
                    "DELETE FROM poster_files WHERE key = ?1 AND kind = ?2",
                    params![key, kind_s],
                )
                .map_err(|e| format!("evict delete: {e}"))?;
            }
            let b = bytes.max(0) as u64;
            total = total.saturating_sub(b);
            report.removed += 1;
            report.bytes_freed += b;
        }
        report.remaining_bytes = total;
        Ok(report)
    }
}

/// Pure TTL rule: a `miss` row within `MISS_TTL` of `now` is fresh.
pub fn is_fresh_miss_row(row: Option<(String, i64)>, now: i64) -> bool {
    matches!(row, Some((st, up)) if st == "miss" && now - up < MISS_TTL.as_secs() as i64)
}

// ---------------------------------------------------------------------------
// Prefetch queue
// ---------------------------------------------------------------------------

/// One image the queue wants on disk.
#[derive(Debug, Clone, PartialEq)]
pub struct PrefetchItem {
    pub key: String,
    pub kind: ArtKind,
    pub url: String,
}

/// Outcome of one fetch attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchError {
    /// HTTP 404 — a decided miss (persisted, 30-day TTL).
    NotFound,
    /// 429 / 5xx / transport — not persisted, retried next run.
    Retryable(String),
}

/// Minimal fetch seam so the queue is testable offline.
pub trait ArtFetcher: Sync {
    fn fetch(&self, url: &str) -> Result<Vec<u8>, FetchError>;
}

/// The real fetcher: blocking GET to `image.tmdb.org`.
pub struct HttpFetcher {
    client: reqwest::blocking::Client,
}

impl HttpFetcher {
    pub fn new() -> Self {
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap_or_else(|_| reqwest::blocking::Client::new());
        Self { client }
    }
}

impl Default for HttpFetcher {
    fn default() -> Self {
        Self::new()
    }
}

impl ArtFetcher for HttpFetcher {
    fn fetch(&self, url: &str) -> Result<Vec<u8>, FetchError> {
        let resp = self
            .client
            .get(url)
            .send()
            .map_err(|e| FetchError::Retryable(format!("transport: {e}")))?;
        let status = resp.status();
        if status.as_u16() == 404 {
            return Err(FetchError::NotFound);
        }
        if !status.is_success() {
            return Err(FetchError::Retryable(format!("HTTP {}", status.as_u16())));
        }
        resp.bytes()
            .map(|b| b.to_vec())
            .map_err(|e| FetchError::Retryable(format!("body: {e}")))
    }
}

/// What one prefetch run did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PrefetchReport {
    pub done: usize,
    pub skipped: usize,
    pub missing: usize,
    pub failed: usize,
}

/// Walk `items` with `workers` threads (clamped 1..=8): already-`ok` (file on
/// disk) and fresh-miss rows are skipped, 404s become `miss`, retryable
/// failures stay untouched. Returns once every worker is done.
pub fn prefetch_with(
    index: &ArtIndex,
    items: &[PrefetchItem],
    workers: usize,
    now: i64,
    fetcher: &dyn ArtFetcher,
) -> Result<PrefetchReport, String> {
    prefetch_with_progress(index, items, workers, now, fetcher, &|_| {})
}

#[derive(Default)]
struct PrefetchCounters {
    done: AtomicUsize,
    skipped: AtomicUsize,
    missing: AtomicUsize,
    failed: AtomicUsize,
}

fn prefetch_one(index: &ArtIndex, item: &PrefetchItem, now: i64, fetcher: &dyn ArtFetcher, c: &PrefetchCounters) {
    if !valid_key(&item.key) || key_from_url(&item.url).as_deref() != Some(item.key.as_str()) {
        c.failed.fetch_add(1, Ordering::SeqCst);
        return;
    }
    match index.file_for(item.kind, &item.key) {
        Ok(Some(_)) => {
            c.skipped.fetch_add(1, Ordering::SeqCst);
            return;
        }
        Ok(None) => {}
        Err(_) => {
            c.failed.fetch_add(1, Ordering::SeqCst);
            return;
        }
    }
    if matches!(index.fresh_miss(item.kind, &item.key, now), Ok(true)) {
        c.skipped.fetch_add(1, Ordering::SeqCst);
        return;
    }
    match fetcher.fetch(&item.url) {
        Ok(bytes) => match index.put(item.kind, &item.key, &bytes, now) {
            Ok(_) => {
                c.done.fetch_add(1, Ordering::SeqCst);
            }
            Err(_) => {
                c.failed.fetch_add(1, Ordering::SeqCst);
            }
        },
        Err(FetchError::NotFound) => {
            let _ = index.record_status(item.kind, &item.key, "miss", now);
            c.missing.fetch_add(1, Ordering::SeqCst);
        }
        Err(FetchError::Retryable(_)) => {
            c.failed.fetch_add(1, Ordering::SeqCst);
        }
    }
}

/// prefetch_with plus an on_progress(processed) callback after every item
/// (U8c: the Settings button shows processed / items.len() live). The
/// callback runs on worker threads and must be cheap + thread-safe.
pub fn prefetch_with_progress(
    index: &ArtIndex,
    items: &[PrefetchItem],
    workers: usize,
    now: i64,
    fetcher: &dyn ArtFetcher,
    on_progress: &(dyn Fn(usize) + Sync),
) -> Result<PrefetchReport, String> {
    let workers = workers.clamp(1, MAX_WORKERS).min(items.len().max(1));
    let next = AtomicUsize::new(0);
    let processed = AtomicUsize::new(0);
    let c = PrefetchCounters::default();
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::SeqCst);
                if i >= items.len() {
                    break;
                }
                prefetch_one(index, &items[i], now, fetcher, &c);
                let n = processed.fetch_add(1, Ordering::SeqCst) + 1;
                on_progress(n);
            });
        }
    });
    Ok(PrefetchReport {
        done: c.done.into_inner(),
        skipped: c.skipped.into_inner(),
        missing: c.missing.into_inner(),
        failed: c.failed.into_inner(),
    })
}

/// Convenience: the real HTTP fetcher.
pub fn prefetch(index: &ArtIndex, items: &[PrefetchItem], workers: usize, now: i64) -> Result<PrefetchReport, String> {
    prefetch_with(index, items, workers, now, &HttpFetcher::new())
}

fn has_table(conn: &Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [table],
        |_| Ok(()),
    )
    .is_ok()
}

/// Seed the queue from the Tauri cache tables in hub.db (read-only): `ok`
/// rows with a TMDB image URL. A hub.db without those tables (or with NULL
/// URLs) seeds nothing — honest empty queue, no invented ids.
pub fn seed_from_hub(hub: &Connection) -> Result<Vec<PrefetchItem>, String> {
    let mut out = Vec::new();
    let mut seen: HashSet<(ArtKind, String)> = HashSet::new();
    for (table, url_col, kind) in [
        ("poster_cache", "poster_url", ArtKind::Poster),
        ("backdrop_cache", "backdrop_url", ArtKind::Backdrop),
    ] {
        if !has_table(hub, table) {
            continue;
        }
        let sql = format!(
            "SELECT DISTINCT {url_col} FROM {table} WHERE status = 'ok' AND {url_col} IS NOT NULL ORDER BY {url_col}"
        );
        let mut stmt = hub.prepare(&sql).map_err(|e| format!("seed {table}: {e}"))?;
        let urls = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| format!("seed {table}: {e}"))?;
        for u in urls {
            let url = u.map_err(|e| format!("seed {table} row: {e}"))?;
            let Some(key) = key_from_url(&url) else { continue };
            if seen.insert((kind, key.clone())) {
                out.push(PrefetchItem { key, kind, url });
            }
        }
    }
    Ok(out)
}

/// Default `now` for callers outside tests.
pub fn now() -> i64 {
    now_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "galahub_pstore_{tag}_{}_{}",
            std::process::id(),
            now_secs()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn jpeg(len: usize) -> Vec<u8> {
        let mut v = vec![0u8; len];
        v[0] = 0xFF;
        v[1] = 0xD8;
        v[2] = 0xFF;
        v[3] = 0xE0;
        v
    }

    fn url_for(key: &str) -> String {
        format!("https://image.tmdb.org/t/p/w342/{key}.jpg")
    }

    #[test]
    fn key_from_url_and_rel_path() {
        assert_eq!(
            key_from_url("https://image.tmdb.org/t/p/w342/kWZ7RkvFqxjgmSzveIF4NwOG9qW.jpg").as_deref(),
            Some("kWZ7RkvFqxjgmSzveIF4NwOG9qW")
        );
        assert_eq!(key_from_url("https://image.tmdb.org/t/p/w780/abc-1_2.jpg?x=1").as_deref(), Some("abc-1_2"));
        assert_eq!(key_from_url("https://example.com/t/p/w342/abc.jpg"), None);
        assert_eq!(key_from_url("https://image.tmdb.org/t/p/w342/..%2Fevil.jpg"), None);
        assert_eq!(key_from_url("not a url"), None);
        assert_eq!(rel_path(ArtKind::Poster, "abc").as_deref(), Some("w342/abc.jpg"));
        assert_eq!(rel_path(ArtKind::Backdrop, "abc").as_deref(), Some("w780/abc.jpg"));
        assert_eq!(rel_path(ArtKind::Poster, "../x"), None);
        assert_eq!(rel_path(ArtKind::Poster, ""), None);
        assert_eq!(ArtKind::parse("poster"), Some(ArtKind::Poster));
        assert_eq!(ArtKind::parse("w342"), None);
    }

    #[test]
    fn put_writes_atomically_and_indexes() {
        let root = temp_root("put");
        let idx = ArtIndex::open_in_memory(&root).unwrap();
        let w = idx.put(ArtKind::Poster, "abc123", &jpeg(2000), 100).unwrap();
        assert_eq!(w.path, root.join("w342").join("abc123.jpg"));
        assert!(w.path.is_file());
        assert!(!root.join("w342").join("abc123.jpg.part").exists());
        assert_eq!(fs::read(&w.path).unwrap().len(), 2000);
        assert_eq!(idx.file_for(ArtKind::Poster, "abc123").unwrap(), Some(w.path.clone()));
        // Backdrop slot is separate; unknown key yields nothing.
        assert_eq!(idx.file_for(ArtKind::Backdrop, "abc123").unwrap(), None);
        assert_eq!(idx.file_for(ArtKind::Poster, "nope").unwrap(), None);
        // Batch lookup: hit + miss in one call.
        let hits = idx
            .files_for(ArtKind::Poster, &["abc123".into(), "zzz".into(), "../bad".into()])
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits.get("abc123"), Some(&w.path));
        assert_eq!(idx.total_bytes().unwrap(), 2000);
        // Overwrite replaces bytes in place.
        let w2 = idx.put(ArtKind::Poster, "abc123", &jpeg(3000), 200).unwrap();
        assert_eq!(idx.total_bytes().unwrap(), 3000);
        assert_eq!(w2.path, w.path);
        // File deleted behind the index -> hidden honestly, no phantom path.
        fs::remove_file(&w.path).unwrap();
        assert_eq!(idx.file_for(ArtKind::Poster, "abc123").unwrap(), None);
        assert!(idx.files_for(ArtKind::Poster, &["abc123".into()]).unwrap().is_empty());
    }

    #[test]
    fn put_and_open_reject() {
        let root = temp_root("bad");
        let idx = ArtIndex::open_in_memory(&root).unwrap();
        assert!(idx.put(ArtKind::Poster, "small", &jpeg(512), 1).is_err());
        let mut not_jpeg = vec![0u8; 2000];
        not_jpeg[0] = 0x89;
        assert!(idx.put(ArtKind::Poster, "png", &not_jpeg, 1).is_err());
        assert!(idx.put(ArtKind::Poster, "../evil", &jpeg(2000), 1).is_err());
        assert_eq!(idx.total_bytes().unwrap(), 0);
        assert!(!root.join("w342").join("small.jpg").exists());
        assert!(!root.join("w342").join("small.jpg.part").exists());
        // On-disk open creates dirs + schema.
        let data = temp_root("open");
        let db = index_db_path(&data);
        let on_disk = ArtIndex::open(&db, &posters_root(&data)).unwrap();
        assert!(db.is_file());
        assert!(posters_root(&data).is_dir());
        let w = on_disk.put(ArtKind::Backdrop, "bd1", &jpeg(4000), 5).unwrap();
        assert!(w.path.ends_with("w780/bd1.jpg"));
        // Raw DB is disposable and holds the row.
        let c = Connection::open(&db).unwrap();
        let n: i64 = c.query_row("SELECT COUNT(*) FROM poster_files WHERE status='ok'", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn miss_ttl_and_status() {
        let root = temp_root("miss");
        let idx = ArtIndex::open_in_memory(&root).unwrap();
        idx.record_status(ArtKind::Poster, "gone", "miss", 1000).unwrap();
        assert!(idx.fresh_miss(ArtKind::Poster, "gone", 1000 + 60).unwrap());
        let ttl = MISS_TTL.as_secs() as i64;
        assert!(!idx.fresh_miss(ArtKind::Poster, "gone", 1000 + ttl).unwrap());
        assert!(!idx.fresh_miss(ArtKind::Poster, "never", 1000).unwrap());
        assert!(idx.file_for(ArtKind::Poster, "gone").unwrap().is_none());
        assert!(idx.record_status(ArtKind::Poster, "gone", "ok", 1000).is_err());
        assert!(is_fresh_miss_row(Some(("miss".into(), 100)), 100 + ttl - 1));
        assert!(!is_fresh_miss_row(Some(("blocked".into(), 100)), 100));
        // exact-TTL edge is stale (same rule as posters::cache_is_fresh_miss).
        assert!(!is_fresh_miss_row(Some(("miss".into(), 100)), 100 + ttl));
    }

    #[test]
    fn evict_lru_keeps_library_keys() {
        let root = temp_root("evict");
        let idx = ArtIndex::open_in_memory(&root).unwrap();
        let a = idx.put(ArtKind::Poster, "lib", &jpeg(2000), 100).unwrap();
        let b = idx.put(ArtKind::Poster, "old", &jpeg(2000), 200).unwrap();
        let c = idx.put(ArtKind::Poster, "new", &jpeg(2000), 300).unwrap();
        // Cap fits two: the oldest non-library key goes, library art stays.
        let rep = idx.evict_lru(&["lib".into()], 4000).unwrap();
        assert_eq!(rep.removed, 1);
        assert_eq!(rep.bytes_freed, 2000);
        assert_eq!(rep.remaining_bytes, 4000);
        assert!(a.path.is_file());
        assert!(!b.path.exists());
        assert!(c.path.is_file());
        // Under cap -> no-op.
        let rep2 = idx.evict_lru(&["lib".into()], 10_000).unwrap();
        assert_eq!(rep2, EvictReport { removed: 0, bytes_freed: 0, remaining_bytes: 4000 });
        // Cap below library size: only the remaining non-library row can go.
        let rep3 = idx.evict_lru(&["lib".into()], 100).unwrap();
        assert_eq!(rep3.removed, 1);
        assert!(a.path.is_file());
        assert_eq!(idx.total_bytes().unwrap(), 2000);
        // Miss rows are not counted as bytes.
        idx.record_status(ArtKind::Poster, "m1", "miss", 400).unwrap();
        assert_eq!(idx.total_bytes().unwrap(), 2000);
    }

    #[test]
    fn seed_from_hub_reads_only_real_rows() {
        let hub = Connection::open_in_memory().unwrap();
        hub.execute_batch(
            "CREATE TABLE poster_cache (path TEXT PRIMARY KEY, poster_url TEXT, title TEXT,
                 status TEXT NOT NULL DEFAULT 'ok', updated_at INTEGER NOT NULL);
             CREATE TABLE backdrop_cache (path TEXT PRIMARY KEY, backdrop_url TEXT, title TEXT,
                 status TEXT NOT NULL DEFAULT 'ok', updated_at INTEGER NOT NULL);
             INSERT INTO poster_cache VALUES ('p1', 'https://image.tmdb.org/t/p/w342/k1.jpg', 'A', 'ok', 1);
             INSERT INTO poster_cache VALUES ('p2', 'https://image.tmdb.org/t/p/w342/k1.jpg', 'A dup', 'ok', 1);
             INSERT INTO poster_cache VALUES ('p3', 'https://image.tmdb.org/t/p/w342/k2.jpg', 'B', 'miss', 1);
             INSERT INTO poster_cache VALUES ('p4', NULL, 'C', 'ok', 1);
             INSERT INTO poster_cache VALUES ('p5', 'https://other.host/k3.jpg', 'D', 'ok', 1);
             INSERT INTO backdrop_cache VALUES ('p1', 'https://image.tmdb.org/t/p/w780/bd1.jpg', 'A', 'ok', 1);",
        )
        .unwrap();
        let items = seed_from_hub(&hub).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0], PrefetchItem {
            key: "k1".into(),
            kind: ArtKind::Poster,
            url: "https://image.tmdb.org/t/p/w342/k1.jpg".into(),
        });
        assert_eq!(items[1].key, "bd1");
        assert_eq!(items[1].kind, ArtKind::Backdrop);
        // A hub.db with no cache tables seeds nothing (honest empty).
        let bare = Connection::open_in_memory().unwrap();
        assert!(seed_from_hub(&bare).unwrap().is_empty());
    }

    struct FakeFetcher {
        ok: Vec<(String, Vec<u8>)>,
        missing: Vec<String>,
        retry: Vec<String>,
    }

    impl ArtFetcher for FakeFetcher {
        fn fetch(&self, url: &str) -> Result<Vec<u8>, FetchError> {
            if let Some((_, b)) = self.ok.iter().find(|(u, _)| u == url) {
                return Ok(b.clone());
            }
            if self.missing.iter().any(|u| u == url) {
                return Err(FetchError::NotFound);
            }
            if self.retry.iter().any(|u| u == url) {
                return Err(FetchError::Retryable("HTTP 503".into()));
            }
            Err(FetchError::NotFound)
        }
    }

    #[test]
    fn prefetch_is_resumable_and_honest() {
        let root = temp_root("prefetch");
        let idx = ArtIndex::open_in_memory(&root).unwrap();
        let good = url_for("good");
        let gone = url_for("gone");
        let flaky = url_for("flaky");
        let already = url_for("already");
        let bad = url_for("badbytes");
        // One already on disk from a previous run.
        idx.put(ArtKind::Poster, "already", &jpeg(1500), 10).unwrap();
        let items: Vec<PrefetchItem> = ["good", "gone", "flaky", "already", "badbytes"]
            .iter()
            .map(|k| PrefetchItem { key: k.to_string(), kind: ArtKind::Poster, url: url_for(k) })
            .collect();
        let fake = FakeFetcher {
            ok: vec![(good.clone(), jpeg(2500)), (bad.clone(), vec![1u8; 3000])],
            missing: vec![gone.clone()],
            retry: vec![flaky.clone()],
        };
        let rep = prefetch_with(&idx, &items, 4, 1000, &fake).unwrap();
        assert_eq!(rep, PrefetchReport { done: 1, skipped: 1, missing: 1, failed: 2 });
        assert!(idx.file_for(ArtKind::Poster, "good").unwrap().is_some());
        assert!(idx.file_for(ArtKind::Poster, "already").unwrap().is_some());
        assert!(idx.fresh_miss(ArtKind::Poster, "gone", 1000).unwrap());
        assert!(!idx.fresh_miss(ArtKind::Poster, "flaky", 1000).unwrap());
        // Bad bytes were not recorded as ok (still no file, no row).
        assert!(idx.file_for(ArtKind::Poster, "badbytes").unwrap().is_none());
        // Second run: same fake, later time -> good/already/gone skipped, flaky + badbytes fail again.
        let rep2 = prefetch_with(&idx, &items, 4, 2000, &fake).unwrap();
        assert_eq!(rep2, PrefetchReport { done: 0, skipped: 3, missing: 0, failed: 2 });
        // After the miss TTL a miss is retried (here: 404 again -> still missing).
        let later = 1000 + MISS_TTL.as_secs() as i64;
        let rep3 = prefetch_with(&idx, &items[1..2], 4, later, &fake).unwrap();
        assert_eq!(rep3.missing, 1);
        assert_eq!(rep3.skipped, 0);
        // Key not matching the URL is refused before any fetch.
        let _ = &already;
        let odd = vec![PrefetchItem { key: "other".into(), kind: ArtKind::Poster, url: good.clone() }];
        let rep4 = prefetch_with(&idx, &odd, 4, 3000, &fake).unwrap();
        assert_eq!(rep4.failed, 1);
    }

    #[test]
    fn http_fetcher_maps_transport_failure_to_retryable() {
        let f = HttpFetcher::new();
        // Port 1 refuses immediately — no network needed.
        let r = f.fetch("http://127.0.0.1:1/abc.jpg");
        assert!(matches!(r, Err(FetchError::Retryable(_))));
    }

    #[test]
    fn stats_and_open_existing_never_create_the_cache() {
        let data = temp_root("stats");
        let db = index_db_path(&data);
        let root = posters_root(&data);
        // Absent index -> Ok(None), and no file is created by the read.
        assert!(ArtIndex::open_existing(&db, &root).unwrap().is_none());
        assert!(!db.is_file());
        let idx = ArtIndex::open(&db, &root).unwrap();
        idx.put(ArtKind::Poster, "one", &jpeg(2000), 1).unwrap();
        idx.put(ArtKind::Backdrop, "two", &jpeg(3000), 2).unwrap();
        idx.record_status(ArtKind::Poster, "gone", "miss", 3).unwrap();
        // Miss rows do not count as files or bytes.
        assert_eq!(idx.stats().unwrap(), ArtStats { files: 2, bytes: 5000 });
        assert_eq!(idx.stats().unwrap().bytes, idx.total_bytes().unwrap());
        let reopened = ArtIndex::open_existing(&db, &root).unwrap().unwrap();
        assert_eq!(reopened.stats().unwrap(), ArtStats { files: 2, bytes: 5000 });
        // Empty existing cache is honest 0/0.
        let empty = temp_root("stats_empty");
        let eidx = ArtIndex::open(&index_db_path(&empty), &posters_root(&empty)).unwrap();
        assert_eq!(eidx.stats().unwrap(), ArtStats { files: 0, bytes: 0 });
        assert_eq!(cap_bytes_for_gb(4), 4 * 1024 * 1024 * 1024);
        assert_eq!(cap_bytes_for_gb(0), 0);
    }

    #[test]
    fn prefetch_reports_progress_for_every_item() {
        let root = temp_root("progress");
        let idx = ArtIndex::open_in_memory(&root).unwrap();
        idx.put(ArtKind::Poster, "already", &jpeg(1500), 10).unwrap();
        let items: Vec<PrefetchItem> = ["good", "gone", "already", "flaky"]
            .iter()
            .map(|k| PrefetchItem { key: k.to_string(), kind: ArtKind::Poster, url: url_for(k) })
            .collect();
        let fake = FakeFetcher {
            ok: vec![(url_for("good"), jpeg(2500))],
            missing: vec![url_for("gone")],
            retry: vec![url_for("flaky")],
        };
        let seen = std::sync::Mutex::new(Vec::<usize>::new());
        let cb = |n: usize| seen.lock().unwrap().push(n);
        let rep = prefetch_with_progress(&idx, &items, 1, 1000, &fake, &cb).unwrap();
        assert_eq!(rep, PrefetchReport { done: 1, skipped: 1, missing: 1, failed: 1 });
        let seen = seen.into_inner().unwrap();
        assert_eq!(seen, vec![1, 2, 3, 4], "one callback per item, 1-based");
        // Multi-worker run still reports each item exactly once.
        let seen2 = std::sync::Mutex::new(Vec::<usize>::new());
        let cb2 = |n: usize| seen2.lock().unwrap().push(n);
        let _ = prefetch_with_progress(&idx, &items, 4, 1000, &fake, &cb2).unwrap();
        let mut seen2 = seen2.into_inner().unwrap();
        seen2.sort_unstable();
        assert_eq!(seen2, vec![1, 2, 3, 4]);
    }
}
