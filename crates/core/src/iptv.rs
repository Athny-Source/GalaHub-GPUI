//! IPTV source plugin — M3U/M3U8 playlists.
//!
//! Tauri-free port of `E:/MediaHub/src-tauri/src/iptv.rs`. Every Tauri command
//! becomes a plain function taking an open `&Connection` (or a local path) and
//! returning `Result<_, String>`, so the GPUI shell opens one connection to the
//! shared `hub.db` and calls straight in.
//!
//! Supported playlist formats:
//!   * `#EXTM3U` extended playlists — `#EXTINF:<dur> tvg-id=… tvg-logo=…
//!     tvg-name=… group-title=…,<Display Name>`; `#EXTVLCOPT:http-referrer=…` /
//!     `http-user-agent=…`; `#KODIPROP:inputstream.adaptive.stream_headers=…`.
//!   * Plain URL lists — one stream URL per line, no directives.
//!
//! Schema (created on first use via [`init`], additive to the existing db):
//!   iptv_sources(id, name, url, channel_count, created_at)
//!   iptv_channels(id, source_id, position, name, url, logo, group_name,
//!                 tvg_name, referer, user_agent)
//!   iptv_favorite_groups(source_id, group_name, added_at)   — starred groups
//!   iptv_favorite_channels(channel_id, added_at)            — starred channels
//!
//! Write gate: every INSERT/DELETE here goes through the `writes` single door.
//! The gated doors are [`iptv_load_url_gated`], [`iptv_load_file_gated`],
//! [`iptv_remove_source_gated`], [`iptv_toggle_fav_channel_gated`] and
//! [`iptv_toggle_fav_group_gated`]; each checks [`writes::WriteGate`], backs
//! hub.db up once per session and sets a busy timeout. The old ungated
//! `iptv_load_url` / `iptv_load_file` / `iptv_remove_source` /
//! `iptv_toggle_fav_*` entry points now return [`WRITE_GATE_MSG`]. Reads
//! ([`iptv_sources`], [`iptv_groups`], [`iptv_list_channels`], [`iptv_play`], …)
//! are unchanged. [`init`] is an idempotent schema bootstrap, not a data write.
//!
//! NOT PORTED — scheduled recording. The reference's recorder
//! (`spawn_recorder` + `recorder_loop` + `recorder_tick` +
//! `startup_recorder_state`, `iptv_record_schedule` / `iptv_recordings_list` /
//! `iptv_record_cancel` / `iptv_recording_now`, and the `iptv_recordings`
//! table) is deliberately left out: it depends on spawning and killing an
//! `ffmpeg` child process, a background scheduler thread, APPDATA recording
//! paths and Windows `CREATE_NO_WINDOW` process flags — all app-shell /
//! OS-coupled concerns, not tauri-free data logic. The `iptv_recordings` table
//! is therefore not created here; a hub.db written by the Tauri app keeps its
//! rows untouched.

use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::writes::{self, WriteGate};

/// Honest refusal returned by every *ungated* IPTV write door. Writes only pass
/// through the `_gated` variants, which check [`writes::WriteGate`], take the
/// once-per-session `hub.db.bak-<ts>` backup and set a busy timeout first.
pub const WRITE_GATE_MSG: &str =
    "iptv writes require the write gate (use iptv_load_url_gated / \
     iptv_load_file_gated / iptv_remove_source_gated / \
     iptv_toggle_fav_channel_gated / iptv_toggle_fav_group_gated)";

/// The single IPTV write door: refuse when the gate is closed, otherwise set a
/// 5 s busy timeout and (for a file-backed connection) take the backup the
/// `writes` module guarantees before the first mutation. An in-memory
/// connection has no file to back up, so the backup is skipped there.
fn gate_and_backup(conn: &Connection, gate: &WriteGate) -> Result<(), String> {
    if !gate.is_allowed() {
        return Err(WRITE_GATE_MSG.to_string());
    }
    let _ = conn.busy_timeout(Duration::from_secs(5));
    if let Some(p) = conn.path().filter(|p| !p.is_empty()) {
        writes::backup_db(Path::new(p), writes::now_unix())
            .map_err(|e| format!("iptv backup: {e}"))?;
    }
    Ok(())
}

/// Default free public test catalogue (iptv-org, all countries).
pub const DEFAULT_PLAYLIST: &str = "https://iptv-org.github.io/iptv/index.m3u";

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Serialized row types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct IptvSource {
    pub id: i64,
    pub name: String,
    pub url: String,
    pub channel_count: i64,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct IptvChannel {
    pub id: i64,
    pub source_id: i64,
    pub position: i64,
    pub name: String,
    pub url: String,
    pub logo: Option<String>,
    pub group_name: Option<String>,
    pub tvg_name: Option<String>,
    /// True when this channel is starred (see [`iptv_toggle_fav_channel`]).
    pub favorited: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct IptvChannelPage {
    pub total: i64,
    pub offset: i64,
    pub limit: i64,
    pub items: Vec<IptvChannel>,
}

#[derive(Debug, Clone, Serialize)]
pub struct IptvGroup {
    pub name: String,
    pub count: i64,
    /// True when this group is starred for its source.
    pub favorited: bool,
}

/// One starred group, resolved with its source and current channel count, for
/// the top-level "Favorites" view.
#[derive(Debug, Clone, Serialize)]
pub struct IptvFavGroup {
    pub source_id: i64,
    pub source_name: String,
    pub name: String,
    pub count: i64,
}

/// Result of a favourite toggle: the state after the toggle.
#[derive(Debug, Clone, Serialize)]
pub struct IptvFavToggle {
    pub favorited: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct IptvLoadResult {
    pub source_id: i64,
    pub name: String,
    pub channel_count: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct IptvPlayResult {
    pub channel_id: i64,
    pub name: String,
    pub play_url: String,
    pub referer: Option<String>,
    pub user_agent: Option<String>,
}

impl IptvPlayResult {
    /// The mpv `http-header-fields` value the player should be handed for this
    /// stream, in the reference's `"Header: value,Header2: value2"` shape.
    /// An empty string means "clear any headers left from a previous stream".
    pub fn header_fields(&self) -> String {
        header_fields(self.referer.as_deref(), self.user_agent.as_deref())
    }
}

// ---------------------------------------------------------------------------
// DB helpers
// ---------------------------------------------------------------------------

/// Create the IPTV schema (idempotent — `CREATE TABLE IF NOT EXISTS`). Call
/// once on startup with an open connection to hub.db. No `iptv_recordings`
/// table: the recorder is not ported (see the module doc).
pub fn init(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "PRAGMA foreign_keys = ON;

         CREATE TABLE IF NOT EXISTS iptv_sources (
             id            INTEGER PRIMARY KEY AUTOINCREMENT,
             name          TEXT    NOT NULL,
             url           TEXT    NOT NULL,
             channel_count INTEGER NOT NULL DEFAULT 0,
             created_at    INTEGER NOT NULL
         );

         CREATE TABLE IF NOT EXISTS iptv_channels (
             id         INTEGER PRIMARY KEY AUTOINCREMENT,
             source_id  INTEGER NOT NULL,
             position   INTEGER NOT NULL,
             name       TEXT    NOT NULL,
             url        TEXT    NOT NULL,
             logo       TEXT,
             group_name TEXT,
             tvg_name   TEXT,
             referer    TEXT,
             user_agent TEXT,
             FOREIGN KEY (source_id) REFERENCES iptv_sources(id) ON DELETE CASCADE
         );

         CREATE INDEX IF NOT EXISTS idx_iptv_channels_source
             ON iptv_channels(source_id, position);

         CREATE INDEX IF NOT EXISTS idx_iptv_channels_group
             ON iptv_channels(group_name);

         CREATE TABLE IF NOT EXISTS iptv_favorite_groups (
             source_id  INTEGER NOT NULL,
             group_name TEXT    NOT NULL,
             added_at   INTEGER NOT NULL,
             PRIMARY KEY (source_id, group_name)
         );

         CREATE TABLE IF NOT EXISTS iptv_favorite_channels (
             channel_id INTEGER PRIMARY KEY,
             added_at   INTEGER NOT NULL,
             FOREIGN KEY (channel_id) REFERENCES iptv_channels(id) ON DELETE CASCADE
         );",
    )
    .map_err(|e| format!("init iptv schema: {e}"))?;
    Ok(())
}

/// Derive a readable source name from a URL or local path.
fn derive_name(input: &str) -> String {
    // For a URL, prefer `host/path`; for a file, the file stem.
    if let Some(rest) = input
        .strip_prefix("https://")
        .or_else(|| input.strip_prefix("http://"))
    {
        let host = rest.split('/').next().unwrap_or(rest);
        // iptv-org country playlists read better as "<code> (iptv-org)".
        if host.contains("iptv-org.github.io") {
            if let Some(file) = rest.rsplit('/').next() {
                let stem = file.trim_end_matches(".m3u8").trim_end_matches(".m3u");
                if stem != "index" && !stem.is_empty() {
                    return format!("iptv-org · {stem}");
                }
            }
            return "iptv-org (all)".to_string();
        }
        let tail = rest.rsplit('/').next().unwrap_or("");
        let tail = tail.trim_end_matches(".m3u8").trim_end_matches(".m3u");
        if !tail.is_empty() && tail != host {
            return format!("{host}/{tail}");
        }
        return host.to_string();
    }
    let p = PathBuf::from(input);
    p.file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| input.to_string())
}

/// Insert a parsed catalogue as a new source; returns the load result.
fn store_source(
    conn: &Connection,
    name: &str,
    url: &str,
    channels: &[ParsedChannel],
) -> Result<IptvLoadResult, String> {
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| format!("iptv tx: {e}"))?;
    tx.execute(
        "INSERT INTO iptv_sources (name, url, channel_count, created_at)
         VALUES (?1, ?2, ?3, ?4)",
        params![name, url, channels.len() as i64, now_secs()],
    )
    .map_err(|e| format!("insert iptv source: {e}"))?;
    let source_id = tx.last_insert_rowid();

    {
        let mut stmt = tx
            .prepare(
                "INSERT INTO iptv_channels
                     (source_id, position, name, url, logo, group_name, tvg_name, referer, user_agent)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )
            .map_err(|e| format!("prepare iptv channel insert: {e}"))?;
        for (i, ch) in channels.iter().enumerate() {
            stmt.execute(params![
                source_id,
                i as i64,
                ch.name,
                ch.url,
                ch.logo,
                ch.group,
                ch.tvg_name,
                ch.referer,
                ch.user_agent,
            ])
            .map_err(|e| format!("insert iptv channel {i}: {e}"))?;
        }
    }
    tx.commit().map_err(|e| format!("iptv commit: {e}"))?;

    Ok(IptvLoadResult {
        source_id,
        name: name.to_string(),
        channel_count: channels.len() as i64,
    })
}

fn channel_by_id(
    conn: &Connection,
    id: i64,
) -> Result<Option<(IptvChannel, Option<String>, Option<String>)>, String> {
    conn.query_row(
        "SELECT c.id, c.source_id, c.position, c.name, c.url, c.logo, c.group_name, c.tvg_name,
                c.referer, c.user_agent,
                EXISTS(SELECT 1 FROM iptv_favorite_channels f WHERE f.channel_id = c.id)
           FROM iptv_channels c WHERE c.id = ?1",
        params![id],
        |r| {
            Ok((
                IptvChannel {
                    id: r.get(0)?,
                    source_id: r.get(1)?,
                    position: r.get(2)?,
                    name: r.get(3)?,
                    url: r.get(4)?,
                    logo: r.get(5)?,
                    group_name: r.get(6)?,
                    tvg_name: r.get(7)?,
                    favorited: r.get::<_, i64>(10)? != 0,
                },
                r.get::<_, Option<String>>(8)?,
                r.get::<_, Option<String>>(9)?,
            ))
        },
    )
    .optional()
    .map_err(|e| format!("channel_by_id: {e}"))
}

// ---------------------------------------------------------------------------
// M3U parsing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedChannel {
    pub name: String,
    pub url: String,
    pub logo: Option<String>,
    pub group: Option<String>,
    pub tvg_name: Option<String>,
    pub referer: Option<String>,
    pub user_agent: Option<String>,
}

fn clean_opt(s: Option<String>) -> Option<String> {
    s.map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn attrs_get(attrs: &[(String, String)], keys: &[&str]) -> Option<String> {
    // Iterate the requested keys in PRIORITY order so e.g. `tvg-name` wins over
    // the `tvg-id` fallback regardless of which appears first in the playlist.
    for want in keys {
        for (k, v) in attrs {
            if k.eq_ignore_ascii_case(want) {
                if let Some(v) = clean_opt(Some(v.clone())) {
                    return Some(v);
                }
            }
        }
    }
    None
}

/// Parse `key="value"` pairs out of an attribute string.
fn parse_attrs(s: &str) -> Vec<(String, String)> {
    let chars: Vec<char> = s.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '=' {
            // Walk back to the key start.
            let mut kstart = i;
            while kstart > 0 {
                let c = chars[kstart - 1];
                if c.is_alphanumeric() || c == '-' || c == '_' || c == '.' {
                    kstart -= 1;
                } else {
                    break;
                }
            }
            let key: String = chars[kstart..i].iter().collect();
            let key = key.trim().to_string();
            if i + 1 < chars.len() && chars[i + 1] == '"' {
                let mut j = i + 2;
                let mut val = String::new();
                while j < chars.len() && chars[j] != '"' {
                    val.push(chars[j]);
                    j += 1;
                }
                if !key.is_empty() {
                    out.push((key, val));
                }
                i = if j < chars.len() { j + 1 } else { j };
                continue;
            }
        }
        i += 1;
    }
    out
}

/// Split an `#EXTINF:` body into (attrs, display_name). The name is everything
/// after the first comma that is not inside a quoted attribute value.
fn split_extinf(body: &str) -> (&str, &str) {
    let mut in_quotes = false;
    for (byte_idx, c) in body.char_indices() {
        if c == '"' {
            in_quotes = !in_quotes;
        } else if c == ',' && !in_quotes {
            return (&body[..byte_idx], body[byte_idx + 1..].trim());
        }
    }
    (body, "")
}

/// Parse `User-Agent=…&Referer=…` (from `#KODIPROP` stream_headers).
fn parse_header_kv(v: &str) -> (Option<String>, Option<String>) {
    let mut ua = None;
    let mut rf = None;
    for part in v.split('&') {
        let part = part.trim();
        let lower = part.to_ascii_lowercase();
        if let Some(_x) = lower.strip_prefix("user-agent=") {
            if let Some((_, val)) = part.split_once('=') {
                ua = clean_opt(Some(val.to_string()));
            }
        } else if lower.strip_prefix("referer=").is_some() {
            if let Some((_, val)) = part.split_once('=') {
                rf = clean_opt(Some(val.to_string()));
            }
        } else if lower.strip_prefix("referrer=").is_some() {
            if let Some((_, val)) = part.split_once('=') {
                rf = clean_opt(Some(val.to_string()));
            }
        }
    }
    (ua, rf)
}

/// Parse an M3U/M3U8 document into channels. Handles `#EXTM3U` extended
/// playlists and plain one-URL-per-line lists. Blank lines, a leading UTF-8
/// BOM and unknown directives are ignored; CRLF is handled by `lines()`.
pub fn parse_m3u(text: &str) -> Vec<ParsedChannel> {
    let mut out: Vec<ParsedChannel> = Vec::new();
    let mut name: Option<String> = None;
    let mut logo: Option<String> = None;
    let mut group: Option<String> = None;
    let mut tvg_name: Option<String> = None;
    let mut referer: Option<String> = None;
    let mut user_agent: Option<String> = None;

    let reset = |name: &mut Option<String>,
                 logo: &mut Option<String>,
                 group: &mut Option<String>,
                 tvg_name: &mut Option<String>,
                 referer: &mut Option<String>,
                 user_agent: &mut Option<String>| {
        *name = None;
        *logo = None;
        *group = None;
        *tvg_name = None;
        *referer = None;
        *user_agent = None;
    };

    for raw in text.lines() {
        let line = raw.trim().trim_start_matches('\u{feff}');
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXTINF") {
            let body = rest.strip_prefix(':').unwrap_or(rest);
            let (attr_str, display) = split_extinf(body);
            let attrs = parse_attrs(attr_str);
            logo = attrs_get(&attrs, &["tvg-logo", "logo", "tvg-logo-small"]);
            group = attrs_get(&attrs, &["group-title", "group"]);
            tvg_name = attrs_get(&attrs, &["tvg-name", "tvg-id"]);
            name = clean_opt(Some(display.to_string())).or_else(|| tvg_name.clone());
        } else if let Some(v) = line.strip_prefix("#EXTVLCOPT:") {
            let v = v.trim();
            let lower = v.to_ascii_lowercase();
            if lower.starts_with("http-referrer=") || lower.starts_with("http-referer=") {
                if let Some((_, val)) = v.split_once('=') {
                    referer = clean_opt(Some(sanitize_header_value(val)));
                }
            } else if lower.starts_with("http-user-agent=") {
                if let Some((_, val)) = v.split_once('=') {
                    user_agent = clean_opt(Some(sanitize_header_value(val)));
                }
            }
        } else if let Some(v) = line.strip_prefix("#KODIPROP:") {
            let v = v.trim();
            if let Some((_k, val)) = v.split_once('=') {
                if val.to_ascii_lowercase().contains("user-agent=")
                    || val.to_ascii_lowercase().contains("referer")
                {
                    let (ua, rf) = parse_header_kv(val);
                    if let Some(ua) = ua {
                        user_agent = clean_opt(Some(sanitize_header_value(&ua)));
                    }
                    if let Some(rf) = rf {
                        referer = clean_opt(Some(sanitize_header_value(&rf)));
                    }
                }
            }
        } else if line.starts_with('#') {
            // Unknown directive — ignore.
        } else {
            // A stream URL.
            let url = line.to_string();
            let display = name
                .clone()
                .or_else(|| tvg_name.clone())
                .unwrap_or_else(|| url.clone());
            out.push(ParsedChannel {
                name: display,
                url,
                logo: logo.clone(),
                group: group.clone(),
                tvg_name: tvg_name.clone(),
                referer: referer.clone(),
                user_agent: user_agent.clone(),
            });
            reset(
                &mut name,
                &mut logo,
                &mut group,
                &mut tvg_name,
                &mut referer,
                &mut user_agent,
            );
        }
    }
    out
}

// ---------------------------------------------------------------------------
// HTTP fetch
// ---------------------------------------------------------------------------

/// Blocking GET of an M3U document with a hard timeout and honest errors.
fn fetch_text(url: &str) -> Result<String, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(60))
        .user_agent("MediaHub/0.1 (+https://github.com)")
        .build()
        .map_err(|e| format!("http client: {e}"))?;
    let resp = client
        .get(url)
        .send()
        .map_err(|e| format!("fetch {url}: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("fetch {url}: HTTP {}", resp.status()));
    }
    resp.text().map_err(|e| format!("read {url}: {e}"))
}

/// Strip CR/LF and commas from a header value mined from an untrusted playlist
/// before it reaches mpv. mpv splits `http-header-fields` on commas, so a comma
/// injects an extra header and a CR/LF can attempt header injection into CDN
/// requests; removing them keeps the value inert.
fn sanitize_header_value(v: &str) -> String {
    v.trim().replace(['\r', '\n', ','], "")
}

/// Build the mpv `http-header-fields` value (`"Header: value,Header2: value2"`)
/// from a channel's stored Referer / User-Agent. Values are re-sanitised (the
/// single choke point): DB rows written before the parse-time guard, or a
/// hand-edited db, must never reach mpv with a comma/CR/LF that could inject
/// or corrupt the header list. An empty result clears any leftover headers.
pub fn header_fields(referer: Option<&str>, user_agent: Option<&str>) -> String {
    let mut headers: Vec<String> = Vec::new();
    if let Some(ua) = user_agent.filter(|s| !s.is_empty()) {
        headers.push(format!("User-Agent: {}", sanitize_header_value(ua)));
    }
    if let Some(rf) = referer.filter(|s| !s.is_empty()) {
        headers.push(format!("Referer: {}", sanitize_header_value(rf)));
    }
    headers.join(",")
}

// ---------------------------------------------------------------------------
// Source loading / listing
// ---------------------------------------------------------------------------

/// Download and load an M3U/M3U8 playlist from a URL. `name` is optional; a
/// readable label is derived from the URL when omitted. Blocking — call from a
/// worker thread. (Reference `iptv_load_url`.)
///
/// **Ungated — writes nothing.** The INSERT into hub.db requires the write
/// gate; use [`iptv_load_url_gated`].
pub fn iptv_load_url(
    _conn: &Connection,
    _url: &str,
    _name: Option<String>,
) -> Result<IptvLoadResult, String> {
    Err(WRITE_GATE_MSG.to_string())
}

/// Gated [`iptv_load_url`] — the only door that may INSERT a source + channels
/// into hub.db. Checks [`writes::WriteGate`], backs hub.db up once per session
/// and sets a busy timeout before writing. Blocking — call from a worker thread.
pub fn iptv_load_url_gated(
    conn: &Connection,
    gate: &WriteGate,
    url: &str,
    name: Option<String>,
) -> Result<IptvLoadResult, String> {
    gate_and_backup(conn, gate)?;
    let url = url.trim().to_string();
    if url.is_empty() {
        return Err("url is empty".into());
    }
    let text = fetch_text(&url)?;
    let channels = parse_m3u(&text);
    if channels.is_empty() {
        return Err(format!("no channels parsed from {url}"));
    }
    let label = clean_opt(name).unwrap_or_else(|| derive_name(&url));
    store_source(conn, &label, &url, &channels)
}

/// Load an M3U/M3U8 playlist from a local file path. (Reference
/// `iptv_load_file`.)
///
/// **Ungated — writes nothing.** The INSERT into hub.db requires the write
/// gate; use [`iptv_load_file_gated`].
pub fn iptv_load_file(
    _conn: &Connection,
    _path: &str,
    _name: Option<String>,
) -> Result<IptvLoadResult, String> {
    Err(WRITE_GATE_MSG.to_string())
}

/// Gated [`iptv_load_file`] — the only door that may INSERT a source + channels
/// from a local playlist into hub.db. Checks the write gate, backs hub.db up
/// once per session and sets a busy timeout before writing.
pub fn iptv_load_file_gated(
    conn: &Connection,
    gate: &WriteGate,
    path: &str,
    name: Option<String>,
) -> Result<IptvLoadResult, String> {
    gate_and_backup(conn, gate)?;
    let path = path.trim().to_string();
    if path.is_empty() {
        return Err("path is empty".into());
    }
    let text = std::fs::read_to_string(&path).map_err(|e| format!("read {path}: {e}"))?;
    let channels = parse_m3u(&text);
    if channels.is_empty() {
        return Err(format!("no channels parsed from {path}"));
    }
    let label = clean_opt(name).unwrap_or_else(|| derive_name(&path));
    store_source(conn, &label, &path, &channels)
}

/// List all loaded IPTV sources, newest first.
pub fn iptv_sources(conn: &Connection) -> Result<Vec<IptvSource>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, name, url, channel_count, created_at
               FROM iptv_sources
              ORDER BY created_at DESC, id DESC",
        )
        .map_err(|e| format!("iptv_sources prepare: {e}"))?;
    let rows = stmt
        .query_map([], |r| {
            Ok(IptvSource {
                id: r.get(0)?,
                name: r.get(1)?,
                url: r.get(2)?,
                channel_count: r.get(3)?,
                created_at: r.get(4)?,
            })
        })
        .map_err(|e| format!("iptv_sources query: {e}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("iptv_sources rows: {e}"))
}

/// List distinct channel groups (with counts) for a source (or all sources).
pub fn iptv_groups(conn: &Connection, source_id: Option<i64>) -> Result<Vec<IptvGroup>, String> {
    let (where_sql, vals): (String, Vec<i64>) = match source_id {
        Some(id) => ("WHERE source_id = ?1".to_string(), vec![id]),
        None => (String::new(), vec![]),
    };
    let sql = format!(
        "SELECT COALESCE(NULLIF(group_name, ''), '(no group)') AS g, COUNT(*),
                EXISTS(SELECT 1 FROM iptv_favorite_groups f
                        WHERE f.source_id = iptv_channels.source_id
                          AND f.group_name = COALESCE(NULLIF(iptv_channels.group_name, ''), '(no group)'))
           FROM iptv_channels
           {where_sql}
          GROUP BY g
          ORDER BY g COLLATE NOCASE ASC"
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| format!("iptv_groups prepare: {e}"))?;
    let rows = stmt
        .query_map(params_from_iter(vals.iter()), |r| {
            Ok(IptvGroup {
                name: r.get(0)?,
                count: r.get(1)?,
                favorited: r.get::<_, i64>(2)? != 0,
            })
        })
        .map_err(|e| format!("iptv_groups query: {e}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("iptv_groups rows: {e}"))
}

/// List channels (paged), optionally filtered by source, group and a name/URL/
/// group search substring. Order matches the reference exactly — group, then
/// `position`, then `id`; favourites are NOT floated to the top here (the
/// Favorites view is a separate query, [`iptv_fav_channels`]).
pub fn iptv_list_channels(
    conn: &Connection,
    source_id: Option<i64>,
    group: Option<String>,
    search: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
) -> Result<IptvChannelPage, String> {
    let limit = limit.unwrap_or(200).clamp(1, 5000);
    let offset = offset.unwrap_or(0).max(0);

    let mut clauses: Vec<String> = Vec::new();
    let mut vals: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();

    if let Some(sid) = source_id {
        clauses.push(format!("source_id = ?{}", vals.len() + 1));
        vals.push(Box::new(sid));
    }
    if let Some(g) = group
        .as_ref()
        .map(|g| g.trim().to_string())
        .filter(|g| !g.is_empty())
    {
        if g == "(no group)" {
            clauses.push("(group_name IS NULL OR group_name = '')".to_string());
        } else {
            clauses.push(format!("group_name = ?{}", vals.len() + 1));
            vals.push(Box::new(g));
        }
    }
    if let Some(s) = search
        .as_ref()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        clauses.push(format!(
            "(name LIKE ?{0} OR url LIKE ?{0} OR COALESCE(group_name,'') LIKE ?{0})",
            vals.len() + 1
        ));
        vals.push(Box::new(format!("%{s}%")));
    }
    let where_sql = if clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", clauses.join(" AND "))
    };

    // Total count.
    let count_sql = format!("SELECT COUNT(*) FROM iptv_channels {where_sql}");
    let total: i64 = conn
        .query_row(
            &count_sql,
            params_from_iter(vals.iter().map(|b| b.as_ref())),
            |r| r.get(0),
        )
        .map_err(|e| format!("iptv_list_channels count: {e}"))?;

    // Page.
    let page_sql = format!(
        "SELECT id, source_id, position, name, url, logo, group_name, tvg_name,
                EXISTS(SELECT 1 FROM iptv_favorite_channels fc WHERE fc.channel_id = iptv_channels.id)
           FROM iptv_channels
           {where_sql}
          ORDER BY COALESCE(NULLIF(group_name,''),''), position ASC, id ASC
          LIMIT {limit} OFFSET {offset}"
    );
    let mut stmt = conn
        .prepare(&page_sql)
        .map_err(|e| format!("iptv_list_channels prepare: {e}"))?;
    let rows = stmt
        .query_map(params_from_iter(vals.iter().map(|b| b.as_ref())), |r| {
            Ok(IptvChannel {
                id: r.get(0)?,
                source_id: r.get(1)?,
                position: r.get(2)?,
                name: r.get(3)?,
                url: r.get(4)?,
                logo: r.get(5)?,
                group_name: r.get(6)?,
                tvg_name: r.get(7)?,
                favorited: r.get::<_, i64>(8)? != 0,
            })
        })
        .map_err(|e| format!("iptv_list_channels query: {e}"))?;
    let items = rows
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("iptv_list_channels rows: {e}"))?;

    Ok(IptvChannelPage {
        total,
        offset,
        limit,
        items,
    })
}

/// Resolve a channel to what the player needs: the stream URL plus any
/// per-channel `Referer`/`User-Agent`. The caller loads [`IptvPlayResult::play_url`]
/// and hands [`IptvPlayResult::header_fields`] to mpv's `http-header-fields`.
/// (`channel_id` is a channel primary key.) Reference `iptv_play`, minus the
/// mpv hand-off, which lives in the app shell.
pub fn iptv_play(conn: &Connection, channel_id: i64) -> Result<IptvPlayResult, String> {
    let (ch, referer, user_agent) = channel_by_id(conn, channel_id)?
        .ok_or_else(|| format!("channel {channel_id} not found"))?;
    Ok(IptvPlayResult {
        channel_id: ch.id,
        name: ch.name,
        play_url: ch.url,
        referer,
        user_agent,
    })
}

/// Remove a source and all its channels.
///
/// **Ungated — writes nothing.** Use [`iptv_remove_source_gated`].
pub fn iptv_remove_source(_conn: &Connection, _source_id: i64) -> Result<(), String> {
    Err(WRITE_GATE_MSG.to_string())
}

/// Gated [`iptv_remove_source`] — the only door that may DELETE from hub.db.
pub fn iptv_remove_source_gated(
    conn: &Connection,
    gate: &WriteGate,
    source_id: i64,
) -> Result<(), String> {
    gate_and_backup(conn, gate)?;
    iptv_remove_source_inner(conn, source_id)
}

fn iptv_remove_source_inner(conn: &Connection, source_id: i64) -> Result<(), String> {
    // Explicit delete keeps this correct even if FK enforcement is off.
    conn.execute(
        "DELETE FROM iptv_channels WHERE source_id = ?1",
        params![source_id],
    )
    .map_err(|e| format!("delete iptv channels: {e}"))?;
    // `iptv_favorite_groups` has no FK to `iptv_sources`, so starred groups must
    // be removed explicitly or they linger as zero-count rows in the Favorites
    // view after the source is gone.
    conn.execute(
        "DELETE FROM iptv_favorite_groups WHERE source_id = ?1",
        params![source_id],
    )
    .map_err(|e| format!("delete iptv favorite groups: {e}"))?;
    conn.execute("DELETE FROM iptv_sources WHERE id = ?1", params![source_id])
        .map_err(|e| format!("delete iptv source: {e}"))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Favourites (starred channels + groups)
// ---------------------------------------------------------------------------

/// Toggle a channel's starred state. Returns the state after the toggle.
/// Errors if the channel id does not exist.
fn toggle_fav_channel_conn(conn: &Connection, channel_id: i64) -> Result<bool, String> {
    let exists: Option<i64> = conn
        .query_row(
            "SELECT id FROM iptv_channels WHERE id = ?1",
            params![channel_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| format!("fav channel lookup: {e}"))?;
    if exists.is_none() {
        return Err(format!("channel {channel_id} not found"));
    }
    let removed = conn
        .execute(
            "DELETE FROM iptv_favorite_channels WHERE channel_id = ?1",
            params![channel_id],
        )
        .map_err(|e| format!("unstar channel: {e}"))?;
    if removed > 0 {
        return Ok(false);
    }
    conn.execute(
        "INSERT INTO iptv_favorite_channels (channel_id, added_at) VALUES (?1, ?2)",
        params![channel_id, now_secs()],
    )
    .map_err(|e| format!("star channel: {e}"))?;
    Ok(true)
}

/// Toggle a group's starred state for a source. Returns the state after the
/// toggle.
fn toggle_fav_group_conn(conn: &Connection, source_id: i64, group: &str) -> Result<bool, String> {
    let group = group.trim();
    if group.is_empty() {
        return Err("group name is empty".into());
    }
    let removed = conn
        .execute(
            "DELETE FROM iptv_favorite_groups WHERE source_id = ?1 AND group_name = ?2",
            params![source_id, group],
        )
        .map_err(|e| format!("unstar group: {e}"))?;
    if removed > 0 {
        return Ok(false);
    }
    conn.execute(
        "INSERT OR IGNORE INTO iptv_favorite_groups (source_id, group_name, added_at)
         VALUES (?1, ?2, ?3)",
        params![source_id, group, now_secs()],
    )
    .map_err(|e| format!("star group: {e}"))?;
    Ok(true)
}

/// All starred groups across every source, newest first, with live counts.
fn list_fav_groups_conn(conn: &Connection) -> Result<Vec<IptvFavGroup>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT f.source_id, s.name, f.group_name,
                    (SELECT COUNT(*) FROM iptv_channels c
                      WHERE c.source_id = f.source_id
                        AND COALESCE(NULLIF(c.group_name, ''), '(no group)') = f.group_name)
               FROM iptv_favorite_groups f
               JOIN iptv_sources s ON s.id = f.source_id
              ORDER BY s.name COLLATE NOCASE, f.group_name COLLATE NOCASE",
        )
        .map_err(|e| format!("list_fav_groups prepare: {e}"))?;
    let rows = stmt
        .query_map([], |r| {
            Ok(IptvFavGroup {
                source_id: r.get(0)?,
                source_name: r.get(1)?,
                name: r.get(2)?,
                count: r.get(3)?,
            })
        })
        .map_err(|e| format!("list_fav_groups query: {e}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("list_fav_groups rows: {e}"))
}

/// All starred channels (across sources), optionally filtered by source and a
/// name/URL/group substring, paged.
fn list_fav_channels_conn(
    conn: &Connection,
    source_id: Option<i64>,
    search: Option<String>,
    limit: i64,
    offset: i64,
) -> Result<IptvChannelPage, String> {
    let limit = limit.clamp(1, 5000);
    let offset = offset.max(0);
    let mut clauses: Vec<String> = Vec::new();
    let mut vals: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
    if let Some(sid) = source_id {
        clauses.push(format!("c.source_id = ?{}", vals.len() + 1));
        vals.push(Box::new(sid));
    }
    if let Some(s) = search
        .as_ref()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        clauses.push(format!(
            "(c.name LIKE ?{0} OR c.url LIKE ?{0} OR COALESCE(c.group_name,'') LIKE ?{0})",
            vals.len() + 1
        ));
        vals.push(Box::new(format!("%{s}%")));
    }
    let where_extra = if clauses.is_empty() {
        String::new()
    } else {
        format!(" AND {}", clauses.join(" AND "))
    };

    let count_sql = format!(
        "SELECT COUNT(*) FROM iptv_channels c
           JOIN iptv_favorite_channels f ON f.channel_id = c.id
          WHERE 1=1 {where_extra}"
    );
    let total: i64 = conn
        .query_row(
            &count_sql,
            params_from_iter(vals.iter().map(|b| b.as_ref())),
            |r| r.get(0),
        )
        .map_err(|e| format!("list_fav_channels count: {e}"))?;

    let page_sql = format!(
        "SELECT c.id, c.source_id, c.position, c.name, c.url, c.logo, c.group_name, c.tvg_name
           FROM iptv_channels c
           JOIN iptv_favorite_channels f ON f.channel_id = c.id
          WHERE 1=1 {where_extra}
          ORDER BY f.added_at DESC, c.id ASC
          LIMIT {limit} OFFSET {offset}"
    );
    let mut stmt = conn
        .prepare(&page_sql)
        .map_err(|e| format!("list_fav_channels prepare: {e}"))?;
    let rows = stmt
        .query_map(params_from_iter(vals.iter().map(|b| b.as_ref())), |r| {
            Ok(IptvChannel {
                id: r.get(0)?,
                source_id: r.get(1)?,
                position: r.get(2)?,
                name: r.get(3)?,
                url: r.get(4)?,
                logo: r.get(5)?,
                group_name: r.get(6)?,
                tvg_name: r.get(7)?,
                favorited: true,
            })
        })
        .map_err(|e| format!("list_fav_channels query: {e}"))?;
    let items = rows
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("list_fav_channels rows: {e}"))?;
    Ok(IptvChannelPage {
        total,
        offset,
        limit,
        items,
    })
}

/// Star / unstar a channel.
///
/// **Ungated — writes nothing.** Use [`iptv_toggle_fav_channel_gated`].
pub fn iptv_toggle_fav_channel(
    _conn: &Connection,
    _channel_id: i64,
) -> Result<IptvFavToggle, String> {
    Err(WRITE_GATE_MSG.to_string())
}

/// Gated [`iptv_toggle_fav_channel`].
pub fn iptv_toggle_fav_channel_gated(
    conn: &Connection,
    gate: &WriteGate,
    channel_id: i64,
) -> Result<IptvFavToggle, String> {
    gate_and_backup(conn, gate)?;
    Ok(IptvFavToggle {
        favorited: toggle_fav_channel_conn(conn, channel_id)?,
    })
}

/// Star / unstar a group for a source.
///
/// **Ungated — writes nothing.** Use [`iptv_toggle_fav_group_gated`].
pub fn iptv_toggle_fav_group(
    _conn: &Connection,
    _source_id: i64,
    _group: &str,
) -> Result<IptvFavToggle, String> {
    Err(WRITE_GATE_MSG.to_string())
}

/// Gated [`iptv_toggle_fav_group`].
pub fn iptv_toggle_fav_group_gated(
    conn: &Connection,
    gate: &WriteGate,
    source_id: i64,
    group: &str,
) -> Result<IptvFavToggle, String> {
    gate_and_backup(conn, gate)?;
    Ok(IptvFavToggle {
        favorited: toggle_fav_group_conn(conn, source_id, group)?,
    })
}

/// List every starred group (all sources), for the Favorites view.
pub fn iptv_fav_groups(conn: &Connection) -> Result<Vec<IptvFavGroup>, String> {
    list_fav_groups_conn(conn)
}

/// List starred channels (all sources), optionally filtered by source/search.
pub fn iptv_fav_channels(
    conn: &Connection,
    source_id: Option<i64>,
    search: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
) -> Result<IptvChannelPage, String> {
    list_fav_channels_conn(
        conn,
        source_id,
        search,
        limit.unwrap_or(200),
        offset.unwrap_or(0),
    )
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_extinf_with_attrs() {
        let text = "#EXTM3U\n\
            #EXTINF:-1 tvg-id=\"CNN.us\" tvg-logo=\"http://logo/cnn.png\" tvg-name=\"CNN\" group-title=\"News\",CNN International\n\
            http://stream/cnn.m3u8\n\
            #EXTINF:-1,Plain Channel\n\
            http://stream/plain.ts\n";
        let chans = parse_m3u(text);
        assert_eq!(chans.len(), 2);
        assert_eq!(chans[0].name, "CNN International");
        assert_eq!(chans[0].url, "http://stream/cnn.m3u8");
        assert_eq!(chans[0].logo.as_deref(), Some("http://logo/cnn.png"));
        assert_eq!(chans[0].group.as_deref(), Some("News"));
        assert_eq!(chans[0].tvg_name.as_deref(), Some("CNN"));
        assert_eq!(chans[1].name, "Plain Channel");
        assert_eq!(chans[1].group, None);
    }

    #[test]
    fn parses_plain_url_list() {
        let text = "http://a/1\nhttp://b/2\n\nhttp://c/3\n";
        let chans = parse_m3u(text);
        assert_eq!(chans.len(), 3);
        assert_eq!(chans[1].name, "http://b/2");
    }

    #[test]
    fn parses_vlcopt_and_kodiprop_headers() {
        let text = "#EXTM3U\n\
            #EXTINF:-1 group-title=\"A\",Chan A\n\
            #EXTVLCOPT:http-referrer=http://ref.example/\n\
            #EXTVLCOPT:http-user-agent=CustomUA/9\n\
            http://s/a\n\
            #EXTINF:-1,Chan B\n\
            #KODIPROP:inputstream.adaptive.stream_headers=Referer=http://kodi.example/&User-Agent=KodiUA\n\
            http://s/b\n";
        let chans = parse_m3u(text);
        assert_eq!(chans.len(), 2);
        assert_eq!(chans[0].referer.as_deref(), Some("http://ref.example/"));
        assert_eq!(chans[0].user_agent.as_deref(), Some("CustomUA/9"));
        assert_eq!(chans[1].referer.as_deref(), Some("http://kodi.example/"));
        assert_eq!(chans[1].user_agent.as_deref(), Some("KodiUA"));
    }

    #[test]
    fn name_with_comma_after_attrs() {
        let text = "#EXTM3U\n#EXTINF:-1 tvg-logo=\"x\",News, Sports & More\nhttp://s/x\n";
        let chans = parse_m3u(text);
        assert_eq!(chans[0].name, "News, Sports & More");
        assert_eq!(chans[0].logo.as_deref(), Some("x"));
    }

    /// CRLF line endings and a leading UTF-8 BOM (both common in real
    /// playlists) must not corrupt the first channel or the name.
    #[test]
    fn tolerates_crlf_and_leading_bom() {
        let text = "\u{feff}#EXTM3U\r\n\
            #EXTINF:-1 tvg-id=\"B\" group-title=\"G\",Bom Chan\r\n\
            http://s/bom\r\n";
        let chans = parse_m3u(text);
        assert_eq!(chans.len(), 1);
        assert_eq!(chans[0].name, "Bom Chan");
        assert_eq!(chans[0].url, "http://s/bom");
        assert_eq!(chans[0].group.as_deref(), Some("G"));
        assert_eq!(chans[0].tvg_name.as_deref(), Some("B"));
    }

    #[test]
    fn derive_name_variants() {
        assert_eq!(
            derive_name("https://iptv-org.github.io/iptv/index.m3u"),
            "iptv-org (all)"
        );
        assert_eq!(
            derive_name("https://iptv-org.github.io/iptv/countries/us.m3u"),
            "iptv-org · us"
        );
        assert_eq!(derive_name("C:/x/my list.m3u"), "my list");
    }

    /// The player header list is built from the resolved Referer/User-Agent and
    /// is sanitised so a stray comma/CR/LF can never inject an extra header.
    #[test]
    fn header_fields_builds_and_sanitises() {
        assert_eq!(
            header_fields(Some("http://ref/"), Some("UA/1")),
            "User-Agent: UA/1,Referer: http://ref/"
        );
        // Empty/absent values contribute nothing; empty result clears headers.
        assert_eq!(header_fields(None, None), "");
        assert_eq!(header_fields(Some(""), Some("")), "");
        assert_eq!(header_fields(Some("r"), None), "Referer: r");
        // A comma cannot smuggle a second header; CR/LF are stripped.
        assert_eq!(
            header_fields(Some("a\r\n,b"), None),
            "Referer: ab"
        );
    }

    fn sample_channels() -> Vec<ParsedChannel> {
        vec![
            ParsedChannel {
                name: "News One".into(),
                url: "http://s/1".into(),
                logo: Some("http://logo/1.png".into()),
                group: Some("News".into()),
                tvg_name: None,
                referer: None,
                user_agent: None,
            },
            ParsedChannel {
                name: "News Two".into(),
                url: "http://s/2".into(),
                logo: None,
                group: Some("News".into()),
                tvg_name: None,
                referer: None,
                user_agent: None,
            },
            ParsedChannel {
                name: "Sports One".into(),
                url: "http://s/3".into(),
                logo: None,
                group: Some("Sports".into()),
                tvg_name: None,
                referer: None,
                user_agent: None,
            },
        ]
    }

    /// Star a group + a channel, then verify both survive a fresh connection to
    /// the same file (i.e. an app restart) and that the favourited channel still
    /// resolves to its stream URL for playback.
    #[test]
    fn favorites_toggle_and_persist_across_reopen() {
        let path = std::env::temp_dir().join(format!(
            "gh_iptv_fav_test_{}.db",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let src_id: i64;
        {
            let conn = Connection::open(&path).unwrap();
            init(&conn).unwrap();
            let res = store_source(&conn, "Test src", "http://x/list.m3u", &sample_channels())
                .unwrap();
            src_id = res.source_id;

            let ch1: i64 = conn
                .query_row(
                    "SELECT id FROM iptv_channels WHERE name = 'News One'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(toggle_fav_channel_conn(&conn, ch1).unwrap());
            assert!(toggle_fav_group_conn(&conn, src_id, "News").unwrap());
            // Toggling again un-stars, and a third time re-stars (idempotent path).
            assert!(!toggle_fav_group_conn(&conn, src_id, "News").unwrap());
            assert!(toggle_fav_group_conn(&conn, src_id, "News").unwrap());
            // Starring a non-existent channel is an honest error, not a panic.
            assert!(toggle_fav_channel_conn(&conn, 999_999).is_err());
        }

        // "Restart": a brand-new connection to the same on-disk file.
        {
            let conn = Connection::open(&path).unwrap();
            init(&conn).unwrap();

            let groups = list_fav_groups_conn(&conn).unwrap();
            assert_eq!(groups.len(), 1, "one starred group should persist");
            assert_eq!(groups[0].name, "News");
            assert_eq!(groups[0].count, 2);
            assert_eq!(groups[0].source_id, src_id);
            assert_eq!(groups[0].source_name, "Test src");

            let page = list_fav_channels_conn(&conn, None, None, 200, 0).unwrap();
            assert_eq!(page.total, 1, "one starred channel should persist");
            assert!(page.items[0].favorited);
            assert_eq!(page.items[0].name, "News One");

            // The play path resolves the favourited channel's stream URL.
            let (ch, _, _) = channel_by_id(&conn, page.items[0].id).unwrap().unwrap();
            assert_eq!(ch.url, "http://s/1");
            assert!(ch.favorited);

            // Search within favourites filters correctly.
            let none = list_fav_channels_conn(&conn, None, Some("zzz".into()), 200, 0).unwrap();
            assert_eq!(none.total, 0);

            // The group listing exposes the favourite flag.
            let groups = iptv_groups(&conn, Some(src_id)).unwrap();
            let flags: Vec<(String, bool)> =
                groups.iter().map(|g| (g.name.clone(), g.favorited)).collect();
            assert!(flags.contains(&("News".to_string(), true)));
            assert!(flags.contains(&("Sports".to_string(), false)));
        }
        let _ = std::fs::remove_file(&path);
    }

    /// All four load/list/play/remove paths over a single in-memory db, using an
    /// inline M3U fixture (no network, no files).
    #[test]
    fn load_list_play_and_remove_roundtrip() {
        let conn = Connection::open_in_memory().unwrap();
        init(&conn).unwrap();

        let text = "#EXTM3U\n\
            #EXTINF:-1 tvg-id=\"1\" tvg-logo=\"l1\" group-title=\"News\",One\n\
            #EXTVLCOPT:http-referrer=http://ref/\n\
            #EXTVLCOPT:http-user-agent=UA\n\
            http://s/1\n\
            #EXTINF:-1 group-title=\"Sports\",Two\n\
            http://s/2\n";
        let channels = parse_m3u(text);
        assert_eq!(channels.len(), 2);
        let res = store_source(&conn, "Inline", "file:///inline.m3u", &channels).unwrap();
        assert_eq!(res.channel_count, 2);

        let sources = iptv_sources(&conn).unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].name, "Inline");
        assert_eq!(sources[0].channel_count, 2);

        let groups = iptv_groups(&conn, Some(res.source_id)).unwrap();
        assert_eq!(
            groups
                .iter()
                .map(|g| (g.name.as_str(), g.count))
                .collect::<Vec<_>>(),
            vec![("News", 1), ("Sports", 1)]
        );

        // Group filter, search and paging.
        let news = iptv_list_channels(&conn, Some(res.source_id), Some("News".into()), None, None, None)
            .unwrap();
        assert_eq!(news.total, 1);
        assert_eq!(news.items[0].name, "One");
        let searched = iptv_list_channels(&conn, None, None, Some("two".into()), None, None).unwrap();
        assert_eq!(searched.total, 1);
        assert_eq!(searched.items[0].url, "http://s/2");
        let none = iptv_list_channels(&conn, None, None, Some("zzz".into()), None, None).unwrap();
        assert_eq!(none.total, 0);

        // Play resolves URL + headers.
        let one_id = news.items[0].id;
        let play = iptv_play(&conn, one_id).unwrap();
        assert_eq!(play.play_url, "http://s/1");
        assert_eq!(play.user_agent.as_deref(), Some("UA"));
        assert_eq!(play.referer.as_deref(), Some("http://ref/"));
        assert_eq!(play.header_fields(), "User-Agent: UA,Referer: http://ref/");
        assert!(iptv_play(&conn, 424242).is_err());

        // Remove the source: rows must be gone (gated door).
        iptv_remove_source_gated(&conn, &WriteGate::Allowed, res.source_id).unwrap();
        assert!(iptv_sources(&conn).unwrap().is_empty());
        assert_eq!(
            iptv_list_channels(&conn, None, None, None, None, None)
                .unwrap()
                .total,
            0
        );
    }

    /// The ungated write doors refuse, and the gated door backs the file up
    /// before writing (only reached with the gate open + a real file).
    #[test]
    fn ungated_writes_refuse_and_gated_door_backs_up() {
        let dir = std::env::temp_dir().join(format!(
            "gh_iptv_gate_{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("hub.db");
        let conn = Connection::open(&path).unwrap();
        init(&conn).unwrap();
        let m3u = "#EXTM3U\n#EXTINF:-1,Cha\nhttp://s/1\n";
        let list = dir.join("list.m3u");
        std::fs::write(&list, m3u).unwrap();

        // Ungated doors all refuse without touching the db.
        assert!(iptv_load_url(&conn, "http://x/list.m3u", None)
            .unwrap_err()
            .contains("write gate"));
        assert!(iptv_load_file(&conn, list.to_str().unwrap(), None)
            .unwrap_err()
            .contains("write gate"));
        assert!(iptv_remove_source(&conn, 1).unwrap_err().contains("write gate"));
        assert!(iptv_toggle_fav_channel(&conn, 1)
            .unwrap_err()
            .contains("write gate"));
        assert!(iptv_toggle_fav_group(&conn, 1, "G")
            .unwrap_err()
            .contains("write gate"));

        // Gate closed: the gated door refuses and writes nothing.
        assert!(iptv_load_file_gated(&conn, &WriteGate::Disabled, list.to_str().unwrap(), None)
            .is_err());
        assert!(iptv_sources(&conn).unwrap().is_empty());
        assert!(writes::list_backups(&path).is_empty());

        // Gate open: the gated door takes a backup and stores the source.
        let res = iptv_load_file_gated(
            &conn,
            &WriteGate::Allowed,
            list.to_str().unwrap(),
            None,
        )
        .unwrap();
        assert_eq!(res.channel_count, 1);
        assert_eq!(iptv_sources(&conn).unwrap().len(), 1);
        assert_eq!(writes::list_backups(&path).len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
