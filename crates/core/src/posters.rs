//! TMDB poster/backdrop helper (ported from `E:/MediaHub/src-tauri/src/posters.rs`).
//!
//! Tauri-free port: the global `Inner` (hub.db handle behind a mutex + shared
//! HTTP client) became [`PosterStore`], which the caller owns. Everything that
//! was a `#[tauri::command]` is now a plain blocking method — M3/M4 run it off
//! the UI thread. NFO sidecar export (the second half of the source file) is
//! NOT ported yet; it needs `organize::parse_episode_info` and real file writes.
//!
//! Credentials: the SAME `tmdb_api_key` stored in the `settings` table — this
//! module never asks for a key of its own.
//!
//! HONESTY: only a real TMDB `poster_path` / `backdrop_path` is ever turned
//! into a URL. No key, no match, or a network failure → `None` (the UI shows a
//! gradient placeholder; nothing is invented).

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

const TMDB_BASE: &str = "https://api.themoviedb.org/3";
/// TMDB image CDN — cards use the 342px-wide variant (2:3 posters).
const TMDB_IMG: &str = "https://image.tmdb.org/t/p/w342";
/// TMDB image CDN — hero/backdrop art uses the 780px-wide variant (16:9).
const TMDB_BACKDROP_IMG: &str = "https://image.tmdb.org/t/p/w780";
/// A "no match" verdict is re-tried after this long (a hit never expires).
const MISS_TTL: Duration = Duration::from_secs(60 * 60 * 24 * 30);

/// Marker error string the frontend recognises as "TMDB key missing".
pub const NOT_CONNECTED: &str = "NOT_CONNECTED";

// ---------------------------------------------------------------------------
// Serialized types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
pub struct PosterReq {
    pub path: String,
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PosterRes {
    pub path: String,
    pub poster_url: Option<String>,
}

/// One resolved backdrop URL for a library path.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BackdropRes {
    pub path: String,
    pub backdrop_url: Option<String>,
}

// ---------------------------------------------------------------------------
// Store
// ---------------------------------------------------------------------------

/// Owns the connection used for the poster/backdrop cache tables and a shared
/// blocking HTTP client.
pub struct PosterStore {
    db: Mutex<Connection>,
    client: OnceLock<reqwest::blocking::Client>,
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Create the cache tables if they are missing (idempotent).
pub fn ensure_schema(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS poster_cache (
             path       TEXT PRIMARY KEY,
             poster_url TEXT,
             title      TEXT,
             status     TEXT    NOT NULL DEFAULT 'ok',
             updated_at INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS backdrop_cache (
             path         TEXT PRIMARY KEY,
             backdrop_url TEXT,
             title        TEXT,
             status       TEXT    NOT NULL DEFAULT 'ok',
             updated_at   INTEGER NOT NULL
         );",
    )
    .map_err(|e| format!("posters schema: {e}"))
}

impl PosterStore {
    /// Wrap an open connection. The cache schema is ensured lazily on first
    /// use so a read-only handle fails with a clear error only when a write
    /// is actually attempted.
    pub fn new(conn: Connection) -> Self {
        PosterStore {
            db: Mutex::new(conn),
            client: OnceLock::new(),
        }
    }

    fn client(&self) -> &reqwest::blocking::Client {
        self.client.get_or_init(|| {
            reqwest::blocking::Client::builder()
                .timeout(Duration::from_secs(12))
                .build()
                .unwrap_or_else(|_| reqwest::blocking::Client::new())
        })
    }

    fn ensure(&self) -> Result<(), String> {
        let g = self.db.lock().map_err(|e| e.to_string())?;
        ensure_schema(&g)
    }

    /// The TMDB key from `settings`, trimmed. `Err(NOT_CONNECTED)` when unset
    /// or blank.
    pub fn tmdb_key(&self) -> Result<String, String> {
        let g = self.db.lock().map_err(|e| e.to_string())?;
        let k: Option<String> = g
            .query_row(
                "SELECT value FROM settings WHERE key = 'tmdb_api_key'",
                [],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| format!("posters tmdb_key: {e}"))?;
        match k {
            Some(k) if !k.trim().is_empty() => Ok(k.trim().to_string()),
            _ => Err(NOT_CONNECTED.to_string()),
        }
    }
}

// ---------------------------------------------------------------------------
// Filename -> query string
// ---------------------------------------------------------------------------

/// True for a single filename token that is a release/encoding tag, not part
/// of the actual title (so it never pollutes the TMDB search).
fn is_release_tag(low: &str) -> bool {
    const EXACT: &[&str] = &[
        "bluray", "blu", "ray", "brrip", "bdrip", "bdremux", "remux", "dvdrip", "dvd",
        "webrip", "web", "webdl", "web-dl", "hdtv", "hdrip", "hdcam", "cam", "ts", "tc",
        "x264", "x265", "h264", "h265", "hevc", "avc", "av1", "xvid", "divx",
        "aac", "ac3", "eac3", "dts", "dtshd", "dd", "ddp", "ddp5", "truehd", "atmos",
        "flac", "mp3", "opus", "5", "7", "1", "2", "0", "ch", "5.1", "7.1", "2.0",
        "proper", "repack", "extended", "remastered", "unrated", "directors", "cut",
        "multi", "dual", "audio", "subs", "sub", "subbed", "dubbed", "hdr", "sdr",
        "dv", "10bit", "8bit", "hdr10", "hlg", "yify", "yts", "rarbg",
        "nf", "amzn", "dsnp", "hmax", "atvp", "pcok", "imax", "uhd", "hd", "sd",
        "full", "3d", "2d", "sbs", "ou", "hsbs", "half", "h-sbs", "h-ou",
    ];
    if EXACT.contains(&low) {
        return true;
    }
    // Resolution tokens: 480p / 720p / 1080p / 1440p / 2160p / 4k / 8k.
    if low == "4k" || low == "8k" {
        return true;
    }
    if low.ends_with('p') {
        let head = &low[..low.len() - 1];
        if !head.is_empty() && head.chars().all(|c| c.is_ascii_digit()) {
            return true;
        }
    }
    false
}

/// A 4-digit year token (1880..2099), used to drop the year from the query.
fn is_year(tok: &str) -> bool {
    tok.len() == 4
        && tok.chars().all(|c| c.is_ascii_digit())
        && matches!(tok.parse::<u32>(), Ok(y) if (1880..=2099).contains(&y))
}

/// Turn a display title / filename into a clean TMDB query ("Big Buck Bunny"
/// from "Big.Buck.Bunny.2008.1080p.BluRay.x264.mkv").
pub fn clean_query(title: &str) -> String {
    let name = title.rsplit(['/', '\\']).next().unwrap_or(title);
    // Drop a short trailing extension (.mkv, .mp4, .avi, …) but keep the rest.
    let name = match name.rfind('.') {
        Some(i) if i > 0 && name.len() - i <= 5 => &name[..i],
        _ => name,
    };
    // Cut a trailing catalog/format suffix — e.g. NEPU's "Title — Full HD · Full
    // HD" or "Title — 3D · 3D". Real filenames never use these separators.
    let name = match name.find(['\u{2014}', '\u{2013}', '\u{00B7}', '|']) {
        Some(i) if i > 0 => &name[..i],
        _ => name,
    };
    let base = name.replace(['.', '_'], " ");
    let mut out: Vec<&str> = Vec::new();
    for tok in base.split_whitespace() {
        let trimmed = tok.trim_matches(|c: char| !c.is_alphanumeric());
        if trimmed.is_empty() {
            continue;
        }
        let low = trimmed.to_ascii_lowercase();
        if is_release_tag(&low) || is_year(&low) {
            continue;
        }
        out.push(trimmed);
    }
    out.join(" ").trim().to_string()
}

fn urlencode(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                o.push(b as char)
            }
            b' ' => o.push_str("%20"),
            _ => o.push_str(&format!("%{b:02X}")),
        }
    }
    o
}

// ---------------------------------------------------------------------------
// TMDB search
// ---------------------------------------------------------------------------

/// Shared `/search/multi` call body: pick the first non-person result with a
/// non-empty `path_field`, as `prefix` + path. `Ok(None)` = clean "no match";
/// `Err` = transport/HTTP failure.
fn lookup_field(
    title: &str,
    key: &str,
    client: &reqwest::blocking::Client,
    path_field: &str,
    prefix: &str,
) -> Result<Option<String>, String> {
    let q = clean_query(title);
    if q.is_empty() {
        return Ok(None);
    }
    let url = format!(
        "{TMDB_BASE}/search/multi?api_key={}&language=en-US&query={}&page=1&include_adult=false",
        urlencode(key),
        urlencode(&q)
    );
    let resp = client
        .get(&url)
        .send()
        .map_err(|e| format!("TMDB request failed: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("TMDB HTTP {}", status.as_u16()));
    }
    let body = resp.text().map_err(|e| format!("TMDB body: {e}"))?;
    let v: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("TMDB json: {e}"))?;
    Ok(pick_image_from_body(&v, path_field, prefix))
}

/// Pure: first non-person result in a `/search/multi` body that has a
/// non-empty `path_field`, returned as `prefix` + path.
fn pick_image_from_body(v: &serde_json::Value, path_field: &str, prefix: &str) -> Option<String> {
    let arr = v
        .get("results")
        .and_then(|r| r.as_array())
        .cloned()
        .unwrap_or_default();
    for r in arr {
        let mt = r.get("media_type").and_then(|m| m.as_str()).unwrap_or("");
        if mt == "person" {
            continue;
        }
        if let Some(p) = r.get(path_field).and_then(|p| p.as_str()) {
            if !p.is_empty() {
                return Some(format!("{prefix}{p}"));
            }
        }
    }
    None
}

/// Query TMDB `/search/multi` for `title`, first non-empty `poster_path` (w342).
fn lookup(title: &str, key: &str, client: &reqwest::blocking::Client) -> Result<Option<String>, String> {
    lookup_field(title, key, client, "poster_path", TMDB_IMG)
}

/// Query TMDB `/search/multi` for `title`, first non-empty `backdrop_path` (w780).
fn lookup_backdrop(title: &str, key: &str, client: &reqwest::blocking::Client) -> Result<Option<String>, String> {
    lookup_field(title, key, client, "backdrop_path", TMDB_BACKDROP_IMG)
}

// ---------------------------------------------------------------------------
// Cache helpers (the two caches differ only in column name + table name)
// ---------------------------------------------------------------------------

/// `(url_column, table)` pairs.
const POSTER_TABLE: (&str, &str) = ("poster_url", "poster_cache");
const BACKDROP_TABLE: (&str, &str) = ("backdrop_url", "backdrop_cache");

/// Cached URL for a path. `Ok(Some(url))` = known hit, `Ok(None)` = unknown OR
/// a cached miss (fresh-vs-stale is decided by `cache_is_fresh_miss`).
fn cache_get(s: &PosterStore, t: (&str, &str), path: &str) -> Result<Option<String>, String> {
    let (url_col, table) = t;
    let g = s.db.lock().map_err(|e| e.to_string())?;
    let row: Option<(Option<String>, String, i64)> = g
        .query_row(
            &format!("SELECT {url_col}, status, updated_at FROM {table} WHERE path = ?1"),
            [path],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(|e| format!("{table} cache_get: {e}"))?;
    match row {
        None => Ok(None),
        Some((url, status, _updated)) => {
            if status == "ok" {
                Ok(url) // a hit never expires
            } else {
                Ok(None) // miss or unknown: caller checks freshness
            }
        }
    }
}

/// True when a fresh miss row exists (so a fetch can skip the network). A
/// stale miss (older than `MISS_TTL`) returns false so it is retried.
fn cache_is_fresh_miss(s: &PosterStore, t: (&str, &str), path: &str) -> Result<bool, String> {
    let (_, table) = t;
    let g = s.db.lock().map_err(|e| e.to_string())?;
    let row: Option<(String, i64)> = g
        .query_row(
            &format!("SELECT status, updated_at FROM {table} WHERE path = ?1"),
            [path],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(|e| format!("{table} cache miss check: {e}"))?;
    Ok(is_fresh_miss_row(row, now_secs()))
}

/// Pure TTL rule: a `miss` row within `MISS_TTL` of `now` is fresh.
fn is_fresh_miss_row(row: Option<(String, i64)>, now: i64) -> bool {
    matches!(row, Some((st, up)) if st == "miss" && now - up < MISS_TTL.as_secs() as i64)
}

/// Store a verdict for `path` (`Some(url)` = hit, `None` = clean miss).
fn cache_put(s: &PosterStore, t: (&str, &str), path: &str, title: &str, url: Option<&str>) -> Result<(), String> {
    let (url_col, table) = t;
    let (status, u) = match url {
        Some(u) => ("ok", Some(u)),
        None => ("miss", None),
    };
    let g = s.db.lock().map_err(|e| e.to_string())?;
    g.execute(
        &format!(
            "INSERT INTO {table} (path, {url_col}, title, status, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(path) DO UPDATE SET
                 {url_col}  = excluded.{url_col},
                 title      = excluded.title,
                 status     = excluded.status,
                 updated_at = excluded.updated_at"
        ),
        rusqlite::params![path, u, title, status, now_secs()],
    )
    .map_err(|e| format!("{table} cache_put: {e}"))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Cache-write policy
// ---------------------------------------------------------------------------

/// What to do with a finished TMDB lookup w.r.t. the cache.
#[derive(Debug, Clone, PartialEq)]
pub enum CacheOp {
    /// The lookup produced a decided verdict — a hit `Some(url)` or a clean
    /// `Ok(None)` no-match — which is safe to persist.
    Store(Option<String>),
    /// The lookup failed (transport/HTTP error). Do NOT persist, so the item
    /// is retried on the next fetch rather than frozen as a 30-day miss. H2.
    Skip,
}

/// Classify a lookup `Result` into a cache write decision. H2.
fn cache_op(r: Result<Option<String>, String>) -> CacheOp {
    match r {
        Ok(u) => CacheOp::Store(u),
        Err(_) => CacheOp::Skip,
    }
}

// ---------------------------------------------------------------------------
// Operations (were `#[tauri::command]`s)
// ---------------------------------------------------------------------------

impl PosterStore {
    /// Fast, network-free lookup of already-known poster URLs. Returns only
    /// rows with a real URL (misses are omitted).
    pub fn poster_cache_lookup(&self, paths: &[String]) -> Result<Vec<PosterRes>, String> {
        self.ensure()?;
        let mut out = Vec::new();
        for path in paths {
            if let Some(url) = cache_get(self, POSTER_TABLE, path)? {
                out.push(PosterRes {
                    path: path.clone(),
                    poster_url: Some(url),
                });
            }
        }
        Ok(out)
    }

    /// Resolve poster URLs for items not already cached. TMDB is queried in
    /// parallel (bounded workers). A real hit and a genuine no-match are
    /// cached; a transport/HTTP error is NOT (H2). Errors `NOT_CONNECTED` when
    /// no TMDB key is configured.
    pub fn poster_fetch(&self, items: Vec<PosterReq>) -> Result<Vec<PosterRes>, String> {
        let key = self.tmdb_key()?;
        self.ensure()?;
        let client = self.client();

        let mut results: Vec<PosterRes> = Vec::with_capacity(items.len());
        let mut queue: Vec<PosterReq> = Vec::new();
        for it in items {
            if let Some(url) = cache_get(self, POSTER_TABLE, &it.path)? {
                results.push(PosterRes { path: it.path, poster_url: Some(url) });
            } else if cache_is_fresh_miss(self, POSTER_TABLE, &it.path)? {
                results.push(PosterRes { path: it.path, poster_url: None });
            } else {
                queue.push(it);
            }
        }

        if !queue.is_empty() {
            let queue = Mutex::new(queue);
            let done = Mutex::new(Vec::<PosterRes>::new());
            let workers = queue.lock().map(|q| q.len()).unwrap_or(0).min(6).max(1);
            std::thread::scope(|scope| {
                for _ in 0..workers {
                    scope.spawn(|| loop {
                        let it = match queue.lock() {
                            Ok(mut q) => match q.pop() { Some(x) => x, None => break },
                            Err(_) => break,
                        };
                        // H2: only a decided verdict is cached.
                        let url = match cache_op(lookup(&it.title, &key, client)) {
                            CacheOp::Store(u) => {
                                let _ = cache_put(self, POSTER_TABLE, &it.path, &it.title, u.as_deref());
                                u
                            }
                            CacheOp::Skip => None,
                        };
                        if let Ok(mut d) = done.lock() {
                            d.push(PosterRes { path: it.path, poster_url: url });
                        }
                    });
                }
            });
            results.extend(done.into_inner().map_err(|e| e.to_string())?);
        }

        Ok(results)
    }

    /// Fast, network-free lookup of already-known backdrop URLs.
    pub fn backdrop_cache_lookup(&self, paths: &[String]) -> Result<Vec<BackdropRes>, String> {
        self.ensure()?;
        let mut out = Vec::new();
        for path in paths {
            if let Some(url) = cache_get(self, BACKDROP_TABLE, path)? {
                out.push(BackdropRes { path: path.clone(), backdrop_url: Some(url) });
            }
        }
        Ok(out)
    }

    /// Resolve TMDB backdrop URLs (w780) for library paths. Each path's title
    /// comes from `library_items`, else the last poster lookup's cached title;
    /// no known title → honest `None`, nothing cached. Same cache policy as
    /// [`Self::poster_fetch`].
    pub fn backdrop_fetch(&self, paths: Vec<String>) -> Result<Vec<BackdropRes>, String> {
        let key = self.tmdb_key()?;
        self.ensure()?;
        let client = self.client();

        let mut results: Vec<BackdropRes> = Vec::with_capacity(paths.len());
        let mut queue: Vec<(String, String)> = Vec::new();
        for path in paths {
            if let Some(url) = cache_get(self, BACKDROP_TABLE, &path)? {
                results.push(BackdropRes { path, backdrop_url: Some(url) });
            } else if cache_is_fresh_miss(self, BACKDROP_TABLE, &path)? {
                results.push(BackdropRes { path, backdrop_url: None });
            } else {
                match self.title_for_path(&path)? {
                    Some(title) => queue.push((path, title)),
                    None => results.push(BackdropRes { path, backdrop_url: None }),
                }
            }
        }

        if !queue.is_empty() {
            let queue = Mutex::new(queue);
            let done = Mutex::new(Vec::<BackdropRes>::new());
            let workers = queue.lock().map(|q| q.len()).unwrap_or(0).min(6).max(1);
            std::thread::scope(|scope| {
                for _ in 0..workers {
                    scope.spawn(|| loop {
                        let (path, title) = match queue.lock() {
                            Ok(mut q) => match q.pop() { Some(x) => x, None => break },
                            Err(_) => break,
                        };
                        // H2: never cache a transport/HTTP error as a 30-day miss.
                        let url = match cache_op(lookup_backdrop(&title, &key, client)) {
                            CacheOp::Store(u) => {
                                let _ = cache_put(self, BACKDROP_TABLE, &path, &title, u.as_deref());
                                u
                            }
                            CacheOp::Skip => None,
                        };
                        if let Ok(mut d) = done.lock() {
                            d.push(BackdropRes { path, backdrop_url: url });
                        }
                    });
                }
            });
            results.extend(done.into_inner().map_err(|e| e.to_string())?);
        }

        Ok(results)
    }

    /// Best-effort title for a library path: the `library_items` title if
    /// known, else the last title a poster lookup cached.
    fn title_for_path(&self, path: &str) -> Result<Option<String>, String> {
        let g = self.db.lock().map_err(|e| e.to_string())?;
        let from_lib: Option<String> = g
            .query_row("SELECT title FROM library_items WHERE path = ?1", [path], |r| r.get(0))
            .optional()
            .map_err(|e| format!("backdrop title lookup: {e}"))?;
        if let Some(t) = from_lib.filter(|t| !t.trim().is_empty()) {
            return Ok(Some(t));
        }
        let from_poster: Option<String> = g
            .query_row("SELECT title FROM poster_cache WHERE path = ?1", [path], |r| r.get(0))
            .optional()
            .map_err(|e| format!("backdrop title lookup: {e}"))?;
        Ok(from_poster.filter(|t| !t.trim().is_empty()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store() -> PosterStore {
        let conn = Connection::open_in_memory().expect("in-memory db");
        conn.execute_batch(
            "CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE library_items (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 path TEXT NOT NULL UNIQUE,
                 title TEXT NOT NULL,
                 kind TEXT NOT NULL DEFAULT 'movie',
                 added_at INTEGER NOT NULL DEFAULT 0,
                 last_played_at INTEGER
             );",
        )
        .expect("base schema");
        ensure_schema(&conn).expect("cache schema");
        PosterStore::new(conn)
    }

    fn set_key(s: &PosterStore, key: &str) {
        s.db.lock()
            .unwrap()
            .execute(
                "INSERT INTO settings (key, value) VALUES ('tmdb_api_key', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                [key],
            )
            .unwrap();
    }

    #[test]
    fn cq() {
        assert_eq!(clean_query("Project Hail Mary \u{2014} Full HD \u{00b7} Full HD"), "Project Hail Mary");
        assert_eq!(clean_query("[3D] The Fall Guy \u{2014} 3D \u{00b7} 3D"), "The Fall Guy");
        assert_eq!(clean_query("Big.Buck.Bunny.2008.1080p.BluRay.x264.mkv"), "Big Buck Bunny");
        assert_eq!(clean_query("/movies/The.Matrix.1999.2160p.mkv"), "The Matrix");
    }

    #[test]
    fn pick_skips_people_and_empty_paths() {
        let v = serde_json::json!({
            "results": [
                {"media_type": "person", "poster_path": "/p.jpg"},
                {"media_type": "movie", "poster_path": ""},
                {"media_type": "tv", "poster_path": "/x.jpg"}
            ]
        });
        assert_eq!(
            pick_image_from_body(&v, "poster_path", TMDB_IMG).as_deref(),
            Some("https://image.tmdb.org/t/p/w342/x.jpg")
        );
        let none = serde_json::json!({"results": []});
        assert_eq!(pick_image_from_body(&none, "backdrop_path", TMDB_BACKDROP_IMG), None);
        // person-only results → no artwork.
        let only_person = serde_json::json!({"results": [{"media_type": "person", "backdrop_path": "/b.jpg"}]});
        assert_eq!(pick_image_from_body(&only_person, "backdrop_path", TMDB_BACKDROP_IMG), None);
    }

    #[test]
    fn poster_cache_roundtrip_and_ttl() {
        let s = temp_store();
        let p = "D:/movies/Some.Movie.2020.mkv";
        let url = "https://image.tmdb.org/t/p/w342/abc.jpg";

        // Unknown → no hit, not a fresh miss.
        assert_eq!(cache_get(&s, POSTER_TABLE, p).unwrap(), None);
        assert!(!cache_is_fresh_miss(&s, POSTER_TABLE, p).unwrap());

        // Hit never expires.
        cache_put(&s, POSTER_TABLE, p, "Some Movie", Some(url)).unwrap();
        assert_eq!(cache_get(&s, POSTER_TABLE, p).unwrap().as_deref(), Some(url));
        assert!(!cache_is_fresh_miss(&s, POSTER_TABLE, p).unwrap());

        // Clean miss → fresh for MISS_TTL.
        cache_put(&s, POSTER_TABLE, p, "Some Movie", None).unwrap();
        assert_eq!(cache_get(&s, POSTER_TABLE, p).unwrap(), None);
        assert!(cache_is_fresh_miss(&s, POSTER_TABLE, p).unwrap());

        // Stale miss → retried (not fresh anymore); cache_get still None.
        {
            let g = s.db.lock().unwrap();
            g.execute(
                "UPDATE poster_cache SET updated_at = updated_at - ?1 WHERE path = ?2",
                rusqlite::params![MISS_TTL.as_secs() as i64 + 1, p],
            )
            .unwrap();
        }
        assert_eq!(cache_get(&s, POSTER_TABLE, p).unwrap(), None);
        assert!(!cache_is_fresh_miss(&s, POSTER_TABLE, p).unwrap());

        // A new hit replaces the miss.
        cache_put(&s, POSTER_TABLE, p, "Some Movie", Some(url)).unwrap();
        assert_eq!(cache_get(&s, POSTER_TABLE, p).unwrap().as_deref(), Some(url));

        // Pure TTL rule edge: exactly MISS_TTL old is stale.
        let ttl = MISS_TTL.as_secs() as i64;
        assert!(is_fresh_miss_row(Some(("miss".into(), 1000)), 1000 + ttl - 1));
        assert!(!is_fresh_miss_row(Some(("miss".into(), 1000)), 1000 + ttl));
        assert!(!is_fresh_miss_row(Some(("ok".into(), 1000)), 1001));
        assert!(!is_fresh_miss_row(None, 1001));
    }

    #[test]
    fn backdrop_cache_roundtrip() {
        let s = temp_store();
        let p = "test:backdrop:roundtrip";
        let url = "https://image.tmdb.org/t/p/w780/abc.jpg";
        cache_put(&s, BACKDROP_TABLE, p, "Some Title", Some(url)).unwrap();
        assert_eq!(cache_get(&s, BACKDROP_TABLE, p).unwrap().as_deref(), Some(url));
        assert!(!cache_is_fresh_miss(&s, BACKDROP_TABLE, p).unwrap());

        cache_put(&s, BACKDROP_TABLE, p, "Some Title", None).unwrap();
        assert!(cache_get(&s, BACKDROP_TABLE, p).unwrap().is_none());
        assert!(cache_is_fresh_miss(&s, BACKDROP_TABLE, p).unwrap());
    }

    /// H2: a transport/HTTP error must NOT be cached as a decided verdict,
    /// while a hit and a clean no-match are.
    #[test]
    fn cache_op_only_persists_decided_verdicts() {
        assert_eq!(cache_op(Err("TMDB HTTP 503".into())), CacheOp::Skip);
        assert_eq!(cache_op(Err("TMDB request failed: timeout".into())), CacheOp::Skip);
        assert_eq!(cache_op(Ok(None)), CacheOp::Store(None));
        assert_eq!(
            cache_op(Ok(Some("https://image.tmdb.org/t/p/w342/x.jpg".into()))),
            CacheOp::Store(Some("https://image.tmdb.org/t/p/w342/x.jpg".into()))
        );
    }

    /// No key configured → `NOT_CONNECTED` from tmdb_key and both fetch ops,
    /// with no network call; cache lookups still work offline.
    #[test]
    fn no_key_is_not_connected() {
        let s = temp_store();
        assert_eq!(s.tmdb_key().unwrap_err(), NOT_CONNECTED);
        assert_eq!(
            s.poster_fetch(vec![PosterReq { path: "p".into(), title: "T".into() }]).unwrap_err(),
            NOT_CONNECTED
        );
        assert_eq!(s.backdrop_fetch(vec!["p".into()]).unwrap_err(), NOT_CONNECTED);
        assert!(s.poster_cache_lookup(&["p".into()]).unwrap().is_empty());
        assert!(s.backdrop_cache_lookup(&["p".into()]).unwrap().is_empty());

        // Blank key is treated as unset; a real key is returned trimmed.
        set_key(&s, "   ");
        assert_eq!(s.tmdb_key().unwrap_err(), NOT_CONNECTED);
        set_key(&s, " abc123 ");
        assert_eq!(s.tmdb_key().unwrap(), "abc123");
    }

    /// A fresh miss short-circuits the network path in `poster_fetch`: with a
    /// key present, a cached fresh miss returns None without calling TMDB.
    #[test]
    fn fresh_miss_skips_fetch() {
        let s = temp_store();
        set_key(&s, "k");
        let p = "D:/movies/Cached.Miss.2001.mkv";
        cache_put(&s, POSTER_TABLE, p, "Cached Miss", None).unwrap();
        let res = s
            .poster_fetch(vec![PosterReq { path: p.into(), title: "Cached Miss".into() }])
            .unwrap();
        assert_eq!(res, vec![PosterRes { path: p.into(), poster_url: None }]);
    }

    /// A known hit is served from cache without network even with a key set.
    #[test]
    fn cached_hit_skips_fetch() {
        let s = temp_store();
        set_key(&s, "k");
        let p = "D:/movies/Hit.2001.mkv";
        let url = "https://image.tmdb.org/t/p/w342/hit.jpg";
        cache_put(&s, POSTER_TABLE, p, "Hit", Some(url)).unwrap();
        let res = s
            .poster_fetch(vec![PosterReq { path: p.into(), title: "Hit".into() }])
            .unwrap();
        assert_eq!(res, vec![PosterRes { path: p.into(), poster_url: Some(url.into()) }]);
        // Network-free cache lookup returns only hits.
        let hits = s.poster_cache_lookup(&[p.into(), "D:/movies/other.mkv".into()]).unwrap();
        assert_eq!(hits, vec![PosterRes { path: p.into(), poster_url: Some(url.into()) }]);
        let bd = s.backdrop_cache_lookup(&[p.into()]).unwrap();
        assert!(bd.is_empty());
    }

    /// Backdrop title comes from library_items, else poster_cache; no title →
    /// honest None with nothing cached.
    #[test]
    fn backdrop_title_lookup() {
        let s = temp_store();
        s.db.lock()
            .unwrap()
            .execute(
                "INSERT INTO library_items (path, title) VALUES (?1, ?2)",
                rusqlite::params!["lib:path", "Library Title"],
            )
            .unwrap();
        cache_put(&s, POSTER_TABLE, "poster:path", "Poster Title", None).unwrap();
        assert_eq!(s.title_for_path("lib:path").unwrap().as_deref(), Some("Library Title"));
        assert_eq!(s.title_for_path("poster:path").unwrap().as_deref(), Some("Poster Title"));
        assert_eq!(s.title_for_path("unknown:path").unwrap(), None);

        set_key(&s, "k");
        let res = s.backdrop_fetch(vec!["unknown:path".into()]).unwrap();
        assert_eq!(res, vec![BackdropRes { path: "unknown:path".into(), backdrop_url: None }]);
    }
}
