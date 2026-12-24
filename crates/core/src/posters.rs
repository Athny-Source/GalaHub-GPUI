//! TMDB poster/backdrop helper (ported from `E:/MediaHub/src-tauri/src/posters.rs`).
//!
//! Tauri-free port: the global `Inner` (hub.db handle behind a mutex + shared
//! HTTP client) became [`PosterStore`], which the caller owns. Everything that
//! was a `#[tauri::command]` is now a plain blocking method — M3/M4 run it off
//! the UI thread. The NFO sidecar export half (`export_nfo`) is ported too:
//! it writes `<stem>.nfo` / `<stem>-poster.jpg` next to the media file and is
//! gated behind an explicit [`WriteConsent::Granted`].
//!
//! Credentials: the SAME `tmdb_api_key` stored in the `settings` table — this
//! module never asks for a key of its own.
//!
//! HONESTY: only a real TMDB `poster_path` / `backdrop_path` is ever turned
//! into a URL. No key, no match, or a network failure → `None` (the UI shows a
//! gradient placeholder; nothing is invented).

use std::io::Write as _;
use std::path::{Path, PathBuf};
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
pub(crate) const MISS_TTL: Duration = Duration::from_secs(60 * 60 * 24 * 30);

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

pub(crate) fn urlencode(s: &str) -> String {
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

    /// Record a known poster URL for `path` (status `ok`) so the app's art
    /// resolver can map `path -> on-disk file`. Upsert; used by
    /// [`fill_posters`] for explicit URLs (e.g. recommendation posters).
    pub fn remember_poster(&self, path: &str, title: &str, url: &str) -> Result<(), String> {
        self.ensure()?;
        cache_put(self, POSTER_TABLE, path, title, Some(url))
    }

    /// Network-free poster URL for `path`, only when the hub.db row is `ok`
    /// (a miss / absent row / query error yields `None`).
    pub fn cached_poster_url(&self, path: &str) -> Option<String> {
        cache_get(self, POSTER_TABLE, path).ok().flatten()
    }
}

// ---------------------------------------------------------------------------
// Poster cache fill (hub.db mapping + on-disk file in one call)
// ---------------------------------------------------------------------------
//
// The GPUI port renders cards from ON-DISK files (`art::poster_for(keys,
// data_dir, path)`) keyed by the hub.db `poster_cache` mapping. Nothing fills
// that cache automatically, so [`fill_posters`] composes the two existing
// halves:
//
//   1. resolve a TMDB w342 URL per item — an explicit URL (e.g. a
//      recommendation's `poster`), else the hub.db `poster_cache` hit, else a
//      `/search/multi` lookup by title ([`PosterStore::poster_fetch`]);
//   2. download the URL into the on-disk store + index it
//      ([`crate::poster_store`]), and record the `path -> URL` mapping in hub.db.
//
// Honest outcomes only: a real URL that downloads is `Filled`; art already on
// disk is `Already`; TMDB finding nothing is `NoMatch`; any failure (missing
// key, transport/HTTP, bad bytes, non-TMDB URL) is `Error` with its message.
// Nothing is invented.

/// One item the caller wants poster art for: a library path + title, or a
/// recommendation path with an explicit poster URL.
#[derive(Debug, Clone, PartialEq)]
pub struct FillItem {
    /// hub.db `poster_cache.path` — the library path (or source key) the card
    /// is rendered for.
    pub path: String,
    /// Display title, used for the TMDB lookup when no URL is known.
    pub title: String,
    /// Explicit TMDB w342 poster URL (e.g. a recommendation's `poster`), else
    /// `None` to use the hub cache / title lookup.
    pub poster_url: Option<String>,
}

/// Per-item fill verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FillOutcome {
    /// A real image was downloaded and stored (index row `ok`, file on disk).
    Filled,
    /// Art was already present on disk for the resolved URL's key.
    Already,
    /// No usable poster (TMDB had no match, or a cached/known miss).
    NoMatch,
    /// A real failure: missing key, transport/HTTP error, bad bytes,
    /// non-TMDB URL, or a write/index error.
    Error,
}

/// Result for one [`FillItem`].
#[derive(Debug, Clone, PartialEq)]
pub struct FillResult {
    pub path: String,
    pub outcome: FillOutcome,
    /// TMDB image stem when a URL was resolved (the on-disk `posters/<size>/
    /// <key>.jpg` name and the hub.db art key).
    pub key: Option<String>,
    /// On-disk image path when one exists (`Filled` / `Already`).
    pub file: Option<PathBuf>,
    /// The resolved poster URL, when one was found.
    pub poster_url: Option<String>,
    /// Real error text for `Error` outcomes (`None` otherwise).
    pub error: Option<String>,
}

/// Keep the first item per `path` (stable order) — a library page can list the
/// same path twice; filling it twice would just waste a download.
pub fn dedupe_items(items: &[FillItem]) -> Vec<FillItem> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for it in items {
        if seen.insert(it.path.as_str()) {
            out.push(it.clone());
        }
    }
    out
}

/// Art slot a TMDB image URL belongs to: `/w780/` is a backdrop, everything
/// else (e.g. `/w342/`) is a poster.
fn kind_for_url(url: &str) -> crate::poster_store::ArtKind {
    if url.contains("/w780/") {
        crate::poster_store::ArtKind::Backdrop
    } else {
        crate::poster_store::ArtKind::Poster
    }
}

/// [`fill_posters`] with an injectable fetch seam (offline tests). Resolves
/// URLs first (one batched `poster_fetch` for the items that need TMDB), then
/// downloads/stores each item and returns one [`FillResult`] per unique path.
pub fn fill_posters_with(
    store: &PosterStore,
    index: &crate::poster_store::ArtIndex,
    items: &[FillItem],
    now: i64,
    fetcher: &dyn crate::poster_store::ArtFetcher,
) -> Vec<FillResult> {
    let items = dedupe_items(items);
    if items.is_empty() {
        return Vec::new();
    }

    // Step 1: resolve a poster URL per item (network-free when possible).
    let mut urls: Vec<Option<String>> = vec![None; items.len()];
    let mut resolve_err: Vec<Option<String>> = vec![None; items.len()];
    let mut need_tmdb: Vec<usize> = Vec::new();
    for (i, it) in items.iter().enumerate() {
        let explicit = it.poster_url.as_deref().map(str::trim).filter(|u| !u.is_empty());
        if let Some(u) = explicit {
            urls[i] = Some(u.to_string());
        } else if let Some(u) = store.cached_poster_url(&it.path) {
            urls[i] = Some(u);
        } else {
            need_tmdb.push(i);
        }
    }
    if !need_tmdb.is_empty() {
        let reqs: Vec<PosterReq> = need_tmdb
            .iter()
            .map(|&i| PosterReq { path: items[i].path.clone(), title: items[i].title.clone() })
            .collect();
        match store.poster_fetch(reqs) {
            Ok(res) => {
                for r in res {
                    if let Some(i) = items.iter().position(|it| it.path == r.path) {
                        if let Some(u) = r.poster_url {
                            urls[i] = Some(u);
                        }
                    }
                }
            }
            Err(e) => {
                for &i in &need_tmdb {
                    resolve_err[i] = Some(e.clone());
                }
            }
        }
    }

    // Step 2: download + index + record the hub mapping, one item at a time.
    let mut out = Vec::with_capacity(items.len());
    for (i, it) in items.iter().enumerate() {
        let base = |outcome: FillOutcome| FillResult {
            path: it.path.clone(),
            outcome,
            key: None,
            file: None,
            poster_url: None,
            error: None,
        };
        if let Some(e) = &resolve_err[i] {
            out.push(FillResult { error: Some(e.clone()), ..base(FillOutcome::Error) });
            continue;
        }
        let Some(url) = urls[i].clone() else {
            out.push(base(FillOutcome::NoMatch));
            continue;
        };
        let Some(key) = crate::poster_store::key_from_url(&url) else {
            out.push(FillResult {
                poster_url: Some(url),
                error: Some("not a TMDB image URL".into()),
                ..base(FillOutcome::Error)
            });
            continue;
        };
        let kind = kind_for_url(&url);
        // Record the path -> URL mapping so the app's art resolver can find the
        // file (best-effort: a read-only / locked hub.db must not lose the art).
        let _ = store.remember_poster(&it.path, &it.title, &url);

        match index.file_for(kind, &key) {
            Ok(Some(f)) => {
                out.push(FillResult {
                    key: Some(key),
                    file: Some(f),
                    poster_url: Some(url),
                    ..base(FillOutcome::Already)
                });
                continue;
            }
            Ok(None) => {}
            Err(e) => {
                out.push(FillResult {
                    key: Some(key),
                    poster_url: Some(url),
                    error: Some(e),
                    ..base(FillOutcome::Error)
                });
                continue;
            }
        }
        if matches!(index.fresh_miss(kind, &key, now), Ok(true)) {
            out.push(FillResult { key: Some(key), poster_url: Some(url), ..base(FillOutcome::NoMatch) });
            continue;
        }
        match fetcher.fetch(&url) {
            Ok(bytes) => match index.put(kind, &key, &bytes, now) {
                Ok(w) => out.push(FillResult {
                    key: Some(key),
                    file: Some(w.path),
                    poster_url: Some(url),
                    ..base(FillOutcome::Filled)
                }),
                Err(e) => out.push(FillResult {
                    key: Some(key),
                    poster_url: Some(url),
                    error: Some(e),
                    ..base(FillOutcome::Error)
                }),
            },
            Err(crate::poster_store::FetchError::NotFound) => {
                let _ = index.record_status(kind, &key, "miss", now);
                out.push(FillResult { key: Some(key), poster_url: Some(url), ..base(FillOutcome::NoMatch) });
            }
            Err(crate::poster_store::FetchError::Retryable(e)) => out.push(FillResult {
                key: Some(key),
                poster_url: Some(url),
                error: Some(e),
                ..base(FillOutcome::Error)
            }),
        }
    }
    out
}

/// Fill poster art for `items`: resolve a TMDB poster per item, download it
/// into the on-disk store under `<data dir>/posters/`, and record the
/// `path -> URL` mapping in the hub.db `poster_cache` table. Blocking (real
/// HTTP, bounded by the [`crate::poster_store`] rules) — call it from a
/// background task off the UI thread. Returns one [`FillResult`] per unique
/// path; nothing is fabricated.
pub fn fill_posters(
    store: &PosterStore,
    index: &crate::poster_store::ArtIndex,
    items: &[FillItem],
) -> Vec<FillResult> {
    fill_posters_with(
        store,
        index,
        items,
        crate::poster_store::now(),
        &crate::poster_store::HttpFetcher::new(),
    )
}

// ---------------------------------------------------------------------------
// NFO + poster sidecar export (Jellyfin / Plex conventions)
// ---------------------------------------------------------------------------
//
// Writes `<stem>.nfo` (Jellyfin/Plex-parseable XML) and, when a poster is
// available, `<stem>-poster.jpg` NEXT TO the media file. Nothing is fabricated:
// fields come from a real TMDB match (movie/tv search) or, keyless, a real
// TVMaze match for episodes. An item that cannot be matched is reported with
// `matched:false` and `error` set — no placeholder metadata is written.
//
// Because it writes next to the user's media files, the port requires an
// explicit [`WriteConsent::Granted`]; `Denied` writes nothing and returns an
// error.

const TMDB_IMG_W500: &str = "https://image.tmdb.org/t/p/w500";

/// Explicit consent for sidecar writes next to the user's media files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteConsent {
    Granted,
    Denied,
}

/// Requested sidecar export for one local media file.
#[derive(Debug, Clone, Deserialize)]
pub struct NfoReq {
    pub path: String,
    /// Optional display-title hint (falls back to the filename).
    #[serde(default)]
    pub title: Option<String>,
}

/// Outcome for one exported file.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NfoResult {
    pub path: String,
    pub nfo_path: Option<String>,
    pub poster_path: Option<String>,
    /// "movie" | "episode".
    pub kind: String,
    /// "tmdb" | "tvmaze" | "cache" | "none".
    pub source: String,
    pub matched: bool,
    pub title: String,
    pub error: Option<String>,
}

/// Resolved metadata for one file (from a real provider match).
#[derive(Debug, Clone, PartialEq)]
struct NfoMeta {
    kind: String,
    title: String,
    show_title: Option<String>,
    year: Option<i32>,
    plot: String,
    tmdb_id: Option<i64>,
    tvdb_id: Option<i64>,
    tvmaze_id: Option<i64>,
    imdb_id: Option<String>,
    season: Option<i32>,
    episode: Option<i32>,
    poster_url: Option<String>,
    source: String,
}

fn xml_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&apos;"),
            _ => o.push(c),
        }
    }
    o
}

fn stem_of(path: &str) -> String {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    match name.rfind('.') {
        Some(i) if i > 0 && name.len() - i <= 6 => name[..i].to_string(),
        _ => name.to_string(),
    }
}

fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for ch in s.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                out.push(' ');
            }
            _ if in_tag => {}
            _ => out.push(ch),
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn year_of(date: Option<&str>) -> Option<i32> {
    date.and_then(|d| d.get(0..4)).and_then(|y| y.parse::<i32>().ok())
}

/// Pure: first usable result in a TMDB `/search/multi` body — non-person, with
/// a non-empty `title`/`name`, optionally constrained to one media type.
fn pick_tmdb_result(body: &str, want: Option<&str>) -> Result<Option<serde_json::Value>, String> {
    let v: serde_json::Value = serde_json::from_str(body).map_err(|e| format!("TMDB json: {e}"))?;
    for r in v.get("results").and_then(|x| x.as_array()).cloned().unwrap_or_default() {
        let mt = r.get("media_type").and_then(|x| x.as_str()).unwrap_or("");
        if mt == "person" || mt.is_empty() {
            continue;
        }
        if let Some(w) = want {
            if mt != w {
                continue;
            }
        }
        let has_title = r
            .get("title")
            .and_then(|x| x.as_str())
            .or_else(|| r.get("name").and_then(|x| x.as_str()))
            .map(|s| !s.is_empty())
            .unwrap_or(false);
        if has_title {
            return Ok(Some(r));
        }
    }
    Ok(None)
}

/// TMDB `/search/multi`, returning the first non-person result (optionally
/// constrained to a media type) with a title/name we can use.
fn tmdb_multi(
    query: &str,
    want: Option<&str>,
    key: &str,
    client: &reqwest::blocking::Client,
) -> Result<Option<serde_json::Value>, String> {
    if query.is_empty() {
        return Ok(None);
    }
    let url = format!(
        "{TMDB_BASE}/search/multi?api_key={}&language=en-US&query={}&page=1&include_adult=false",
        urlencode(key),
        urlencode(query)
    );
    let resp = client.get(&url).send().map_err(|e| format!("TMDB request: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("TMDB HTTP {}", resp.status().as_u16()));
    }
    let body = resp.text().map_err(|e| format!("TMDB body: {e}"))?;
    pick_tmdb_result(&body, want)
}

/// TMDB id for a title (movie or TV) via `/search/multi` — for sources keyed
/// by a numeric TMDB id (Movy). `key` is `settings.tmdb_api_key`; a blank key
/// or an empty query yields `Ok(None)` (no request).
pub fn tmdb_id_for_title(title: &str, key: &str) -> Result<Option<i64>, String> {
    let q = clean_query(title);
    let key = key.trim();
    if q.is_empty() || key.is_empty() {
        return Ok(None);
    }
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(8))
        .build()
        .map_err(|e| format!("TMDB client: {e}"))?;
    let Some(r) = tmdb_multi(&q, None, key, &client)? else {
        return Ok(None);
    };
    Ok(r.get("id").and_then(|v| v.as_i64()))
}

/// Pure: first usable TMDB id in a `/search/multi` body (mirrors
/// [`tmdb_id_for_title`]'s selection so it can be unit-tested).
pub fn pick_tmdb_id(body: &str) -> Result<Option<i64>, String> {
    Ok(pick_tmdb_result(body, None)?
        .and_then(|r| r.get("id").and_then(|v| v.as_i64())))
}

/// Resolve a TMDB **w342 poster URL** for a title via `/search/multi`. Used by
/// the GPUI catalog/calendar art: it maps a title straight to the on-disk art
/// key ([`crate::poster_store::key_from_url`]) with **no hub.db write**, so a
/// read-only shell can still download and render real posters. A blank key or
/// empty query yields `Ok(None)` (no request); no match or no `poster_path`
/// yields `Ok(None)` — nothing is ever fabricated.
pub fn tmdb_poster_url_for_title(title: &str, key: &str) -> Result<Option<String>, String> {
    let q = clean_query(title);
    let key = key.trim();
    if q.is_empty() || key.is_empty() {
        return Ok(None);
    }
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(8))
        .build()
        .map_err(|e| format!("TMDB client: {e}"))?;
    let Some(r) = tmdb_multi(&q, None, key, &client)? else {
        return Ok(None);
    };
    Ok(poster_url_from_result(&r))
}

/// Pure: the w342 poster URL inside one TMDB `/search/multi` result, or `None`
/// when it carries no `poster_path`. Mirrors the selection
/// [`tmdb_poster_url_for_title`] makes so it can be unit-tested offline.
pub fn poster_url_from_result(r: &serde_json::Value) -> Option<String> {
    let path = r.get("poster_path").and_then(|v| v.as_str()).unwrap_or("").trim();
    if path.is_empty() {
        return None;
    }
    Some(format!("{TMDB_IMG}{path}"))
}

/// Pure: build episode metadata from a TVMaze `/singlesearch/shows` body.
fn tvmaze_show_meta(
    body: &str,
    season: i32,
    episode: i32,
    ep_title: Option<String>,
) -> Result<Option<NfoMeta>, String> {
    let v: serde_json::Value = serde_json::from_str(body).map_err(|e| format!("TVMaze json: {e}"))?;
    let name = v.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string();
    if name.is_empty() {
        return Ok(None);
    }
    let ep_title = ep_title.filter(|s| !s.trim().is_empty());
    Ok(Some(NfoMeta {
        kind: "episode".into(),
        title: ep_title.unwrap_or_else(|| format!("Episode {episode}")),
        show_title: Some(name),
        year: year_of(v.get("premiered").and_then(|x| x.as_str())),
        plot: strip_tags(v.get("summary").and_then(|x| x.as_str()).unwrap_or("")),
        tmdb_id: None,
        tvdb_id: v.pointer("/externals/thetvdb").and_then(|x| x.as_i64()),
        tvmaze_id: v.get("id").and_then(|x| x.as_i64()),
        imdb_id: v.pointer("/externals/imdb").and_then(|x| x.as_str()).map(|s| s.to_string()),
        season: Some(season),
        episode: Some(episode),
        poster_url: v.pointer("/image/original").and_then(|x| x.as_str()).map(|s| s.to_string()),
        source: "tvmaze".into(),
    }))
}

/// Keyless TVMaze fallback for episodes when no TMDB key is configured.
fn tvmaze_meta(
    show: &str,
    season: i32,
    episode: i32,
    client: &reqwest::blocking::Client,
) -> Result<Option<NfoMeta>, String> {
    let url = format!("https://api.tvmaze.com/singlesearch/shows?q={}", urlencode(show));
    let resp = client.get(&url).send().map_err(|e| format!("TVMaze request: {e}"))?;
    let status = resp.status().as_u16();
    if status == 404 {
        return Ok(None);
    }
    if !(200..300).contains(&status) {
        return Err(format!("TVMaze HTTP {status}"));
    }
    let body = resp.text().map_err(|e| format!("TVMaze body: {e}"))?;
    let show_id = serde_json::from_str::<serde_json::Value>(&body)
        .ok()
        .and_then(|v| v.get("id").and_then(|x| x.as_i64()))
        .unwrap_or(0);
    // Try to fetch the episode title from TVMaze for a richer episode NFO.
    let ep_url = format!(
        "https://api.tvmaze.com/shows/{show_id}/episodebynumber?season={season}&number={episode}"
    );
    let ep_title = client
        .get(&ep_url)
        .send()
        .ok()
        .filter(|r| r.status().is_success())
        .and_then(|r| r.json::<serde_json::Value>().ok())
        .and_then(|ev| ev.get("name").and_then(|x| x.as_str()).map(|s| s.to_string()))
        .filter(|s| !s.trim().is_empty());
    tvmaze_show_meta(&body, season, episode, ep_title)
}

fn tmdb_poster(r: &serde_json::Value) -> Option<String> {
    r.get("poster_path")
        .and_then(|x| x.as_str())
        .filter(|p| !p.is_empty())
        .map(|p| format!("{TMDB_IMG_W500}{p}"))
}

/// Pure: episode metadata from a TMDB `/search/multi` tv result.
fn tmdb_episode_meta(ep: &crate::organize::EpisodeInfo, r: &serde_json::Value) -> NfoMeta {
    NfoMeta {
        kind: "episode".into(),
        title: ep.ep_title.clone().unwrap_or_else(|| format!("Episode {}", ep.episode)),
        show_title: r.get("name").and_then(|x| x.as_str()).map(|s| s.to_string()),
        year: year_of(r.get("first_air_date").and_then(|x| x.as_str())),
        plot: r.get("overview").and_then(|x| x.as_str()).unwrap_or("").to_string(),
        tmdb_id: r.get("id").and_then(|x| x.as_i64()),
        tvdb_id: None,
        tvmaze_id: None,
        imdb_id: None,
        season: Some(ep.season),
        episode: Some(ep.episode),
        poster_url: tmdb_poster(r),
        source: "tmdb".into(),
    }
}

/// Pure: movie metadata from a TMDB `/search/multi` movie result.
fn tmdb_movie_meta(query: &str, r: &serde_json::Value) -> NfoMeta {
    NfoMeta {
        kind: "movie".into(),
        title: r.get("title").and_then(|x| x.as_str()).unwrap_or(query).to_string(),
        show_title: None,
        year: year_of(r.get("release_date").and_then(|x| x.as_str())),
        plot: r.get("overview").and_then(|x| x.as_str()).unwrap_or("").to_string(),
        tmdb_id: r.get("id").and_then(|x| x.as_i64()),
        tvdb_id: None,
        tvmaze_id: None,
        imdb_id: None,
        season: None,
        episode: None,
        poster_url: tmdb_poster(r),
        source: "tmdb".into(),
    }
}

type MetaResolver<'a> = dyn Fn(&str, Option<&str>, Option<&str>, &reqwest::blocking::Client) -> Result<Option<NfoMeta>, String> + Send + Sync + 'a;

/// Build NFO metadata for one file from a real provider match.
fn resolve_nfo_meta(
    path: &str,
    hint: Option<&str>,
    key: Option<&str>,
    client: &reqwest::blocking::Client,
) -> Result<Option<NfoMeta>, String> {
    if let Some(ep) = crate::organize::parse_episode_info(path) {
        if let Some(k) = key {
            if let Some(r) = tmdb_multi(&ep.show, Some("tv"), k, client)? {
                return Ok(Some(tmdb_episode_meta(&ep, &r)));
            }
            return Ok(None);
        }
        return tvmaze_meta(&ep.show, ep.season, ep.episode, client);
    }
    // Movie: title guess from the filename (organize::movie_query drops years
    // and release tags; its test covers the same case as the source inline).
    let (q, _year) = crate::organize::movie_query(path);
    let key = match key {
        Some(k) => k,
        None => return Err("no TMDB key configured — cannot match movies".into()),
    };
    let _ = hint;
    match tmdb_multi(&q, Some("movie"), key, client)? {
        Some(r) => Ok(Some(tmdb_movie_meta(&q, &r))),
        None => Ok(None),
    }
}

fn render_nfo(meta: &NfoMeta) -> String {
    let mut s = String::new();
    s.push_str("<?xml version=\"1.0\" encoding=\"utf-8\" standalone=\"yes\"?>\n");
    if meta.kind == "episode" {
        s.push_str("<episodedetails>\n");
        s.push_str(&format!("  <title>{}</title>\n", xml_escape(&meta.title)));
        if let Some(st) = &meta.show_title {
            s.push_str(&format!("  <showtitle>{}</showtitle>\n", xml_escape(st)));
        }
        if let Some(se) = meta.season {
            s.push_str(&format!("  <season>{se}</season>\n"));
        }
        if let Some(ep) = meta.episode {
            s.push_str(&format!("  <episode>{ep}</episode>\n"));
        }
        if let Some(y) = meta.year {
            s.push_str(&format!("  <year>{y}</year>\n"));
        }
        if !meta.plot.is_empty() {
            s.push_str(&format!("  <plot>{}</plot>\n", xml_escape(&meta.plot)));
        }
        if let Some(id) = meta.tmdb_id {
            s.push_str(&format!("  <uniqueid type=\"tmdb\" default=\"true\">{id}</uniqueid>\n"));
        }
        if let Some(id) = meta.tvdb_id {
            s.push_str(&format!("  <uniqueid type=\"tvdb\">{id}</uniqueid>\n"));
        }
        if let Some(id) = meta.tvmaze_id {
            s.push_str(&format!("  <uniqueid type=\"tvmaze\">{id}</uniqueid>\n"));
        }
        if let Some(id) = &meta.imdb_id {
            s.push_str(&format!("  <uniqueid type=\"imdb\">{}</uniqueid>\n", xml_escape(id)));
        }
        s.push_str("</episodedetails>\n");
    } else {
        s.push_str("<movie>\n");
        s.push_str(&format!("  <title>{}</title>\n", xml_escape(&meta.title)));
        s.push_str(&format!("  <originaltitle>{}</originaltitle>\n", xml_escape(&meta.title)));
        if let Some(y) = meta.year {
            s.push_str(&format!("  <year>{y}</year>\n"));
        }
        if !meta.plot.is_empty() {
            s.push_str(&format!("  <plot>{}</plot>\n", xml_escape(&meta.plot)));
        }
        if let Some(id) = meta.tmdb_id {
            s.push_str(&format!("  <uniqueid type=\"tmdb\" default=\"true\">{id}</uniqueid>\n"));
        }
        s.push_str("</movie>\n");
    }
    s
}

fn download_to(url: &str, dest: &Path, client: &reqwest::blocking::Client) -> Result<(), String> {
    let resp = client.get(url).send().map_err(|e| format!("poster download: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("poster HTTP {}", resp.status().as_u16()));
    }
    let bytes = resp.bytes().map_err(|e| format!("poster body: {e}"))?;
    let mut f = std::fs::File::create(dest).map_err(|e| format!("create {}: {e}", dest.display()))?;
    f.write_all(&bytes).map_err(|e| format!("write {}: {e}", dest.display()))?;
    Ok(())
}

/// Write `<stem>.nfo` and (when `meta.poster_url` is set) `<stem>-poster.jpg`
/// next to `path`. A failed poster download is surfaced in `error`, never
/// swallowed (L1) — the UI is not told a poster exists when none was written.
fn write_sidecars(path: &str, meta: &NfoMeta, client: &reqwest::blocking::Client) -> NfoResult {
    let p = Path::new(path);
    let stem = stem_of(path);
    let dir = p.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let nfo_path = dir.join(format!("{stem}.nfo"));
    let xml = render_nfo(meta);
    if let Err(e) = std::fs::write(&nfo_path, xml.as_bytes()) {
        return NfoResult {
            path: path.to_string(),
            nfo_path: None,
            poster_path: None,
            kind: meta.kind.clone(),
            source: meta.source.clone(),
            matched: false,
            title: meta.title.clone(),
            error: Some(format!("write nfo: {e}")),
        };
    }

    let mut poster_path = None;
    let mut poster_err: Option<String> = None;
    if let Some(url) = &meta.poster_url {
        let dest = dir.join(format!("{stem}-poster.jpg"));
        match download_to(url, &dest, client) {
            Ok(()) => poster_path = Some(dest.to_string_lossy().into_owned()),
            Err(e) => poster_err = Some(format!("poster not written: {e}")),
        }
    }

    NfoResult {
        path: path.to_string(),
        nfo_path: Some(nfo_path.to_string_lossy().into_owned()),
        poster_path,
        kind: meta.kind.clone(),
        source: meta.source.clone(),
        matched: true,
        title: meta.title.clone(),
        error: poster_err,
    }
}

fn export_one_with(req: &NfoReq, key: Option<&str>, client: &reqwest::blocking::Client, resolve: &MetaResolver) -> NfoResult {
    let path = req.path.clone();
    let p = Path::new(&path);
    if !p.is_file() {
        return NfoResult {
            path,
            nfo_path: None,
            poster_path: None,
            kind: String::new(),
            source: "none".into(),
            matched: false,
            title: String::new(),
            error: Some("file not found".into()),
        };
    }
    let meta = match resolve(&path, req.title.as_deref(), key, client) {
        Ok(Some(m)) => m,
        Ok(None) => {
            return NfoResult {
                path: path.clone(),
                nfo_path: None,
                poster_path: None,
                kind: String::new(),
                source: "none".into(),
                matched: false,
                title: req.title.clone().unwrap_or_else(|| stem_of(&path)),
                error: Some("no metadata match — nothing written".into()),
            }
        }
        Err(e) => {
            return NfoResult {
                path: path.clone(),
                nfo_path: None,
                poster_path: None,
                kind: String::new(),
                source: "none".into(),
                matched: false,
                title: req.title.clone().unwrap_or_else(|| stem_of(&path)),
                error: Some(e),
            }
        }
    };
    write_sidecars(&path, &meta, client)
}

fn export_items(
    reqs: Vec<NfoReq>,
    key: Option<&str>,
    client: &reqwest::blocking::Client,
    resolve: &MetaResolver,
) -> Vec<NfoResult> {
    // Bounded parallel workers — each does a couple of HTTP calls.
    let queue = Mutex::new(reqs);
    let done = Mutex::new(Vec::<NfoResult>::new());
    let workers = queue.lock().map(|q| q.len()).unwrap_or(0).min(6).max(1);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let req = match queue.lock() {
                    Ok(mut q) => match q.pop() {
                        Some(x) => x,
                        None => break,
                    },
                    Err(_) => break,
                };
                let res = export_one_with(&req, key, client, resolve);
                if let Ok(mut d) = done.lock() {
                    d.push(res);
                }
            });
        }
    });
    let mut out = done.into_inner().unwrap_or_default();
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// Export NFO + poster sidecars next to the media files. Pass explicit `items`
/// (one per media file) for a single item, or an empty list to export every
/// LOCAL library item. Network: TMDB when a key is configured, else keyless
/// TVMaze for episodes. Unmatched items are reported honestly, never faked.
///
/// Writes files next to the user's media, so `consent` must be
/// [`WriteConsent::Granted`]; `Denied` returns an error and writes nothing.
pub fn export_nfo(store: &PosterStore, items: Vec<NfoReq>, consent: WriteConsent) -> Result<Vec<NfoResult>, String> {
    if consent != WriteConsent::Granted {
        return Err("write consent not granted — no sidecar files written".into());
    }
    let key = store.tmdb_key().ok();
    let client = store.client();

    // Empty request = whole (local) library.
    let reqs: Vec<NfoReq> = if items.is_empty() {
        let g = store.db.lock().map_err(|e| e.to_string())?;
        let mut stmt = g
            .prepare("SELECT path, title FROM library_items")
            .map_err(|e| format!("library prepare: {e}"))?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(|e| format!("library query: {e}"))?;
        let mut v = Vec::new();
        for row in rows.flatten() {
            let (path, title) = row;
            if path.contains("://") || !Path::new(&path).is_file() {
                continue;
            }
            v.push(NfoReq {
                path,
                title: Some(title),
            });
        }
        v
    } else {
        items
    };

    Ok(export_items(reqs, key.as_deref(), client, &resolve_nfo_meta))
}

#[cfg(test)]
mod nfo_tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("galahub_nfo_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn client() -> reqwest::blocking::Client {
        reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap()
    }

    fn movie_meta(title: &str) -> NfoMeta {
        NfoMeta {
            kind: "movie".into(),
            title: title.into(),
            show_title: None,
            year: Some(2024),
            plot: "A & B <plot>".into(),
            tmdb_id: Some(42),
            tvdb_id: None,
            tvmaze_id: None,
            imdb_id: None,
            season: None,
            episode: None,
            poster_url: None,
            source: "tmdb".into(),
        }
    }

    #[test]
    fn nfo_pure_helpers() {
        assert_eq!(stem_of("D:/movies/The.Matrix.1999.mkv"), "The.Matrix.1999");
        assert_eq!(stem_of(r"a\b.mkv"), "b");
        assert_eq!(xml_escape("A & B <x> \"q\" 's'"), "A &amp; B &lt;x&gt; &quot;q&quot; &apos;s&apos;");
        assert_eq!(strip_tags("<p>Hello <b>world</b></p>  again"), "Hello world again");
        assert_eq!(year_of(Some("2024-05-01")), Some(2024));
        assert_eq!(year_of(None), None);
    }

    #[test]
    fn pick_tmdb_result_skips_people_and_filters_type() {
        let body = r#"{"results":[
            {"media_type":"person","name":"Some Actor"},
            {"media_type":"movie","title":"The Matrix","id":603,"release_date":"1999-03-30","poster_path":"/m.jpg","overview":"Neo."},
            {"media_type":"tv","name":"Severance","id":95396,"first_air_date":"2022-02-17","poster_path":"","overview":"Lumon."}
        ]}"#;
        let m = pick_tmdb_result(body, Some("movie")).unwrap().unwrap();
        assert_eq!(m.get("title").and_then(|x| x.as_str()), Some("The Matrix"));
        let t = pick_tmdb_result(body, Some("tv")).unwrap().unwrap();
        assert_eq!(t.get("name").and_then(|x| x.as_str()), Some("Severance"));
        // A type that is not present is an honest no-match.
        assert!(pick_tmdb_result(body, Some("anime")).unwrap().is_none());
        assert!(pick_tmdb_result("not json", None).is_err());
        // Entries without a title/name are skipped.
        let body2 = r#"{"results":[{"media_type":"movie","title":""}]}"#;
        assert!(pick_tmdb_result(body2, None).unwrap().is_none());
    }

    #[test]
    fn poster_url_from_result_builds_w342_or_none() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"media_type":"movie","title":"The Matrix","poster_path":"/abc.jpg"}"#,
        )
        .unwrap();
        assert_eq!(
            poster_url_from_result(&v).as_deref(),
            Some("https://image.tmdb.org/t/p/w342/abc.jpg")
        );
        // An empty / absent poster_path is an honest None, never a fabricated URL.
        let none: serde_json::Value = serde_json::from_str(r#"{"poster_path":""}"#).unwrap();
        assert_eq!(poster_url_from_result(&none), None);
        let absent: serde_json::Value = serde_json::from_str(r#"{"title":"X"}"#).unwrap();
        assert_eq!(poster_url_from_result(&absent), None);
    }

    #[test]
    fn tmdb_meta_builders_use_w500_posters() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"media_type":"tv","name":"Severance","id":95396,"first_air_date":"2022-02-17","poster_path":"/p.jpg","overview":"Lumon."}"#,
        )
        .unwrap();
        let ep = crate::organize::parse_episode_info("Severance.S02E01.Hello.Ms.Cobel.1080p.mkv").unwrap();
        let m = tmdb_episode_meta(&ep, &v);
        assert_eq!(m.kind, "episode");
        assert_eq!(m.title, "Hello Ms Cobel");
        assert_eq!(m.show_title.as_deref(), Some("Severance"));
        assert_eq!(m.year, Some(2022));
        assert_eq!(m.tmdb_id, Some(95396));
        assert_eq!((m.season, m.episode), (Some(2), Some(1)));
        assert_eq!(m.poster_url.as_deref(), Some("https://image.tmdb.org/t/p/w500/p.jpg"));
        assert_eq!(m.source, "tmdb");

        let v: serde_json::Value = serde_json::from_str(
            r#"{"media_type":"movie","title":"The Matrix","id":603,"release_date":"1999-03-30","poster_path":"","overview":"Neo."}"#,
        )
        .unwrap();
        let m = tmdb_movie_meta("The Matrix", &v);
        assert_eq!(m.kind, "movie");
        assert_eq!(m.year, Some(1999));
        assert_eq!(m.poster_url, None);
    }

    #[test]
    fn tvmaze_show_meta_strips_html_and_reads_externals() {
        let body = r#"{"id":1234,"name":"Severance","premiered":"2022-02-17","summary":"<p>Mark <b>leads</b> a team.</p>","externals":{"thetvdb":371980,"imdb":"tt11280740"},"image":{"original":"https://static.tvmaze.com/x.jpg"}}"#;
        let m = tvmaze_show_meta(body, 2, 1, Some("Hello, Ms. Cobel".into())).unwrap().unwrap();
        assert_eq!(m.kind, "episode");
        assert_eq!(m.title, "Hello, Ms. Cobel");
        assert_eq!(m.show_title.as_deref(), Some("Severance"));
        assert_eq!(m.year, Some(2022));
        assert_eq!(m.plot, "Mark leads a team.");
        assert_eq!(m.tvmaze_id, Some(1234));
        assert_eq!(m.tvdb_id, Some(371980));
        assert_eq!(m.imdb_id.as_deref(), Some("tt11280740"));
        assert_eq!(m.season, Some(2));
        assert_eq!(m.source, "tvmaze");
        // No episode title -> honest "Episode N", never invented.
        let m2 = tvmaze_show_meta(body, 2, 3, None).unwrap().unwrap();
        assert_eq!(m2.title, "Episode 3");
        // Empty show name -> no match.
        assert!(tvmaze_show_meta(r#"{"id":1,"name":""}"#, 1, 1, None).unwrap().is_none());
    }

    #[test]
    fn render_nfo_episode_and_movie_escape_text() {
        let meta = NfoMeta {
            kind: "episode".into(),
            title: "Hello & <Goodbye>".into(),
            show_title: Some("Severance".into()),
            year: Some(2022),
            plot: "A <plot>".into(),
            tmdb_id: Some(95396),
            tvdb_id: Some(371980),
            tvmaze_id: Some(1234),
            imdb_id: Some("tt11280740".into()),
            season: Some(2),
            episode: Some(1),
            poster_url: None,
            source: "tmdb".into(),
        };
        let x = render_nfo(&meta);
        assert!(x.starts_with("<?xml version=\"1.0\" encoding=\"utf-8\" standalone=\"yes\"?>\n<episodedetails>\n"));
        assert!(x.contains("<title>Hello &amp; &lt;Goodbye&gt;</title>"));
        assert!(x.contains("<showtitle>Severance</showtitle>"));
        assert!(x.contains("<season>2</season>"));
        assert!(x.contains("<episode>1</episode>"));
        assert!(x.contains("<year>2022</year>"));
        assert!(x.contains("<plot>A &lt;plot&gt;</plot>"));
        assert!(x.contains("<uniqueid type=\"tmdb\" default=\"true\">95396</uniqueid>"));
        assert!(x.contains("<uniqueid type=\"tvdb\">371980</uniqueid>"));
        assert!(x.contains("<uniqueid type=\"tvmaze\">1234</uniqueid>"));
        assert!(x.contains("<uniqueid type=\"imdb\">tt11280740</uniqueid>"));
        assert!(x.trim_end().ends_with("</episodedetails>"));

        let m = render_nfo(&movie_meta("The & Matrix"));
        assert!(m.contains("<movie>\n"));
        assert!(m.contains("<title>The &amp; Matrix</title>"));
        assert!(m.contains("<originaltitle>The &amp; Matrix</originaltitle>"));
        assert!(m.contains("<year>2024</year>"));
        assert!(m.contains("<uniqueid type=\"tmdb\" default=\"true\">42</uniqueid>"));
        assert!(m.trim_end().ends_with("</movie>"));
    }

    #[test]
    fn movies_need_a_tmdb_key() {
        let err = resolve_nfo_meta("D:/movies/The.Matrix.1999.mkv", None, None, &client()).unwrap_err();
        assert_eq!(err, "no TMDB key configured — cannot match movies");
    }

    #[test]
    fn export_denied_writes_nothing() {
        let dir = temp_dir("denied");
        let f = dir.join("Severance.S02E01.mkv");
        std::fs::write(&f, b"x").unwrap();
        let store = PosterStore::new(Connection::open_in_memory().unwrap());
        let err = export_nfo(
            &store,
            vec![NfoReq { path: f.to_string_lossy().into_owned(), title: None }],
            WriteConsent::Denied,
        )
        .unwrap_err();
        assert!(err.contains("consent"));
        assert!(!dir.join("Severance.S02E01.nfo").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn export_writes_nfo_from_a_real_match_and_skips_unmatched() {
        let dir = temp_dir("matched");
        let good = dir.join("The.Matrix.1999.mkv");
        let bad = dir.join("Mystery.Thing.mkv");
        let missing = dir.join("nope.mkv");
        std::fs::write(&good, b"x").unwrap();
        std::fs::write(&bad, b"x").unwrap();
        let c = client();
        let stub = |path: &str, _hint: Option<&str>, _key: Option<&str>, _c: &reqwest::blocking::Client| {
            if path.ends_with("The.Matrix.1999.mkv") {
                Ok(Some(movie_meta("The Matrix")))
            } else {
                Ok(None)
            }
        };
        let reqs = vec![
            NfoReq { path: good.to_string_lossy().into_owned(), title: None },
            NfoReq { path: bad.to_string_lossy().into_owned(), title: Some("Mystery".into()) },
            NfoReq { path: missing.to_string_lossy().into_owned(), title: None },
        ];
        let out = export_items(reqs, None, &c, &stub);
        assert_eq!(out.len(), 3);
        let r = out.iter().find(|r| r.path.ends_with("The.Matrix.1999.mkv")).unwrap();
        assert!(r.matched);
        assert_eq!(r.kind, "movie");
        assert_eq!(r.source, "tmdb");
        assert_eq!(r.title, "The Matrix");
        assert_eq!(r.error, None);
        assert_eq!(r.poster_path, None);
        let nfo = dir.join("The.Matrix.1999.nfo");
        assert_eq!(r.nfo_path.as_deref(), Some(nfo.to_string_lossy().as_ref()));
        let xml = std::fs::read_to_string(&nfo).unwrap();
        assert!(xml.contains("<title>The Matrix</title>"));

        let r = out.iter().find(|r| r.path.ends_with("Mystery.Thing.mkv")).unwrap();
        assert!(!r.matched);
        assert_eq!(r.error.as_deref(), Some("no metadata match — nothing written"));
        assert_eq!(r.nfo_path, None);
        assert_eq!(r.title, "Mystery");
        assert!(!dir.join("Mystery.Thing.nfo").exists());
        assert!(!dir.join("Mystery.Thing-poster.jpg").exists());

        let r = out.iter().find(|r| r.path.ends_with("nope.mkv")).unwrap();
        assert!(!r.matched);
        assert_eq!(r.error.as_deref(), Some("file not found"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_poster_download_is_surfaced_not_swallowed() {
        let dir = temp_dir("postererr");
        let f = dir.join("The.Matrix.1999.mkv");
        std::fs::write(&f, b"x").unwrap();
        let mut meta = movie_meta("The Matrix");
        // Port 1 on localhost refuses immediately; nothing leaves the machine.
        meta.poster_url = Some("http://127.0.0.1:1/poster.jpg".into());
        let r = write_sidecars(&f.to_string_lossy(), &meta, &client());
        assert!(r.matched);
        assert!(r.nfo_path.is_some());
        assert_eq!(r.poster_path, None);
        let e = r.error.expect("poster failure must be reported");
        assert!(e.starts_with("poster not written:"), "{e}");
        assert!(!dir.join("The.Matrix.1999-poster.jpg").exists());
        let _ = std::fs::remove_dir_all(&dir);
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

#[cfg(test)]
mod tmdb_id_tests {
    use super::*;

    #[test]
    fn pick_tmdb_id_skips_people_and_takes_first_title() {
        let body = r#"{"results":[
            {"media_type":"person","id":9,"name":"Someone"},
            {"media_type":"movie","id":157336,"title":"Interstellar"},
            {"media_type":"tv","id":1396,"name":"Breaking Bad"}
        ]}"#;
        assert_eq!(pick_tmdb_id(body).unwrap(), Some(157336));
    }

    #[test]
    fn pick_tmdb_id_is_none_for_empty_results_or_bad_json_shapes() {
        assert_eq!(pick_tmdb_id(r#"{"results":[]}"#).unwrap(), None);
        assert_eq!(pick_tmdb_id(r#"{"results":[{"media_type":"movie","title":""}]}"#).unwrap(), None);
        assert!(pick_tmdb_id("not json").is_err());
    }

    #[test]
    fn tmdb_id_for_title_blank_key_or_query_makes_no_request() {
        assert_eq!(tmdb_id_for_title("Interstellar", "   ").unwrap(), None);
        assert_eq!(tmdb_id_for_title("   ", "key").unwrap(), None);
    }
}

#[cfg(test)]
mod fill_tests {
    use super::*;
    use crate::poster_store::{ArtFetcher, ArtIndex, ArtKind, FetchError};

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "galahub_fill_{tag}_{}_{}",
            std::process::id(),
            crate::poster_store::now()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn store() -> PosterStore {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
            .unwrap();
        PosterStore::new(conn)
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

    fn empty_fetcher() -> FakeFetcher {
        FakeFetcher { ok: vec![], missing: vec![], retry: vec![] }
    }

    #[test]
    fn dedupe_keeps_first_per_path_in_order_and_handles_empty() {
        assert!(dedupe_items(&[]).is_empty());
        let items = vec![
            FillItem { path: "a".into(), title: "A".into(), poster_url: None },
            FillItem { path: "b".into(), title: "B".into(), poster_url: None },
            FillItem { path: "a".into(), title: "A2".into(), poster_url: Some("u".into()) },
        ];
        let d = dedupe_items(&items);
        assert_eq!(d.len(), 2);
        assert_eq!(d[0].title, "A", "first occurrence wins");
        assert_eq!(d[1].path, "b");
    }

    #[test]
    fn kind_for_url_splits_backdrops_from_posters() {
        assert_eq!(kind_for_url("https://image.tmdb.org/t/p/w342/a.jpg"), ArtKind::Poster);
        assert_eq!(kind_for_url("https://image.tmdb.org/t/p/w780/a.jpg"), ArtKind::Backdrop);
        assert_eq!(kind_for_url("https://example.com/x.jpg"), ArtKind::Poster);
    }

    #[test]
    fn fill_posters_empty_input_is_empty() {
        let root = temp_dir("empty");
        let idx = ArtIndex::open_in_memory(&root).unwrap();
        let s = store();
        assert!(fill_posters_with(&s, &idx, &[], 1000, &empty_fetcher()).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn fill_posters_resolves_downloads_dedupes_and_classifies() {
        let root = temp_dir("main");
        let idx = ArtIndex::open_in_memory(&root).unwrap();
        let s = store();
        let u_fill = url_for("fillkey");
        let u_missing = url_for("gonekey");
        let u_retry = url_for("flakykey");
        let u_already = url_for("alreadykey");
        // One image already on disk from a previous run -> Already.
        idx.put(ArtKind::Poster, "alreadykey", &jpeg(2000), 5).unwrap();

        let items = vec![
            FillItem { path: "nepu:fill".into(), title: "Fill".into(), poster_url: Some(u_fill.clone()) },
            // Duplicate path -> deduped away.
            FillItem { path: "nepu:fill".into(), title: "Fill dup".into(), poster_url: Some(u_fill.clone()) },
            FillItem { path: "nepu:missing".into(), title: "Gone".into(), poster_url: Some(u_missing.clone()) },
            FillItem { path: "nepu:retry".into(), title: "Flaky".into(), poster_url: Some(u_retry.clone()) },
            FillItem { path: "nepu:badurl".into(), title: "Bad".into(), poster_url: Some("https://example.com/notmdb.jpg".into()) },
            FillItem { path: "nepu:already".into(), title: "Already".into(), poster_url: Some(u_already.clone()) },
        ];
        let fake = FakeFetcher {
            ok: vec![(u_fill.clone(), jpeg(2500))],
            missing: vec![u_missing.clone()],
            retry: vec![u_retry.clone()],
        };
        let out = fill_posters_with(&s, &idx, &items, 1000, &fake);
        assert_eq!(out.len(), 5, "one result per unique path");
        let by = |p: &str| out.iter().find(|r| r.path == p).expect(p);
        assert_eq!(by("nepu:fill").outcome, FillOutcome::Filled);
        assert_eq!(by("nepu:fill").key.as_deref(), Some("fillkey"));
        let f = by("nepu:fill").file.clone().unwrap();
        assert!(f.is_file());
        assert!(f.ends_with("w342/fillkey.jpg"), "{f:?}");
        assert_eq!(by("nepu:missing").outcome, FillOutcome::NoMatch);
        assert!(idx.fresh_miss(ArtKind::Poster, "gonekey", 1000).unwrap());
        assert_eq!(by("nepu:retry").outcome, FillOutcome::Error);
        assert_eq!(by("nepu:retry").error.as_deref(), Some("HTTP 503"));
        assert_eq!(by("nepu:badurl").outcome, FillOutcome::Error);
        assert!(by("nepu:badurl").error.as_deref().unwrap().contains("not a TMDB image URL"));
        assert_eq!(by("nepu:already").outcome, FillOutcome::Already);
        assert!(by("nepu:already").file.as_ref().unwrap().is_file());
        // The path -> URL mapping is recorded in hub.db.
        assert_eq!(s.cached_poster_url("nepu:fill").as_deref(), Some(u_fill.as_str()));

        // A second run finds the downloaded art on disk -> Already, no fetch.
        let out2 = fill_posters_with(&s, &idx, &[items[0].clone()], 2000, &empty_fetcher());
        assert_eq!(out2.len(), 1);
        assert_eq!(out2[0].outcome, FillOutcome::Already);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn fill_posters_uses_hub_cache_offline_and_errors_without_key() {
        let root = temp_dir("cache");
        let idx = ArtIndex::open_in_memory(&root).unwrap();
        let s = store(); // no tmdb_api_key configured
        let u = url_for("cachedkey");
        // Pre-seed the hub mapping a previous run would have written.
        s.remember_poster("lib:one", "One", &u).unwrap();
        let fake = FakeFetcher { ok: vec![(u.clone(), jpeg(2000))], missing: vec![], retry: vec![] };
        let out = fill_posters_with(
            &s,
            &idx,
            &[
                FillItem { path: "lib:one".into(), title: "One".into(), poster_url: None },
                FillItem { path: "lib:two".into(), title: "Two".into(), poster_url: None },
            ],
            1000,
            &fake,
        );
        // The hub-cached item resolves network-free (no TMDB key needed).
        assert_eq!(out[0].outcome, FillOutcome::Filled);
        assert!(out[0].file.as_ref().unwrap().is_file());
        // The unknown item needs TMDB; with no key that is an honest error.
        assert_eq!(out[1].outcome, FillOutcome::Error);
        assert_eq!(out[1].error.as_deref(), Some(NOT_CONNECTED));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn fill_posters_bad_bytes_are_an_error_not_fake_art() {
        let root = temp_dir("badbytes");
        let idx = ArtIndex::open_in_memory(&root).unwrap();
        let s = store();
        let u = url_for("tinykey");
        // Fetcher "succeeds" but the bytes are not a real JPEG -> index rejects.
        let fake = FakeFetcher { ok: vec![(u.clone(), vec![1u8; 3000])], missing: vec![], retry: vec![] };
        let out = fill_posters_with(
            &s,
            &idx,
            &[FillItem { path: "p".into(), title: "T".into(), poster_url: Some(u) }],
            1000,
            &fake,
        );
        assert_eq!(out[0].outcome, FillOutcome::Error);
        assert!(out[0].file.is_none());
        assert!(idx.file_for(ArtKind::Poster, "tinykey").unwrap().is_none());
        let _ = std::fs::remove_dir_all(&root);
    }
}
