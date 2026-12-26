//! Twitch source plugin (tauri-free port of `E:/MediaHub/src-tauri/src/twitch.rs`).
//!
//! There is NO Twitch API key in this app, so the official Helix API is not
//! used. The resolver is the bundled yt-dlp binary (`tools/yt-dlp.exe`):
//! `yt-dlp -J <url>` returns the live HLS (`m3u8`) playlist for a channel that
//! is currently live, or exits with an honest "The channel is not currently
//! live" error otherwise. VOD URLs resolve the same way.
//!
//! Ported, replacing `#[tauri::command]` wrappers with plain functions:
//!   * [`twitch_resolve`]        — probe a channel/URL (live status, title, m3u8).
//!   * [`twitch_top_streams`]    — the live top-streams directory (real
//!     unauthenticated Twitch GQL, `gql.twitch.tv` + the public web Client-Id).
//!   * [`twitch_add_favorite`] / [`twitch_list_favorites`] / [`twitch_remove_favorite`]
//!     — the `twitch_favorites` table in `hub.db`; each takes `&Connection`.
//!   * [`analyze`]               — the pure ad-break heuristic from `twitch_ad_probe`
//!     (the mpv-sampling half stays in the shell; it reads AppState/mpv).
//!   * [`twitch_shorts_resolve`] — resolve the Shorts source into flat entries.
//!
//! ## Divergences from the task brief (honest notes)
//!
//! The brief asked for "GraphQL / playback-token helpers (access token,
//! usher/stream playlist returns, m3u8 best-quality parsing)" and a
//! "shorts page payload" parser, plus "HTTP via blocking reqwest". **None of
//! that exists in the reference** — searched the whole `E:/MediaHub` tree:
//! there is no `gql.twitch`/`usher`/`playback_access_token`/`client-integrity`
//! code anywhere, and the reference makes no HTTP requests at all. It shells
//! out to yt-dlp for everything. Nothing was invented to fill those gaps; the
//! yt-dlp JSON/m3u8 handling that DOES exist is ported below. yt-dlp yields the
//! final m3u8 URL directly, so there is no separate quality-selection step.
//!
//! Anything requiring a live Twitch login/token does not exist in this module;
//! the live yt-dlp probes are exercised by nothing in the test suite (no
//! network in tests) and would be `#[ignore]` if added.
//!
//! Linux/parity addendum: the reference had no directory listing at all. The
//! GPUI port adds a real **unauthenticated** directory ([`twitch_top_streams`])
//! over Twitch's own GraphQL gateway (`gql.twitch.tv` + the public web
//! Client-Id, the same call the Twitch web player makes) — no OAuth token or
//! Helix Client-Secret is involved. Only the pure response parser is tested;
//! the network call runs off the UI thread and reports an honest failure.

use rusqlite::{params, Connection};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

/// CREATE_NO_WINDOW — keep the yt-dlp child from flashing a console window.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// The bundled yt-dlp resolver (same binary the download queue uses).
fn ytdlp_bin() -> PathBuf {
    crate::paths::ytdlp_bin()
}

/// Result of probing a Twitch channel/URL with yt-dlp.
#[derive(Debug, Clone, Serialize)]
pub struct TwitchResolve {
    /// The normalised channel login (lower-case, no `@`/URL), if determinable.
    pub login: String,
    /// yt-dlp's channel/uploader name, when available.
    pub channel: String,
    /// True only when yt-dlp reports the stream is live right now.
    pub live: bool,
    /// yt-dlp `live_status` (`is_live`, `not_live`, …) or `offline`/`error`.
    pub live_status: String,
    /// Stream title when yt-dlp could read one.
    pub title: String,
    /// The resolved HLS (`m3u8`) URL to play, when there is one.
    pub url: Option<String>,
    /// yt-dlp's `http_headers` for the resolved format, formatted as mpv
    /// `http-header-fields` (`Key: Value,Key2: Value2`), when it supplied any.
    /// `None` when yt-dlp reported none (never invented).
    pub headers: Option<String>,
    /// An honest reason the stream is not playable (offline / subscriber-only /
    /// yt-dlp error). `None` on a clean live resolve.
    pub error: Option<String>,
}

/// One live stream from Twitch's directory, with the real fields the
/// unauthenticated GraphQL endpoint returns. Every value below is read from
/// Twitch's own response — nothing is synthesised.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct TopStream {
    /// Twitch's numeric stream id (as a string).
    pub id: String,
    /// The broadcaster's login (lower-case channel name).
    pub login: String,
    /// The current stream title.
    pub title: String,
    /// The game/category name (empty when Twitch reports none).
    pub game: String,
    /// Live viewer count.
    pub viewers: u64,
    /// The stream preview thumbnail URL (empty when Twitch reports none).
    pub thumbnail: String,
}

/// One saved favourite channel.
#[derive(Debug, Clone, Serialize)]
pub struct TwitchFavorite {
    pub channel: String,
    pub added_at: i64,
}

/// Response for `twitch_top_streams` — the directory of top live streams read
/// from Twitch's own unauthenticated GraphQL endpoint (`gql.twitch.tv`, the
/// public web Client-Id). `available: false` with an honest `message` when the
/// directory could not be reached, so the UI never invents rows.
#[derive(Debug, Clone, Serialize)]
pub struct TwitchTopStreams {
    pub available: bool,
    pub message: String,
    pub items: Vec<TopStream>,
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Channel / URL normalisation
// ---------------------------------------------------------------------------

/// Turn loose user input into `(url_for_ytdlp, login)`.
///
/// Accepts a bare login (`shroud`), an `@handle` (`@shroud`), a host-relative
/// form (`twitch.tv/shroud`), or a full URL (`https://www.twitch.tv/shroud`,
/// `https://www.twitch.tv/shroud/videos/123`). Anything containing `://` is
/// passed to yt-dlp verbatim (so VOD/clip URLs keep working) with the login
/// best-effort extracted for labelling/favourites.
pub fn normalize(input: &str) -> (String, String) {
    let s = input.trim();
    if s.is_empty() {
        return (String::new(), String::new());
    }
    if s.contains("://") {
        let login = login_from_url(s).unwrap_or_default();
        return (s.to_string(), login);
    }
    if let Some(rest) = s
        .strip_prefix("twitch.tv/")
        .or_else(|| s.strip_prefix("www.twitch.tv/"))
    {
        let url = format!("https://www.twitch.tv/{rest}");
        let login = login_from_url(&url).unwrap_or_default();
        return (url, login);
    }
    // Bare login / @handle. Keep only the first path segment.
    let login = s
        .trim_start_matches('@')
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(s)
        .trim()
        .to_lowercase();
    (format!("https://www.twitch.tv/{login}"), login)
}

/// Extract the channel login from a twitch.tv URL's first path segment.
/// Returns `None` for non-Twitch URLs or paths that aren't a channel
/// (`/videos/…`, `/directory/…`, etc.).
pub fn login_from_url(url: &str) -> Option<String> {
    let (_, rest) = url.split_once("://")?;
    let host = rest.split(['/', '?', '#']).next()?.to_lowercase();
    if !host.ends_with("twitch.tv") {
        return None;
    }
    let after = rest.split_once('/').map(|(_, r)| r).unwrap_or("");
    let seg = after.split(['/', '?', '#']).next().unwrap_or("").trim_matches('@');
    let reserved = [
        "", "videos", "directory", "downloads", "settings", "subscriptions",
        "inventory", "wallet", "drops", "turbo", "p", "search",
    ];
    if reserved.contains(&seg) {
        None
    } else {
        Some(seg.to_lowercase())
    }
}

// ---------------------------------------------------------------------------
// yt-dlp probing
// ---------------------------------------------------------------------------

/// The most useful error line from yt-dlp's stderr (prefer an `ERROR:` line).
pub fn last_error_line(stderr: &str) -> Option<String> {
    let mut last: Option<String> = None;
    for line in stderr.lines().rev() {
        let l = line.trim();
        if l.is_empty() {
            continue;
        }
        if let Some(e) = l.strip_prefix("ERROR:") {
            // Strip the leading `[extractor] ` tag, e.g.
            // `[twitch:stream] shroud: The channel is not currently live`.
            let e = e.trim();
            let e = if e.starts_with('[') {
                match e.find("] ") {
                    Some(i) => e[i + 2..].trim(),
                    None => e,
                }
            } else {
                e
            };
            return Some(e.to_string());
        }
        if last.is_none() {
            last = Some(l.to_string());
        }
    }
    last
}

/// Parse yt-dlp's `-J` stdout for a live probe. Pure — unit-tested below.
///
/// `login` is echoed into the result so an unparseable body still labels the
/// entry. Mirrors the reference success branch exactly: prefer the top-level
/// `url`, else the last (usually highest-quality) entry of `formats`.
fn parse_probe_json(stdout: &str, login: &str) -> TwitchResolve {
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(stdout) {
        let live_status = v
            .get("live_status")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let live = v.get("is_live").and_then(|x| x.as_bool()).unwrap_or(false)
            || live_status == "is_live";
        let title = v.get("title").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let channel = v
            .get("channel")
            .or_else(|| v.get("uploader"))
            .and_then(|x| x.as_str())
            .unwrap_or(login)
            .to_string();
        // Prefer the top-level `url` (yt-dlp's selected best format) and
        // fall back to the last (usually highest-quality) HLS format.
        let playable = v
            .get("url")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string())
            .or_else(|| {
                v.get("formats")
                    .and_then(|f| f.as_array())
                    .and_then(|arr| arr.iter().rev().find_map(|f| {
                        f.get("url").and_then(|u| u.as_str()).map(|s| s.to_string())
                    }))
            });
        let error = if playable.is_none() {
            Some("yt-dlp resolved the page but returned no playable stream URL".into())
        } else {
            None
        };
        let headers = header_fields_from(&v);
        return TwitchResolve {
            login: login.to_string(),
            channel,
            live,
            live_status,
            title,
            url: playable,
            headers,
            error,
        };
    }
    TwitchResolve {
        login: login.to_string(),
        channel: String::new(),
        live: false,
        live_status: "error".into(),
        title: String::new(),
        url: None,
        headers: None,
        error: Some("yt-dlp produced no parseable JSON".into()),
    }
}

/// Extract yt-dlp's top-level `http_headers` into an mpv `http-header-fields`
/// string (`Key: Value,Key2: Value2`). `None` when the field is absent/empty or
/// carries no string values — it is never invented. Values are sanitised of
/// CR/LF (an mpv property cannot span lines).
pub fn header_fields_from(v: &serde_json::Value) -> Option<String> {
    let obj = v.get("http_headers")?.as_object()?;
    let mut parts: Vec<String> = Vec::new();
    for (k, val) in obj {
        if let Some(s) = val.as_str() {
            let s = s.replace(['\r', '\n'], " ");
            let s = s.trim();
            if !s.is_empty() {
                parts.push(format!("{k}: {s}"));
            }
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(","))
    }
}

/// Probe a channel/URL with `yt-dlp -J`. Never panics; a failure to even spawn
/// yt-dlp, an offline channel, or a subscriber-only VOD all come back as an
/// honest `error` on the returned struct (the `Result` is kept only to match
/// the reference command signature — it is always `Ok`).
pub fn twitch_resolve(channel_or_url: &str) -> Result<TwitchResolve, String> {
    Ok(probe(channel_or_url))
}

/// The real probe worker behind [`twitch_resolve`].
fn probe(input: &str) -> TwitchResolve {
    let (url, login) = normalize(input);
    if url.is_empty() {
        return TwitchResolve {
            login: String::new(),
            channel: String::new(),
            live: false,
            live_status: "error".into(),
            title: String::new(),
            url: None,
            headers: None,
            error: Some("no channel or URL given".into()),
        };
    }

    // Security #1: never let an option-looking input become a yt-dlp flag, and
    // explicitly terminate the positional list with `--`.
    if let Err(e) = crate::downloads::validate_ytdlp_input(&url) {
        return TwitchResolve {
            login,
            channel: String::new(),
            live: false,
            live_status: "error".into(),
            title: String::new(),
            url: None,
            headers: None,
            error: Some(e),
        };
    }
    let mut cmd = Command::new(ytdlp_bin());
    cmd.args(["--no-warnings", "--no-playlist", "-J", "--", &url])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let output = match cmd.output() {
        Ok(o) => o,
        Err(e) => {
            return TwitchResolve {
                login,
                channel: String::new(),
                live: false,
                live_status: "error".into(),
                title: String::new(),
                url: None,
                headers: None,
                error: Some(format!("failed to run yt-dlp: {e}")),
            };
        }
    };

    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();

    if output.status.success() {
        return parse_probe_json(&stdout, &login);
    }

    // Non-zero exit: surface yt-dlp's own reason. An offline channel is the
    // common, expected case — report it as `offline`, not a hard failure.
    let err = last_error_line(&stderr).unwrap_or_else(|| format!("yt-dlp exited ({})", output.status));
    let lower = err.to_lowercase();
    let offline = lower.contains("not currently live")
        || lower.contains("is offline")
        || lower.contains("no live stream");
    TwitchResolve {
        login,
        channel: String::new(),
        live: false,
        live_status: if offline { "offline".into() } else { "error".into() },
        title: String::new(),
        url: None,
        headers: None,
        error: Some(err),
    }
}

/// Twitch's public GraphQL gateway and the web Client-Id — the same
/// unauthenticated directory endpoint the Twitch web player uses. No OAuth
/// token or Helix Client-Secret is involved (this app has none).
const TWITCH_GQL_URL: &str = "https://gql.twitch.tv/gql";
const TWITCH_WEB_CLIENT_ID: &str = "kimne78kx3ncx6brgo4mv6wki5h1ko";
/// Top live streams across the directory, with the exact fields the UI needs.
const TOP_STREAMS_QUERY: &str = "query TopStreams($first: Int!) { streams(first: $first) { \
    edges { node { id title viewersCount game { name } broadcaster { login } \
    previewImageURL(width: 320, height: 180) } } } }";

/// Shared blocking HTTP client for the Twitch directory call (10 s timeout).
fn gql_client() -> &'static reqwest::blocking::Client {
    use std::sync::OnceLock;
    static C: OnceLock<reqwest::blocking::Client> = OnceLock::new();
    C.get_or_init(|| {
        reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_else(|_| reqwest::blocking::Client::new())
    })
}

/// Fetch the top live streams from Twitch's directory. Blocking; callers run
/// it off the UI thread. A network/HTTP/parse failure is an honest `Err`.
fn fetch_top_streams(limit: u32) -> Result<Vec<TopStream>, String> {
    let body = serde_json::json!({
        "query": TOP_STREAMS_QUERY,
        "variables": { "first": limit },
    });
    let resp = gql_client()
        .post(TWITCH_GQL_URL)
        .header("Client-Id", TWITCH_WEB_CLIENT_ID)
        .header("User-Agent", "Mozilla/5.0 (GalaHub)")
        .json(&body)
        .send()
        .map_err(|e| format!("request failed: {e}"))?;
    let status = resp.status();
    let text = resp
        .text()
        .map_err(|e| format!("read response body: {e}"))?;
    if !status.is_success() {
        return Err(format!("Twitch GQL returned HTTP {}: {}", status.as_u16(), truncate(&text, 160)));
    }
    parse_top_streams(&text)
}

/// Shorten a response snippet for an honest note.
fn truncate(s: &str, n: usize) -> String {
    let t = s.trim();
    if t.chars().count() <= n {
        return t.to_string();
    }
    let cut: String = t.chars().take(n).collect();
    format!("{cut}…")
}

/// Parse a Twitch GQL `streams` response into [`TopStream`] rows. Pure — unit
/// tested against a captured real response. An `errors` array or a missing
/// `data.streams.edges` is an honest `Err`; a node without a broadcaster login
/// is skipped rather than labelled with a made-up channel.
pub fn parse_top_streams(body: &str) -> Result<Vec<TopStream>, String> {
    let v: serde_json::Value = serde_json::from_str(body)
        .map_err(|e| format!("Twitch GQL produced no parseable JSON: {e}"))?;
    if let Some(errs) = v.get("errors").and_then(|e| e.as_array()) {
        if !errs.is_empty() {
            let msg = errs
                .first()
                .and_then(|e| e.get("message"))
                .and_then(|m| m.as_str())
                .unwrap_or("unknown error");
            return Err(format!("Twitch GQL error: {msg}"));
        }
    }
    let edges = v
        .pointer("/data/streams/edges")
        .and_then(|e| e.as_array())
        .ok_or_else(|| "Twitch GQL response had no data.streams.edges".to_string())?;
    let mut out = Vec::new();
    for e in edges {
        let Some(node) = e.get("node") else { continue };
        let login = node
            .pointer("/broadcaster/login")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_lowercase();
        if login.is_empty() {
            continue;
        }
        out.push(TopStream {
            id: node.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            login,
            title: node.get("title").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            game: node
                .pointer("/game/name")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
            viewers: node.get("viewersCount").and_then(|x| x.as_u64()).unwrap_or(0),
            thumbnail: node
                .get("previewImageURL")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string(),
        });
    }
    Ok(out)
}

/// Map a fetch result onto the honest [`TwitchTopStreams`] the UI renders.
/// Pure — unit tested. Never invents rows: an empty or failed fetch is
/// `available: false` with the real reason.
pub fn top_streams_from(result: Result<Vec<TopStream>, String>) -> TwitchTopStreams {
    match result {
        Ok(items) if !items.is_empty() => TwitchTopStreams {
            available: true,
            message: format!(
                "{} live streams from Twitch's directory (unauthenticated GQL).",
                items.len()
            ),
            items,
        },
        Ok(_) => TwitchTopStreams {
            available: false,
            message: "Twitch's directory returned no live streams right now — nothing to list.".into(),
            items: Vec::new(),
        },
        Err(e) => TwitchTopStreams {
            available: false,
            message: format!("Twitch's live directory is unavailable — {e}"),
            items: Vec::new(),
        },
    }
}

/// The live directory of Twitch's top streams (real network call). The UI runs
/// this off the main thread; a failure is an honest `available: false`.
pub fn twitch_top_streams() -> TwitchTopStreams {
    top_streams_from(fetch_top_streams(30))
}

// ---------------------------------------------------------------------------
// Stream preview thumbnails (real Twitch CDN bytes -> a local file)
// ---------------------------------------------------------------------------
//
// GPUI's remote image loading needs an HttpClient that this app does not wire
// up, so the UI downloads each preview to a local file first and renders it
// from disk. The bytes are always Twitch's own CDN response — never a stand-in.

/// The on-disk path for a stream preview: `<dir>/<safe_key>.jpg`. Pure. The key
/// is sanitised to `[A-Za-z0-9_-]` (a login already is, but defensively) and an
/// empty result falls back to `thumb`.
pub fn thumbnail_path(dir: &Path, key: &str) -> PathBuf {
    let safe: String = key
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    let safe = if safe.is_empty() { "thumb".to_string() } else { safe };
    dir.join(format!("{safe}.jpg"))
}

/// Fetch a stream preview thumbnail to [`thumbnail_path`] using the shared
/// client. An existing non-empty file is reused (so a reload is cheap). Writes
/// atomically (sibling `.part` + rename) and only accepts real JPEG/PNG bytes.
/// Honest `Err` on any failure — the caller keeps the placeholder, never art.
pub fn fetch_thumbnail(url: &str, dir: &Path, key: &str) -> Result<PathBuf, String> {
    let dest = thumbnail_path(dir, key);
    if dest.is_file() && dest.metadata().map(|m| m.len() > 0).unwrap_or(false) {
        return Ok(dest);
    }
    let url = url.trim();
    if url.is_empty() {
        return Err("no thumbnail URL".into());
    }
    let resp = gql_client()
        .get(url)
        .header("User-Agent", "Mozilla/5.0 (GalaHub)")
        .send()
        .map_err(|e| format!("thumbnail request failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("thumbnail HTTP {}", resp.status().as_u16()));
    }
    let bytes = resp.bytes().map_err(|e| format!("thumbnail body: {e}"))?;
    // JPEG (FF D8) or PNG (89 50 4E 47) — Twitch previews are JPEG.
    let is_image = bytes.starts_with(&[0xFF, 0xD8]) || bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47]);
    if bytes.len() < 256 || !is_image {
        return Err("thumbnail was not a usable image".into());
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create thumb dir: {e}"))?;
    }
    let tmp = dest.with_extension("jpg.part");
    std::fs::write(&tmp, &bytes).map_err(|e| format!("write thumbnail: {e}"))?;
    std::fs::rename(&tmp, &dest).map_err(|e| format!("finalize thumbnail: {e}"))?;
    Ok(dest)
}

// ---------------------------------------------------------------------------
// Favourites persistence (hub.db, `twitch_favorites` table)
// ---------------------------------------------------------------------------
//
// The reference opened its own short-lived connection inside each command and
// created the table on open; the ported functions take `&Connection` so they
// are testable against an in-memory DB, with [`open_db`] + [`ensure_schema`]
// doing what the reference's `open_db()` did.

/// The default `hub.db` path (`%APPDATA%/media-hub/hub.db`, `GALAHUB_DB`
/// override) shared with the rest of the app.
pub fn db_path() -> Result<PathBuf, String> {
    crate::paths::default_db_path()
}

/// Create the `twitch_favorites` table if it does not exist. Idempotent.
pub fn ensure_schema(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS twitch_favorites (
             channel  TEXT PRIMARY KEY,
             added_at INTEGER NOT NULL
         );",
    )
    .map_err(|e| format!("init twitch_favorites: {e}"))
}

/// The `hub.db` lock wait for the twitch write connection. hub.db is shared
/// with the app's main connection, so a concurrent writer must be waited out
/// rather than surfaced immediately as SQLITE_BUSY (finding A3-04).
pub const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Open the shared `hub.db` read-write, ensuring the table exists. Each caller
/// gets its own short-lived connection (SQLite WAL handles concurrent access
/// with the app's main connection).
pub fn open_db() -> Result<Connection, String> {
    let path = db_path()?;
    open_db_at(&path)
}

/// Open a specific hub.db path read-write: WAL journal + a [`BUSY_TIMEOUT`] so a
/// concurrent writer is waited out, then ensure the schema. [`open_db`] calls
/// this with the default path; tests pass a temp path so the real hub.db is
/// never touched.
fn open_db_at(path: &Path) -> Result<Connection, String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("create media-hub dir: {e}"))?;
    }
    let conn = Connection::open(path).map_err(|e| format!("open hub.db: {e}"))?;
    let _ = conn.pragma_update(None, "journal_mode", "WAL");
    conn.busy_timeout(BUSY_TIMEOUT)
        .map_err(|e| format!("set busy_timeout: {e}"))?;
    ensure_schema(&conn)?;
    Ok(conn)
}

/// Save a channel to Favorites (idempotent — re-adding keeps the original).
pub fn twitch_add_favorite(conn: &Connection, channel: &str) -> Result<TwitchFavorite, String> {
    let (_, login) = normalize(channel);
    if login.is_empty() {
        return Err("could not determine a channel name from that input".into());
    }
    ensure_schema(conn)?;
    conn.execute(
        "INSERT OR IGNORE INTO twitch_favorites (channel, added_at) VALUES (?1, ?2)",
        params![login, now_secs()],
    )
    .map_err(|e| format!("add favorite: {e}"))?;
    let added_at: i64 = conn
        .query_row(
            "SELECT added_at FROM twitch_favorites WHERE channel = ?1",
            params![login],
            |row| row.get(0),
        )
        .unwrap_or_else(|_| now_secs());
    Ok(TwitchFavorite { channel: login, added_at })
}

/// List saved favourites, newest first.
pub fn twitch_list_favorites(conn: &Connection) -> Result<Vec<TwitchFavorite>, String> {
    ensure_schema(conn)?;
    let mut stmt = conn
        .prepare("SELECT channel, added_at FROM twitch_favorites ORDER BY added_at DESC, channel ASC")
        .map_err(|e| format!("list favorites prepare: {e}"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok(TwitchFavorite {
                channel: row.get(0)?,
                added_at: row.get(1)?,
            })
        })
        .map_err(|e| format!("list favorites query: {e}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("list favorites rows: {e}"))
}

/// Remove a favourite. Silently succeeds if it was not saved.
pub fn twitch_remove_favorite(conn: &Connection, channel: &str) -> Result<(), String> {
    let (_, login) = normalize(channel);
    if login.is_empty() {
        return Err("could not determine a channel name from that input".into());
    }
    ensure_schema(conn)?;
    conn.execute(
        "DELETE FROM twitch_favorites WHERE channel = ?1",
        params![login],
    )
    .map_err(|e| format!("remove favorite: {e}"))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Ad-break detection (honest, heuristic — always reported as "unverified")
// ---------------------------------------------------------------------------
//
// Twitch gives an unauthenticated viewer no reliable ad signal: the HLS
// playlist for an unauth stream carries no dependable SCTE-35 / ad-cue
// markers, and there is no API to ask "is an ad playing right now". The only
// thing we can honestly observe is how mpv's playback timelines move. The
// classic unauthenticated-ad symptom is a frozen video timeline (`video-pts`
// stops advancing) while the audio timeline keeps going — the "frozen frame +
// audio" glitch. We sample the timelines twice and score that pattern.
//
// This is a HEURISTIC and is NEVER reported as a confirmed ad. The struct
// carries `detection: "unverified"` unconditionally.
//
// Only the PURE scorer ([`analyze`]) is ported here. The sampling half reads
// `AppState`/mpv and stays in the shell (`crates/app`); the reference's
// `twitch_ad_probe` command wrapped `take_sample` + a 0.9 s wait + `analyze`.

/// Honest result of one ad-detection probe.
#[derive(Debug, Clone, Serialize)]
pub struct AdProbe {
    /// True when mpv has something loaded.
    pub loaded: bool,
    /// `playing` | `suspected_ad` | `buffering` | `paused` | `no_media` | `unknown`.
    pub state: String,
    /// Always `"unverified"` — this detector cannot confirm an ad.
    pub detection: String,
    /// 0.0..=1.0 heuristic confidence in `suspected_ad` (0 when not detecting).
    pub confidence: f64,
    /// Plain-language explanation of the current state.
    pub note: String,
    pub video_advancing: bool,
    pub audio_advancing: bool,
    /// Video/audio presentation timestamps in seconds (-1.0 when absent).
    pub video_pts: f64,
    pub audio_pts: f64,
    /// mpv's measured output frame rate (0 when none).
    pub estimated_fps: f64,
    pub paused_for_cache: bool,
    pub paused: bool,
    /// True once the loaded file has reached its end (keep-open leaves it set).
    pub eof: bool,
    pub time_pos: f64,
    pub duration: f64,
}

/// One snapshot of mpv's playback timelines.
#[derive(Debug, Clone)]
pub struct PlaySample {
    pub loaded: bool,
    pub video_pts: f64,
    pub audio_pts: f64,
    pub fps: f64,
    pub paused_for_cache: bool,
    pub paused: bool,
    pub eof: bool,
    pub idle: bool,
    pub time_pos: f64,
    pub duration: f64,
}

/// Score two samples into an honest [`AdProbe`]. Pure — unit-tested below.
///
/// Video liveness is taken from `video-pts` when mpv exposes it; on some live
/// HLS streams (observed on real Twitch) `video-pts` is unavailable, so we fall
/// back to mpv's measured output frame rate (`estimated-vf-fps`) — a stalled
/// video filter chain drops it toward zero while audio keeps going.
pub fn analyze(s0: &PlaySample, s1: &PlaySample) -> AdProbe {
    let dvid = s1.video_pts - s0.video_pts;
    let daud = s1.audio_pts - s0.audio_pts;
    let video_adv = dvid.is_finite() && dvid > 0.15;
    let audio_adv = daud.is_finite() && daud > 0.15;
    let pts_video = !s0.video_pts.is_nan();
    let has_audio = !s0.audio_pts.is_nan();
    // Video is "present" if we can see its PTS or mpv reports a live frame rate.
    let has_video = pts_video || s0.fps > 0.1 || s1.fps > 0.1;
    // Video is "frozen": the PTS stopped (when available), otherwise the filter
    // chain is producing (almost) no frames.
    let video_frozen = if pts_video {
        !video_adv
    } else {
        s1.fps < 1.0
    };

    let (state, confidence, note): (&str, f64, &str) = if !s1.loaded {
        ("no_media", 0.0, "Nothing is loaded in the player.")
    } else if s1.paused {
        ("paused", 0.0, "Playback is paused — no signal to read.")
    } else if s1.paused_for_cache {
        (
            "buffering",
            0.10,
            "Buffering (paused-for-cache). A stall here is the network, not \
             necessarily an ad — cannot tell apart.",
        )
    } else if !has_video && !has_audio {
        (
            "unknown",
            0.0,
            "The stream exposes no video/audio timelines yet (still resolving?).",
        )
    } else if !has_video {
        // Audio-only: nothing to freeze-compare, audio advancing = normal.
        if audio_adv {
            ("playing", 0.0, "Audio-only stream, audio timeline advancing.")
        } else {
            ("unknown", 0.0, "Audio-only stream with no advancing timeline.")
        }
    } else if audio_adv && video_frozen {
        (
            "suspected_ad",
            0.55,
            "Audio kept advancing while the video timeline stalled/froze — \
             matches the unauthenticated Twitch ad pattern. Heuristic only; \
             unverified.",
        )
    } else if audio_adv && !video_frozen {
        (
            "playing",
            0.0,
            "Video (and audio) timelines advancing — looks like normal playback.",
        )
    } else if !audio_adv && video_frozen {
        (
            "suspected_ad",
            0.35,
            "Both video and audio are frozen with no live frame rate. An ad or \
             a hard stall — this detector cannot tell them apart.",
        )
    } else {
        ("unknown", 0.0, "Timelines are moving irregularly — inconclusive.")
    };

    AdProbe {
        loaded: s1.loaded,
        state: state.into(),
        detection: "unverified".into(),
        confidence,
        note: note.into(),
        video_advancing: video_adv,
        audio_advancing: audio_adv,
        video_pts: if s1.video_pts.is_finite() { s1.video_pts } else { -1.0 },
        audio_pts: if s1.audio_pts.is_finite() { s1.audio_pts } else { -1.0 },
        estimated_fps: if s1.fps.is_finite() { s1.fps } else { 0.0 },
        paused_for_cache: s1.paused_for_cache,
        paused: s1.paused,
        eof: s1.eof,
        time_pos: s1.time_pos,
        duration: s1.duration,
    }
}

// ---------------------------------------------------------------------------
// Shorts break playback (yt-dlp resolve)
// ---------------------------------------------------------------------------

/// Default Shorts source when the user hasn't chosen one. A YouTube channel's
/// `/shorts` tab resolved with yt-dlp — reliable, endless real Shorts, no API
/// key and no fixed video to rot. A plain `#shorts` ytsearch returns long
/// compilation videos (verified), so a tab URL is the practical default; the
/// UI lets the user point it anywhere (URL or `ytsearchN:` query).
pub const DEFAULT_SHORTS_SOURCE: &str = "https://www.youtube.com/@zachking/shorts";

/// One Shorts entry returned by `twitch_shorts_resolve`.
#[derive(Debug, Clone, Serialize)]
pub struct ShortsItem {
    pub id: String,
    pub title: String,
    /// The watch URL to hand back to `twitch_shorts_play`.
    pub url: String,
    pub duration: f64,
}

/// A resolved Shorts playlist.
#[derive(Debug, Clone, Serialize)]
pub struct ShortsList {
    /// The exact source that was resolved (echoed back for the honest UI).
    pub source: String,
    pub items: Vec<ShortsItem>,
}

/// Run yt-dlp with the given args and return stdout on success, or the most
/// useful error line on failure. No console window (Windows).
fn run_ytdlp(args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new(ytdlp_bin());
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let out = cmd.output().map_err(|e| format!("failed to run yt-dlp: {e}"))?;
    if !out.status.success() {
        let e = last_error_line(&String::from_utf8_lossy(&out.stderr));
        return Err(e.unwrap_or_else(|| format!("yt-dlp exited ({})", out.status)));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Parse yt-dlp's `--flat-playlist -J` stdout into a [`ShortsList`]. Pure —
/// unit-tested below. `query` is the resolved source string, echoed back.
fn parse_shorts_entries(stdout: &str, query: &str, limit: usize) -> Result<ShortsList, String> {
    let v: serde_json::Value = serde_json::from_str(stdout)
        .map_err(|e| format!("yt-dlp produced no parseable JSON: {e}"))?;
    let entries = v
        .get("entries")
        .and_then(|e| e.as_array())
        .cloned()
        .unwrap_or_default();
    let mut items = Vec::new();
    for e in entries.iter().take(limit) {
        let id = e.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let title = e.get("title").and_then(|x| x.as_str()).unwrap_or("").to_string();
        // Flat-playlist entries usually carry only an `id`; build the watch URL.
        let url = e
            .get("webpage_url")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string())
            .or_else(|| {
                e.get("url")
                    .and_then(|x| x.as_str())
                    .filter(|u| u.starts_with("http"))
                    .map(|s| s.to_string())
            })
            .unwrap_or_else(|| {
                if id.is_empty() {
                    String::new()
                } else {
                    format!("https://www.youtube.com/watch?v={id}")
                }
            });
        if url.is_empty() {
            continue;
        }
        let duration = e.get("duration").and_then(|x| x.as_f64()).unwrap_or(0.0);
        items.push(ShortsItem { id, title, url, duration });
    }
    // Prefer genuinely short clips (ad breaks shouldn't get a 45-minute video).
    // Keep unknowns (duration 0); only drop clearly-long entries, and only if
    // enough short ones remain.
    let short: Vec<ShortsItem> = items
        .iter()
        .filter(|i| i.duration == 0.0 || i.duration <= 180.0)
        .cloned()
        .collect();
    let items = if short.len() >= 3 { short } else { items };
    if items.is_empty() {
        return Err("yt-dlp returned no entries for that Shorts source".into());
    }
    Ok(ShortsList { source: query.to_string(), items })
}

/// Resolve a Shorts source into a flat list of playable entries. `source` may
/// be a YouTube URL, a `ytsearchN:` query, or a bare search phrase (which gets
/// wrapped as `ytsearchN:<phrase>`). Cheap (`--flat-playlist`) — the direct
/// media URL is only resolved later, per Short, by mpv's ytdl_hook.
pub fn twitch_shorts_resolve(source: Option<String>, limit: Option<u32>) -> Result<ShortsList, String> {
    shorts_list(source, limit.unwrap_or(24))
}

/// Build the yt-dlp query for a Shorts source. A URL (`contains "://"`) or an
/// explicit `ytsearchN:` query passes through verbatim; any other bare phrase
/// becomes `ytsearch<limit>:<phrase>`; an empty/blank source falls back to
/// [`DEFAULT_SHORTS_SOURCE`]. Pure — unit-tested below.
pub fn shorts_query(source: Option<&str>, limit: u32) -> String {
    let src = source
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_SHORTS_SOURCE);
    if src.contains("://") || src.starts_with("ytsearch") {
        src.to_string()
    } else {
        format!("ytsearch{limit}:{src}")
    }
}

/// The real Shorts worker behind [`twitch_shorts_resolve`].
fn shorts_list(source: Option<String>, limit: u32) -> Result<ShortsList, String> {
    let limit = limit.clamp(1, 60);
    let query = shorts_query(source.as_deref(), limit);
    // Security #1: reject an option-looking query and terminate the positional
    // list with `--` before handing it to yt-dlp.
    crate::downloads::validate_ytdlp_input(&query)?;
    let stdout = run_ytdlp(&[
        "--no-warnings",
        "--ignore-errors",
        "--flat-playlist",
        "--js-runtimes",
        "node",
        "-J",
        "--",
        &query,
    ])?;
    parse_shorts_entries(&stdout, &query, limit as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_bare_login() {
        assert_eq!(
            normalize("Shroud"),
            ("https://www.twitch.tv/shroud".to_string(), "shroud".to_string())
        );
    }

    #[test]
    fn normalize_handle_and_hostform() {
        assert_eq!(normalize("@jynxzi").1, "jynxzi");
        assert_eq!(
            normalize("twitch.tv/jynxzi").0,
            "https://www.twitch.tv/jynxzi"
        );
    }

    #[test]
    fn normalize_full_url_keeps_url_extracts_login() {
        let (url, login) = normalize("https://www.twitch.tv/shroud/videos/123");
        assert_eq!(url, "https://www.twitch.tv/shroud/videos/123");
        assert_eq!(login, "shroud");
    }

    #[test]
    fn normalize_empty_is_empty() {
        assert_eq!(normalize("   "), (String::new(), String::new()));
    }

    #[test]
    fn login_from_url_ignores_non_channels() {
        assert_eq!(login_from_url("https://www.twitch.tv/videos/123"), None);
        assert_eq!(login_from_url("https://youtube.com/watch?v=1"), None);
        assert_eq!(
            login_from_url("https://www.twitch.tv/jynxzi"),
            Some("jynxzi".to_string())
        );
    }

    #[test]
    fn last_error_line_prefers_tagged_error() {
        let stderr = "WARNING: something\nERROR: [twitch:stream] shroud: The channel is not currently live\n";
        assert_eq!(
            last_error_line(stderr).as_deref(),
            Some("shroud: The channel is not currently live")
        );
        // No ERROR line -> last non-empty line.
        assert_eq!(
            last_error_line("line a\n\nline b\n").as_deref(),
            Some("line b")
        );
    }

    // --- parser fixtures ---------------------------------------------------

    #[test]
    fn parse_probe_json_live_uses_top_level_url() {
        // Realistic yt-dlp -J body for a live channel.
        let json = r#"{
            "id": "123456789",
            "title": "Ranked grind to Radiant",
            "channel": "shroud",
            "uploader": "shroud",
            "is_live": true,
            "live_status": "is_live",
            "url": "https://video-edge.shroud.ttvnw.net/live/123/index.m3u8",
            "formats": [
                {"url": "https://x/160p.m3u8"},
                {"url": "https://x/1080p60.m3u8"}
            ]
        }"#;
        let r = parse_probe_json(json, "shroud");
        assert!(r.live);
        assert_eq!(r.live_status, "is_live");
        assert_eq!(r.title, "Ranked grind to Radiant");
        assert_eq!(r.channel, "shroud");
        assert_eq!(
            r.url.as_deref(),
            Some("https://video-edge.shroud.ttvnw.net/live/123/index.m3u8")
        );
        assert!(r.error.is_none());
    }

    #[test]
    fn parse_probe_json_falls_back_to_last_format() {
        // No top-level url: pick the LAST format entry (highest quality).
        let json = r#"{
            "uploader": "jynxzi",
            "live_status": "not_live",
            "formats": [
                {"url": "https://x/360p.m3u8"},
                {"url": "https://x/720p60.m3u8"}
            ]
        }"#;
        let r = parse_probe_json(json, "jynxzi");
        assert!(!r.live);
        assert_eq!(r.channel, "jynxzi");
        assert_eq!(r.url.as_deref(), Some("https://x/720p60.m3u8"));
    }

    #[test]
    fn parse_probe_json_no_playable_url_is_error() {
        let json = r#"{"channel": "shroud", "live_status": "post_live"}"#;
        let r = parse_probe_json(json, "shroud");
        assert!(r.url.is_none());
        assert!(r.error.as_deref().unwrap().contains("no playable stream URL"));
        assert!(r.headers.is_none());
    }

    #[test]
    fn parse_probe_json_extracts_http_headers_for_mpv() {
        let json = r#"{
            "live_status": "is_live",
            "url": "https://x/y.m3u8",
            "http_headers": {
                "User-Agent": "yt-dlp/2026.01",
                "Referer": "https://www.twitch.tv/"
            }
        }"#;
        let r = parse_probe_json(json, "shroud");
        let h = r.headers.as_deref().unwrap();
        // Comma-joined "Key: Value" pairs, either order (object key order is not
        // guaranteed). mpv consumes this as `http-header-fields`.
        assert!(h.contains("User-Agent: yt-dlp/2026.01"), "got {h}");
        assert!(h.contains("Referer: https://www.twitch.tv/"), "got {h}");
        assert!(!h.contains('\n') && !h.contains('\r'));
    }

    #[test]
    fn parse_probe_json_headers_sanitised_and_empty_is_none() {
        // CR/LF in a header value cannot span an mpv property line.
        let r = parse_probe_json(
            r#"{"url":"u","http_headers":{"X-A":"a\r\nb"}}"#,
            "c",
        );
        assert_eq!(r.headers.as_deref(), Some("X-A: a  b"));
        // No string values -> None (never a fabricated header).
        let r2 = parse_probe_json(r#"{"url":"u","http_headers":{}}"#, "c");
        assert!(r2.headers.is_none());
    }

    #[test]
    fn parse_probe_json_garbage_is_error() {
        let r = parse_probe_json("not json at all", "shroud");
        assert_eq!(r.live_status, "error");
        assert!(r.error.as_deref().unwrap().contains("no parseable JSON"));
    }

    #[test]
    fn parse_shorts_entries_builds_watch_urls_and_filters() {
        // Realistic flat-playlist body: only ids + a couple of durations.
        let json = r#"{
            "entries": [
                {"id": "aaa", "title": "short one", "duration": 22.0},
                {"id": "bbb", "title": "short two", "duration": 12.0},
                {"id": "ccc", "title": "short three", "duration": 45.0},
                {"id": "ddd", "title": "long compilation", "duration": 2700.0},
                {"id": "eee", "title": "no duration"}
            ]
        }"#;
        let list = parse_shorts_entries(json, "https://www.youtube.com/@zachking/shorts", 24).unwrap();
        assert_eq!(list.source, "https://www.youtube.com/@zachking/shorts");
        // 4 keepers: the 2700s one is dropped because >=3 short ones remain.
        assert_eq!(list.items.len(), 4);
        assert_eq!(list.items[0].url, "https://www.youtube.com/watch?v=aaa");
        assert_eq!(list.items[0].title, "short one");
        assert_eq!(list.items[3].duration, 0.0);
    }

    #[test]
    fn parse_shorts_entries_empty_is_error() {
        let e = parse_shorts_entries(r#"{"entries": []}"#, "ytsearch3:cats", 24).unwrap_err();
        assert!(e.contains("no entries"));
    }

    #[test]
    fn shorts_query_passthrough_search_and_default() {
        // Blank/None -> the built-in default source, verbatim.
        assert_eq!(shorts_query(None, 24), DEFAULT_SHORTS_SOURCE);
        assert_eq!(shorts_query(Some("   "), 5), DEFAULT_SHORTS_SOURCE);
        // A URL passes through unchanged (no ytsearch wrapping).
        assert_eq!(
            shorts_query(Some("  https://www.youtube.com/@x/shorts "), 24),
            "https://www.youtube.com/@x/shorts"
        );
        // An explicit ytsearchN: query is left as-is.
        assert_eq!(shorts_query(Some("ytsearch3:cats"), 9), "ytsearch3:cats");
        // A bare phrase becomes ytsearch<limit>:<phrase>.
        assert_eq!(shorts_query(Some("funny cats"), 7), "ytsearch7:funny cats");
    }

    // --- favourites (in-memory hub.db stand-in) ----------------------------

    fn mem_db() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        ensure_schema(&c).unwrap();
        c
    }

    #[test]
    fn favorites_add_list_remove_roundtrip() {
        let c = mem_db();
        let f = twitch_add_favorite(&c, "@Shroud").unwrap();
        assert_eq!(f.channel, "shroud"); // normalised, stored lower-case
        twitch_add_favorite(&c, "jynxzi").unwrap();
        // Idempotent: re-adding keeps the original timestamp.
        let again = twitch_add_favorite(&c, "shroud").unwrap();
        assert_eq!(again.added_at, f.added_at);

        let list = twitch_list_favorites(&c).unwrap();
        assert_eq!(list.len(), 2);
        let names: Vec<_> = list.iter().map(|x| x.channel.as_str()).collect();
        assert!(names.contains(&"shroud") && names.contains(&"jynxzi"));

        twitch_remove_favorite(&c, "shroud").unwrap();
        let after = twitch_list_favorites(&c).unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].channel, "jynxzi");
        // Removing a non-existent favourite is a silent success.
        assert!(twitch_remove_favorite(&c, "ghost").is_ok());
    }

    #[test]
    fn favorites_reject_undeterminable_input() {
        let c = mem_db();
        assert!(twitch_add_favorite(&c, "   ").is_err());
        assert!(twitch_remove_favorite(&c, "https://www.twitch.tv/videos/1").is_err());
    }

    #[test]
    fn open_db_at_sets_busy_timeout_and_schema(/* A3-04 */) {
        let dir = std::env::temp_dir()
            .join(format!("galahub_twitch_busy_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("hub.db");
        let conn = open_db_at(&path).unwrap();
        let ms: i64 = conn
            .pragma_query_value(None, "busy_timeout", |r| r.get(0))
            .unwrap();
        assert_eq!(ms, BUSY_TIMEOUT.as_millis() as i64);
        assert_eq!(ms, 5000);
        // The favourites schema was created by open.
        twitch_list_favorites(&conn).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_top_streams_reads_real_fields() {
        // Captured shape of a real unauthenticated GQL `streams` response.
        let json = r#"{"data":{"streams":{"edges":[
            {"node":{"id":"316897185521","title":"RTA in Japan Winter 2026",
             "viewersCount":26844,"game":{"name":"Crime Crackers"},
             "broadcaster":{"login":"rtainjapan"},
             "previewImageURL":"https://static-cdn.jtvnw.net/previews-ttv/live_user_rtainjapan-320x180.jpg"}},
            {"node":{"id":"2","title":"chatting","viewersCount":5,"game":null,
             "broadcaster":{"login":"Bob"},"previewImageURL":""}}
        ]}}}"#;
        let rows = parse_top_streams(json).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].login, "rtainjapan");
        assert_eq!(rows[0].game, "Crime Crackers");
        assert_eq!(rows[0].viewers, 26844);
        assert!(rows[0].thumbnail.ends_with("320x180.jpg"));
        // A null game is an honest empty string, not omitted; login lower-cased.
        assert_eq!(rows[1].game, "");
        assert_eq!(rows[1].login, "bob");
        assert_eq!(rows[1].thumbnail, "");
    }

    #[test]
    fn parse_top_streams_skips_nodes_without_a_login() {
        let json = r#"{"data":{"streams":{"edges":[
            {"node":{"id":"1","title":"x","viewersCount":1,"broadcaster":{"login":""}}},
            {"node":{"id":"2","title":"y","viewersCount":2,"broadcaster":{"login":"ok"}}},
            {}
        ]}}}"#;
        let rows = parse_top_streams(json).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].login, "ok");
    }

    #[test]
    fn parse_top_streams_errors_and_missing_data_are_honest() {
        assert!(parse_top_streams(r#"{"errors":[{"message":"bad query"}]}"#)
            .unwrap_err()
            .contains("bad query"));
        assert!(parse_top_streams(r#"{"data":{}}"#)
            .unwrap_err()
            .contains("no data.streams.edges"));
        assert!(parse_top_streams("not json")
            .unwrap_err()
            .contains("no parseable JSON"));
    }

    #[test]
    fn top_streams_from_maps_every_state_honestly() {
        let row = TopStream {
            id: "1".into(),
            login: "a".into(),
            title: "t".into(),
            game: "g".into(),
            viewers: 9,
            thumbnail: "u".into(),
        };
        let ok = top_streams_from(Ok(vec![row]));
        assert!(ok.available && ok.items.len() == 1);
        let empty = top_streams_from(Ok(Vec::new()));
        assert!(!empty.available && empty.items.is_empty());
        assert!(empty.message.contains("no live streams"));
        let err = top_streams_from(Err("timeout".into()));
        assert!(!err.available && err.items.is_empty());
        assert!(err.message.contains("timeout"));
    }

    #[test]
    fn thumbnail_path_sanitises_keys() {
        let d = Path::new("/tmp/x");
        assert_eq!(thumbnail_path(d, "shroud"), d.join("shroud.jpg"));
        assert_eq!(thumbnail_path(d, "a/b c"), d.join("abc.jpg"));
        assert_eq!(thumbnail_path(d, ""), d.join("thumb.jpg"));
        assert_eq!(thumbnail_path(d, "..%$#"), d.join("thumb.jpg"));
    }

    #[test]
    fn fetch_thumbnail_reuses_an_existing_file_without_network() {
        let dir = std::env::temp_dir().join(format!("galahub_thumb_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = thumbnail_path(&dir, "jynxzi");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&p, b"already here").unwrap();
        // A bogus URL is never contacted when a non-empty file already exists.
        let got = fetch_thumbnail("https://127.0.0.1:1/nope.jpg", &dir, "jynxzi").unwrap();
        assert_eq!(got, p);
        // An empty URL with no cached file is an honest error (no network).
        let e = fetch_thumbnail("   ", &dir, "brand_new").unwrap_err();
        assert!(e.contains("no thumbnail URL"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- ad heuristic ------------------------------------------------------

    fn sample(v: f64, a: f64, fps: f64) -> PlaySample {
        PlaySample {
            loaded: true,
            video_pts: v,
            audio_pts: a,
            fps,
            paused_for_cache: false,
            paused: false,
            eof: false,
            idle: false,
            time_pos: v,
            duration: 0.0,
        }
    }

    #[test]
    fn analyze_flags_frozen_video_advancing_audio() {
        let p = analyze(&sample(10.0, 10.0, 60.0), &sample(10.0, 11.0, 0.2));
        assert_eq!(p.state, "suspected_ad");
        assert_eq!(p.detection, "unverified"); // never claims a confirmed ad
        assert!(p.confidence > 0.0);
        assert!(p.audio_advancing && !p.video_advancing);
    }

    #[test]
    fn analyze_uses_framerate_when_video_pts_absent() {
        // Real Twitch live HLS: video-pts unavailable, so liveness comes from
        // estimated-vf-fps. Audio advancing + fps collapsed => suspected_ad.
        let mut s0 = sample(f64::NAN, 10.0, 30.0);
        let mut s1 = sample(f64::NAN, 11.0, 0.2);
        s0.time_pos = 10.0;
        s1.time_pos = 11.0;
        let p = analyze(&s0, &s1);
        assert_eq!(p.state, "suspected_ad");
        assert!(p.audio_advancing);
    }

    #[test]
    fn analyze_healthy_live_stream_not_flagged() {
        // The observed live case: audio advances, fps healthy => playing.
        let p = analyze(&sample(f64::NAN, 6.4, 30.0), &sample(f64::NAN, 8.3, 30.0));
        assert_eq!(p.state, "playing");
        assert_eq!(p.confidence, 0.0);
    }

    #[test]
    fn analyze_normal_playback_is_playing() {
        let p = analyze(&sample(10.0, 10.0, 60.0), &sample(11.0, 11.0, 60.0));
        assert_eq!(p.state, "playing");
        assert_eq!(p.detection, "unverified");
        assert!(p.video_advancing && p.audio_advancing);
    }

    #[test]
    fn analyze_frozen_both_is_suspected_low_confidence() {
        let p = analyze(&sample(10.0, 10.0, 0.0), &sample(10.0, 10.0, 0.0));
        assert_eq!(p.state, "suspected_ad");
        assert!(p.confidence < 0.55, "frozen-both must score below audio-only freeze");
    }

    #[test]
    fn analyze_no_media_when_nothing_loaded() {
        let s = PlaySample {
            loaded: false,
            video_pts: f64::NAN,
            audio_pts: f64::NAN,
            fps: 0.0,
            paused_for_cache: false,
            paused: false,
            eof: false,
            idle: true,
            time_pos: 0.0,
            duration: 0.0,
        };
        let p = analyze(&s, &s);
        assert_eq!(p.state, "no_media");
        assert_eq!(p.confidence, 0.0);
    }

    #[test]
    fn analyze_buffering_is_not_an_ad() {
        let mut a = sample(10.0, 10.0, 60.0);
        let mut b = sample(10.0, 10.0, 0.0);
        a.paused_for_cache = true;
        b.paused_for_cache = true;
        let p = analyze(&a, &b);
        assert_eq!(p.state, "buffering");
    }
}
