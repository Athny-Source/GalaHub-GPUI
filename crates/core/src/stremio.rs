//! Stremio addon client (tauri-free core).
//!
//! Ported from `E:/MediaHub/src-tauri/src/stremio.rs`. The Stremio addon
//! protocol is open, documented and *declarative*: an addon is an HTTP endpoint
//! answering two GETs —
//!
//! * `GET {addonBase}/manifest.json` -> `{ id, version, name, description,
//!   resources, types, catalogs, idPrefixes }`. Each `resources[]` entry is a
//!   plain string (`"stream"`) **or** an object
//!   (`{name:"stream", types:[...], idPrefixes:[...]}`).
//! * `GET {addonBase}/{resource}/{type}/{id}.json` where `resource` is one of
//!   `catalog | meta | stream | subtitles` and `type` is
//!   `movie | series | channel | tv | anime`.
//!
//! Stremio ids: a **movie** is the bare IMDb id (`tt0111161`); a **series
//! episode** is `tt<id>:<season>:<episode>`. The `stream` response is
//! `{ streams: [ ... ] }`; each stream carries EITHER a direct `url` (playable
//! as-is) OR an `infoHash` (+ optional `fileIdx`) which is a torrent and is
//! **not playable** in this app without a debrid service (not integrated). A
//! stream may also carry `name`, `title`, `behaviorHints`.
//!
//! ## Tauri-free port notes
//! * The `#[tauri::command]` wrappers are replaced by plain blocking functions.
//!   The DB is no longer opened here: settings go through [`db::settings_get`] /
//!   [`settings_set`] on a caller-supplied `&Connection`, so read-only callers
//!   stay read-only (the `subtitles` convention). The reference's private,
//!   file-backed `get_setting` / `set_setting` become the plain
//!   `settings_get(conn, key)` / `settings_set(conn, key, value)` forms.
//! * **Write gate:** writes go through the `writes` single door. The gated
//!   doors are [`settings_set_gated`], [`addons_set_gated`],
//!   [`addons_disabled_set_gated`] and [`addon_set_enabled_gated`]; each checks
//!   [`writes::WriteGate`], backs hub.db up once per session and sets a busy
//!   timeout. The ungated names refuse with [`WRITE_GATE_MSG`]. Reads
//!   ([`settings_get`], [`configured_urls`], [`enabled_urls`], [`streams`], …)
//!   are unchanged.
//! * HTTP is blocking reqwest with a shared process-wide client and a per-addon
//!   request timeout ([`ADDON_TIMEOUT_SECS`]).
//!
//! ## Not ported
//! * `stremio_torrent.rs` (torrent `infoHash` -> playable url) is NOT ported:
//!   it drives the app's torrent engine + mpv (Tauri `AppState`), which have no
//!   core equivalent yet. The pure magnet/file-selection helpers live with that
//!   engine, not here.
//! * Live network-command tests (`stremio_streams` end to end) — the pure path
//!   is exercised against a self-written localhost addon instead.
//!
//! ## Scope / legality
//! The *protocol* is legal and open. **What the owner points it at is the
//! owner's responsibility.** This module ships **empty and inert**: the setting
//! `stremio_addons` defaults to `"[]"`, so no addon is contacted until the owner
//! explicitly adds one by URL; no specific addon URL is bundled, preconfigured
//! or recommended. Strictly opt-in.
//!
//! ## Honesty rules (enforced by construction)
//! * [`StremioAddon::ok`] is `false` for a bad/unreachable addon, with the
//!   **real** `error` (HTTP status or transport error text) — never a silent
//!   drop, never an invented "OK".
//! * [`StremioStream::playable`] is `url.is_some()` ONLY. A hash-only torrent
//!   stream is `playable:false` with the note [`NOTE_TORRENT`]. A URL is never
//!   fabricated for a hash-only stream.
//! * An addon answering successfully but offering **no** streams yields an
//!   explicit [`NOTE_NO_STREAMS`] note — no fabricated entries.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::db;
use crate::writes::{self, WriteGate};

/// Honest refusal returned by the ungated Stremio write doors.
pub const WRITE_GATE_MSG: &str =
    "stremio writes require the write gate (use settings_set_gated / \
     addons_set_gated / addons_disabled_set_gated / addon_set_enabled_gated)";

/// The single Stremio write door: refuse when the gate is closed, otherwise set
/// a 5 s busy timeout and (for a file-backed connection) take the backup the
/// `writes` module guarantees before the first mutation.
fn gate_and_backup(conn: &Connection, gate: &WriteGate) -> Result<(), String> {
    if !gate.is_allowed() {
        return Err(WRITE_GATE_MSG.to_string());
    }
    let _ = conn.busy_timeout(Duration::from_secs(5));
    if let Some(p) = conn.path().filter(|p| !p.is_empty()) {
        writes::backup_db(Path::new(p), writes::now_unix())
            .map_err(|e| format!("stremio backup: {e}"))?;
    }
    Ok(())
}

/// hub.db `settings` key holding a JSON array of addon base URLs.
pub const SETTING_ADDONS: &str = "stremio_addons";
/// Ships empty so the feature is inert until the owner opts in.
pub const DEFAULT_ADDONS: &str = "[]";

/// hub.db `settings` key holding a JSON array of *disabled* (configured) addon
/// base URLs. Kept separate from [`SETTING_ADDONS`] so that key stays unchanged.
pub const SETTING_DISABLED: &str = "stremio_addons_disabled";
/// Ships empty — every configured addon is enabled by default.
pub const DEFAULT_DISABLED: &str = "[]";

/// The hub.db `settings` key holding the TMDB API key (read for IMDb resolution).
pub const SETTING_TMDB_KEY: &str = "tmdb_api_key";

/// Per-addon request timeout (manifest AND stream fetch), in seconds. Every
/// addon request carries this as its own request timeout so one slow addon
/// cannot stall the others.
pub const ADDON_TIMEOUT_SECS: u64 = 6;

/// Manifests change rarely; cache them briefly (15 min).
pub const MANIFEST_TTL_SECS: i64 = 900;

/// Hard cap on the manifest cache entry count (oldest evicted first).
const MANIFEST_CACHE_MAX: usize = 64;

/// The exact honest note attached to a hash-only (torrent) stream.
pub const NOTE_TORRENT: &str = "torrent stream — needs a debrid service (not integrated)";

/// The honest note attached to an addon that answered successfully but whose
/// `streams` array was empty. An explicit empty state, never a fabricated entry.
pub const NOTE_NO_STREAMS: &str = "no streams returned by this addon";

const TMDB_BASE: &str = "https://api.themoviedb.org/3";

// ---------------------------------------------------------------------------
// Public data types
// ---------------------------------------------------------------------------

/// One configured addon, resolved to its manifest (or a real error).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StremioAddon {
    /// The addon base URL, as configured (trailing slash stripped).
    pub url: String,
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    /// Resource names — both the string and object manifest forms normalize to
    /// this list (the object form's `name`).
    pub resources: Vec<String>,
    pub types: Vec<String>,
    /// `true` only when the manifest was fetched and parsed successfully.
    pub ok: bool,
    /// Empty on success; a real error string otherwise.
    pub error: String,
    /// `false` when the owner has switched this addon OFF (present in
    /// `stremio_addons_disabled`). A disabled addon is skipped by [`streams`]
    /// but still shown (with its manifest) in the UI.
    pub enabled: bool,
}

/// One playable (or honestly-not-playable) stream offered by an addon.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StremioStream {
    /// The addon's display name this stream came from.
    pub addon: String,
    pub name: String,
    pub title: String,
    /// `Some` ONLY for a direct HTTP(S) URL.
    pub url: Option<String>,
    /// `Some` for a torrent (`infoHash`) stream.
    pub info_hash: Option<String>,
    /// **`url.is_some()`** — a direct HTTP(S) URL only. Never `true` for a
    /// hash-only torrent stream.
    pub playable: bool,
    /// An honest human note (e.g. why a stream is not playable, a transport
    /// error, or an explicit empty-state explanation).
    pub note: String,
}

// ---------------------------------------------------------------------------
// Pure helpers (unit-tested)
// ---------------------------------------------------------------------------

/// An addon URL is valid when it is `http`/`https` with a non-empty host.
/// (Deliberately hand-rolled — no `url` crate dependency, and it rejects any
/// non-http(s) scheme such as `javascript:`.)
pub fn is_valid_addon_url(url: &str) -> bool {
    let u = url.trim();
    let rest = if let Some(r) = u.strip_prefix("https://") {
        r
    } else if let Some(r) = u.strip_prefix("http://") {
        r
    } else {
        return false;
    };
    // host = everything up to the first path/query/fragment delimiter
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    !host.is_empty() && !host.chars().any(|c| c.is_whitespace())
}

/// Normalize an addon base: trimmed, no trailing slash.
pub fn normalize_base(url: &str) -> String {
    url.trim().trim_end_matches('/').to_string()
}

/// True when a Stremio / TMDB media type denotes a series.
pub fn is_series_type(media_type: &str) -> bool {
    matches!(
        media_type.trim().to_ascii_lowercase().as_str(),
        "series" | "tv" | "show"
    )
}

/// The Stremio resource `type` segment for a TMDB media type: `series` or
/// `movie`.
pub fn stremio_type(media_type: &str) -> &'static str {
    if is_series_type(media_type) {
        "series"
    } else {
        "movie"
    }
}

/// Build the Stremio id: a MOVIE is the bare IMDb id; a SERIES episode is
/// `imdb:season:episode` (season/episode default to 1 when absent).
pub fn build_stremio_id(
    imdb_id: &str,
    media_type: &str,
    season: Option<u32>,
    episode: Option<u32>,
) -> String {
    if is_series_type(media_type) {
        let s = season.unwrap_or(1);
        let e = episode.unwrap_or(1);
        format!("{}:{}:{}", imdb_id, s, e)
    } else {
        imdb_id.to_string()
    }
}

/// Parse a manifest JSON body into a [`StremioAddon`] tagged with `url`.
/// Handles `resources` in BOTH forms (plain string and `{name,types,idPrefixes}`
/// object). A body that is not a JSON object, or that lacks a non-empty `id`,
/// is `ok:false` with a real error. `enabled` defaults to `true`; the caller
/// overrides it from the disabled list.
pub fn parse_manifest(url: &str, json: &serde_json::Value) -> StremioAddon {
    let base = normalize_base(url);
    let fail = |err: String| StremioAddon {
        url: base.clone(),
        id: String::new(),
        name: String::new(),
        version: String::new(),
        description: String::new(),
        resources: Vec::new(),
        types: Vec::new(),
        ok: false,
        error: err,
        enabled: true,
    };

    let Some(obj) = json.as_object() else {
        return fail("manifest is not a JSON object".to_string());
    };

    let id = obj.get("id").and_then(|v| v.as_str()).unwrap_or("").trim();
    if id.is_empty() {
        return fail("manifest missing required 'id'".to_string());
    }

    let get_str = |k: &str| {
        obj.get(k)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };

    // `resources`: string OR object ({name, ...}) entries -> name strings.
    let mut resources: Vec<String> = Vec::new();
    if let Some(arr) = obj.get("resources").and_then(|v| v.as_array()) {
        for entry in arr {
            if let Some(s) = entry.as_str() {
                let s = s.trim();
                if !s.is_empty() {
                    resources.push(s.to_string());
                }
            } else if let Some(o) = entry.as_object() {
                if let Some(name) = o.get("name").and_then(|v| v.as_str()) {
                    let name = name.trim();
                    if !name.is_empty() {
                        resources.push(name.to_string());
                    }
                }
            }
        }
    }

    let str_array = |k: &str| -> Vec<String> {
        obj.get(k)
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default()
    };

    StremioAddon {
        url: base,
        id: id.to_string(),
        name: {
            let n = get_str("name");
            if n.is_empty() {
                id.to_string()
            } else {
                n
            }
        },
        version: get_str("version"),
        description: get_str("description"),
        resources,
        types: str_array("types"),
        ok: true,
        error: String::new(),
        enabled: true,
    }
}

/// Parse a `{ streams: [...] }` body into [`StremioStream`]s, classifying each
/// as a direct URL (playable) or a torrent `infoHash` (NOT playable). `addon` is
/// the display name of the addon the response came from.
pub fn parse_streams(addon: &str, json: &serde_json::Value) -> Vec<StremioStream> {
    let mut out = Vec::new();
    let Some(arr) = json.get("streams").and_then(|v| v.as_array()) else {
        return out;
    };
    for entry in arr {
        let Some(o) = entry.as_object() else {
            continue;
        };
        let name = o
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let title = o
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let url = o
            .get("url")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| {
                // Only accept a direct http(s) URL as playable.
                is_valid_addon_url(s)
            });
        let info_hash = o
            .get("infoHash")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        // playable == a direct http(s) url. NEVER true for a hash-only stream.
        let (playable, note) = match (&url, &info_hash) {
            (Some(_), _) => (true, String::new()),
            (None, Some(_)) => (false, NOTE_TORRENT.to_string()),
            (None, None) => (false, "stream has no url or infoHash".to_string()),
        };

        let display_name = if name.is_empty() {
            addon.to_string()
        } else {
            name
        };

        out.push(StremioStream {
            addon: addon.to_string(),
            name: display_name,
            title,
            url,
            info_hash,
            playable,
            note,
        });
    }
    out
}

/// Parse the stored `stremio_addons` JSON into a de-duplicated, order-preserving
/// list of valid base URLs. Garbage / empty entries are dropped; a non-array
/// value yields an empty list (never an error — the setting is owner-supplied).
pub fn parse_addon_list(raw: &str) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    let Ok(serde_json::Value::Array(arr)) = serde_json::from_str::<serde_json::Value>(raw) else {
        return out;
    };
    for v in arr {
        let Some(s) = v.as_str() else { continue };
        let s = s.trim();
        if !is_valid_addon_url(s) {
            continue;
        }
        let base = normalize_base(s);
        if seen.insert(base.clone()) {
            out.push(base);
        }
    }
    out
}

/// Parse the stored `stremio_addons_disabled` JSON the same way as
/// [`parse_addon_list`]: a de-duplicated list of valid base URLs (invalid /
/// non-string entries dropped, a non-array value yields an empty list).
pub fn parse_disabled_list(raw: &str) -> Vec<String> {
    parse_addon_list(raw)
}

/// Keep only the URLs that are NOT in `disabled` (normalized comparison).
/// Order-preserving. Pure — the disabled-list filter used by [`enabled_urls`]
/// and unit-tested directly.
pub fn filter_enabled(urls: Vec<String>, disabled: &[String]) -> Vec<String> {
    let dis: std::collections::HashSet<String> =
        disabled.iter().map(|d| normalize_base(d)).collect();
    urls.into_iter()
        .filter(|u| !dis.contains(&normalize_base(u)))
        .collect()
}

// ---------------------------------------------------------------------------
// hub.db settings (caller-supplied connection — project pattern)
// ---------------------------------------------------------------------------

/// Read one `settings` row through [`db::settings_get`], mapping the typed error
/// to the plain-`String` error this module uses everywhere.
pub fn settings_get(conn: &Connection, key: &str) -> Result<Option<String>, String> {
    db::settings_get(conn, key).map_err(|e| format!("get_setting {key}: {e}"))
}

/// Upsert one `settings` row (creates the table if absent). Plain
/// `(conn, key, value)` form of the reference's private `set_setting`.
///
/// **Ungated — writes nothing.** Use [`settings_set_gated`].
pub fn settings_set(_conn: &Connection, _key: &str, _value: &str) -> Result<(), String> {
    Err(WRITE_GATE_MSG.to_string())
}

/// Gated [`settings_set`] — the only public door that may write a `settings`
/// row directly. Checks the write gate, backs hub.db up once per session and
/// sets a busy timeout before writing.
pub fn settings_set_gated(
    conn: &Connection,
    gate: &WriteGate,
    key: &str,
    value: &str,
) -> Result<(), String> {
    gate_and_backup(conn, gate)?;
    settings_set_inner(conn, key, value)
}

/// The raw settings upsert shared by the gated doors (never call directly from
/// outside a gate-checked path).
fn settings_set_inner(conn: &Connection, key: &str, value: &str) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
    )
    .map_err(|e| format!("init settings schema: {e}"))?;
    conn.execute(
        "INSERT INTO settings (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        rusqlite::params![key, value],
    )
    .map_err(|e| format!("set_setting {key}: {e}"))?;
    Ok(())
}

fn tmdb_key(conn: &Connection) -> Option<String> {
    settings_get(conn, SETTING_TMDB_KEY)
        .ok()
        .flatten()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Configured addon base URLs (from the `stremio_addons` setting, default `[]`).
pub fn configured_urls(conn: &Connection) -> Vec<String> {
    match settings_get(conn, SETTING_ADDONS) {
        Ok(Some(raw)) => parse_addon_list(&raw),
        _ => parse_addon_list(DEFAULT_ADDONS),
    }
}

/// Disabled addon base URLs (from the `stremio_addons_disabled` setting,
/// default `[]`).
pub fn disabled_urls(conn: &Connection) -> Vec<String> {
    match settings_get(conn, SETTING_DISABLED) {
        Ok(Some(raw)) => parse_disabled_list(&raw),
        _ => parse_disabled_list(DEFAULT_DISABLED),
    }
}

/// Configured addon base URLs MINUS the disabled ones — the exact set
/// [`streams`] queries.
pub fn enabled_urls(conn: &Connection) -> Vec<String> {
    filter_enabled(configured_urls(conn), &disabled_urls(conn))
}

// ---------------------------------------------------------------------------
// HTTP (blocking, shared client) + manifest cache
// ---------------------------------------------------------------------------

static CLIENT: OnceLock<reqwest::blocking::Client> = OnceLock::new();

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn client() -> Result<&'static reqwest::blocking::Client, String> {
    if let Some(c) = CLIENT.get() {
        return Ok(c);
    }
    let c = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent("GalaHub/0.1 (stremio addon client)")
        .build()
        .map_err(|e| format!("http client: {e}"))?;
    let _ = CLIENT.set(c);
    Ok(CLIENT.get().unwrap())
}

/// Fetch an endpoint as JSON with an optional per-request timeout. A non-2xx
/// yields `HTTP <status>`; a transport failure yields the real reqwest error
/// text (`request failed: …`).
fn http_get_json_to(url: &str, timeout: Option<Duration>) -> Result<serde_json::Value, String> {
    let mut req = client()?.get(url);
    if let Some(t) = timeout {
        req = req.timeout(t);
    }
    let resp = req.send().map_err(|e| format!("request failed: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("HTTP {}", status.as_u16()));
    }
    let text = resp.text().map_err(|e| format!("read body: {e}"))?;
    serde_json::from_str(&text).map_err(|e| format!("parse json: {e}"))
}

fn http_get_json(url: &str) -> Result<serde_json::Value, String> {
    http_get_json_to(url, None)
}

fn manifest_cache() -> &'static Mutex<HashMap<String, (StremioAddon, i64)>> {
    static C: OnceLock<Mutex<HashMap<String, (StremioAddon, i64)>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cache_get(url: &str) -> Option<StremioAddon> {
    let cell = manifest_cache();
    let g = cell.lock().ok()?;
    let (addon, at) = g.get(url)?;
    if now_secs() - *at < MANIFEST_TTL_SECS {
        Some(addon.clone())
    } else {
        None
    }
}

fn cache_put(url: &str, addon: &StremioAddon) {
    if let Ok(mut g) = manifest_cache().lock() {
        // Bounded: manifests are keyed by addon URL (a small set), but cap it
        // anyway so it can never grow without bound.
        let now = now_secs();
        g.retain(|_, (_, at)| now - *at < MANIFEST_TTL_SECS);
        if g.len() >= MANIFEST_CACHE_MAX && !g.contains_key(url) {
            if let Some(oldest) = g
                .iter()
                .min_by_key(|(_, (_, at))| *at)
                .map(|(k, _)| k.clone())
            {
                g.remove(&oldest);
            }
        }
        g.insert(url.to_string(), (addon.clone(), now));
    }
}

/// Resolve (and cache) an addon's manifest. A bad URL or an unreachable/failed
/// addon is `ok:false` with a real `error` — never a silent drop. The manifest
/// request carries the per-addon timeout so a hung addon cannot stall others.
pub fn resolve_manifest(url: &str) -> StremioAddon {
    let base = normalize_base(url);
    if !is_valid_addon_url(&base) {
        return StremioAddon {
            url: base,
            id: String::new(),
            name: String::new(),
            version: String::new(),
            description: String::new(),
            resources: Vec::new(),
            types: Vec::new(),
            ok: false,
            error: "not a valid http(s) addon URL".to_string(),
            enabled: true,
        };
    }
    if let Some(hit) = cache_get(&base) {
        return hit;
    }
    let manifest_url = format!("{}/manifest.json", base);
    let addon = match http_get_json_to(&manifest_url, Some(Duration::from_secs(ADDON_TIMEOUT_SECS))) {
        Ok(json) => parse_manifest(&base, &json),
        Err(e) => StremioAddon {
            url: base.clone(),
            id: String::new(),
            name: String::new(),
            version: String::new(),
            description: String::new(),
            resources: Vec::new(),
            types: Vec::new(),
            ok: false,
            error: e,
            enabled: true,
        },
    };
    cache_put(&base, &addon);
    addon
}

// ---------------------------------------------------------------------------
// TMDB -> IMDb resolution
// ---------------------------------------------------------------------------

fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            b' ' => out.push_str("%20"),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn is_valid_imdb_id(s: &str) -> bool {
    let s = s.trim();
    let Some(rest) = s.strip_prefix("tt") else {
        return false;
    };
    rest.len() >= 4 && rest.chars().all(|c| c.is_ascii_digit())
}

/// Best-effort: build the TMDB `external_ids` URL for a movie or tv id.
pub fn tmdb_external_ids_url(media_type: &str, tmdb_id: &str, api_key: &str) -> String {
    let kind = if is_series_type(media_type) { "tv" } else { "movie" };
    format!(
        "{TMDB_BASE}/{kind}/{}/external_ids?api_key={}",
        urlencode(tmdb_id.trim()),
        urlencode(api_key)
    )
}

/// Extract a valid IMDb id from a TMDB `external_ids` body.
pub fn imdb_from_external_ids(json: &serde_json::Value) -> Option<String> {
    json.get("imdb_id")
        .and_then(|v| v.as_str())
        .filter(|s| is_valid_imdb_id(s))
        .map(|s| s.to_string())
}

/// Resolve the IMDb id for a TMDB id via TMDB `external_ids` (needs the app's
/// existing `tmdb_api_key` setting). A missing key, a bad id, or a body without
/// an `imdb_id` is an honest `None` — never a fabricated id.
pub fn resolve_imdb(conn: &Connection, media_type: &str, tmdb_id: &str) -> Option<String> {
    let key = tmdb_key(conn)?;
    let url = tmdb_external_ids_url(media_type, tmdb_id, &key);
    let json = http_get_json(&url).ok()?;
    imdb_from_external_ids(&json)
}

// ---------------------------------------------------------------------------
// Stream resolution
// ---------------------------------------------------------------------------

/// The stream resource URL for one addon: `{base}/stream/{type}/{id}.json`.
pub fn stream_url(base: &str, stremio_type: &str, stremio_id: &str) -> String {
    format!(
        "{}/stream/{}/{}.json",
        normalize_base(base),
        urlencode(stremio_type),
        urlencode(stremio_id)
    )
}

/// Query ONE addon's stream resource; a failure returns the error string. The
/// request carries the per-addon timeout.
fn fetch_addon_streams(
    addon: &StremioAddon,
    stremio_type: &str,
    stremio_id: &str,
) -> Result<Vec<StremioStream>, String> {
    let url = stream_url(&addon.url, stremio_type, stremio_id);
    let json = http_get_json_to(&url, Some(Duration::from_secs(ADDON_TIMEOUT_SECS)))?;
    Ok(parse_streams(&addon.name, &json))
}

/// A single honest "not-playable" row used to surface one addon's outcome
/// (manifest failure, stream-query failure, or an explicit empty state).
fn note_row(addon: &str, note: String) -> StremioStream {
    StremioStream {
        addon: addon.to_string(),
        name: String::new(),
        title: String::new(),
        url: None,
        info_hash: None,
        playable: false,
        note,
    }
}

/// Query an EXPLICIT list of addon base URLs, one thread per addon, and merge
/// their results in configured order. Pure of hub.db so it is directly testable
/// against a local addon. Each addon is isolated: its manifest failure, stream
/// failure, or empty result becomes a per-addon `note` row and never blocks or
/// drops the others.
pub fn gather_streams_from(
    urls: Vec<String>,
    stremio_type: &str,
    stremio_id: &str,
) -> Vec<StremioStream> {
    if urls.is_empty() {
        return Vec::new();
    }
    let mut handles = Vec::new();
    for url in urls {
        let st = stremio_type.to_string();
        let id = stremio_id.to_string();
        handles.push(std::thread::spawn(move || {
            let addon = resolve_manifest(&url);
            if !addon.ok {
                // Surface the failure honestly rather than dropping it.
                let label = if addon.name.is_empty() {
                    addon.url.clone()
                } else {
                    addon.name.clone()
                };
                return vec![note_row(
                    &label,
                    format!("addon unavailable: {}", addon.error),
                )];
            }
            match fetch_addon_streams(&addon, &st, &id) {
                Ok(streams) if streams.is_empty() => {
                    // Explicit empty state — never fabricate an entry.
                    vec![note_row(&addon.name, NOTE_NO_STREAMS.to_string())]
                }
                Ok(streams) => streams,
                Err(e) => vec![note_row(
                    &addon.name,
                    format!("addon stream query failed: {e}"),
                )],
            }
        }));
    }
    let mut merged = Vec::new();
    for h in handles {
        match h.join() {
            Ok(mut v) => merged.append(&mut v),
            Err(_) => merged.push(note_row("", "addon worker thread panicked".to_string())),
        }
    }
    merged
}

/// Query every *enabled* configured addon. See [`gather_streams_from`].
fn gather_streams(conn: &Connection, stremio_type: &str, stremio_id: &str) -> Vec<StremioStream> {
    gather_streams_from(enabled_urls(conn), stremio_type, stremio_id)
}

/// Resolve a configured addon's manifest and stamp its `enabled` flag from the
/// disabled list. Manifests are cached, so this is cheap to call per addon.
fn addon_view(url: &str, disabled: &[String]) -> StremioAddon {
    let mut a = resolve_manifest(url);
    let base = normalize_base(&a.url);
    a.enabled = !disabled.iter().any(|d| normalize_base(d) == base);
    a
}

fn addon_views(urls: Vec<String>, disabled: &[String]) -> Vec<StremioAddon> {
    urls.into_iter()
        .map(|u| addon_view(&u, disabled))
        .collect()
}

// ---------------------------------------------------------------------------
// Public functions (former Tauri commands; plain, blocking)
// ---------------------------------------------------------------------------

/// Former `stremio_addons_get() -> Vec<StremioAddon>`.
///
/// Resolve every configured addon's manifest, each stamped with its `enabled`
/// flag from the disabled list.
pub fn addons_get(conn: &Connection) -> Vec<StremioAddon> {
    addon_views(configured_urls(conn), &disabled_urls(conn))
}

/// Former `stremio_addons_set(urls) -> Vec<StremioAddon>`.
///
/// Stores the de-duplicated, valid base URLs as JSON and returns the resolved
/// manifests. Invalid URLs are dropped (never stored); an empty list disables
/// the feature (inert by default). The disabled list is pruned to only URLs
/// still present, so removing an addon also clears its disabled entry.
///
/// **Ungated — writes nothing.** Use [`addons_set_gated`].
pub fn addons_set(_conn: &Connection, _urls: Vec<String>) -> Result<Vec<StremioAddon>, String> {
    Err(WRITE_GATE_MSG.to_string())
}

/// Gated [`addons_set`] — the only door that may rewrite the addon settings.
pub fn addons_set_gated(
    conn: &Connection,
    gate: &WriteGate,
    urls: Vec<String>,
) -> Result<Vec<StremioAddon>, String> {
    gate_and_backup(conn, gate)?;
    addons_set_inner(conn, urls)
}

fn addons_set_inner(conn: &Connection, urls: Vec<String>) -> Result<Vec<StremioAddon>, String> {
    let clean = parse_addon_list(&serde_json::to_string(&urls).unwrap_or_else(|_| "[]".into()));
    let stored = serde_json::to_string(&clean).map_err(|e| format!("serialize addons: {e}"))?;
    settings_set_inner(conn, SETTING_ADDONS, &stored)?;

    // Prune the disabled list to only configured URLs.
    let mut disabled = disabled_urls(conn);
    disabled.retain(|d| {
        clean
            .iter()
            .any(|c| normalize_base(c) == normalize_base(d))
    });
    let dstore = serde_json::to_string(&disabled).map_err(|e| format!("serialize disabled: {e}"))?;
    settings_set_inner(conn, SETTING_DISABLED, &dstore)?;

    Ok(addon_views(clean, &disabled))
}

/// Former `stremio_addons_disabled_get() -> Vec<String>`.
///
/// The configured addon URLs the owner has switched OFF.
pub fn addons_disabled_get(conn: &Connection) -> Vec<String> {
    disabled_urls(conn)
}

/// Former `stremio_addons_disabled_set(urls) -> Vec<String>`.
///
/// Replaces the disabled list with the (filtered, de-duplicated) subset of
/// `urls` that are actually configured. URLs not in `stremio_addons` are
/// dropped; an empty list re-enables everything.
///
/// **Ungated — writes nothing.** Use [`addons_disabled_set_gated`].
pub fn addons_disabled_set(_conn: &Connection, _urls: Vec<String>) -> Result<Vec<String>, String> {
    Err(WRITE_GATE_MSG.to_string())
}

/// Gated [`addons_disabled_set`].
pub fn addons_disabled_set_gated(
    conn: &Connection,
    gate: &WriteGate,
    urls: Vec<String>,
) -> Result<Vec<String>, String> {
    gate_and_backup(conn, gate)?;
    addons_disabled_set_inner(conn, urls)
}

fn addons_disabled_set_inner(
    conn: &Connection,
    urls: Vec<String>,
) -> Result<Vec<String>, String> {
    let mut clean = parse_addon_list(&serde_json::to_string(&urls).unwrap_or_else(|_| "[]".into()));
    let configured = configured_urls(conn);
    clean.retain(|d| {
        configured
            .iter()
            .any(|c| normalize_base(c) == normalize_base(d))
    });
    let stored = serde_json::to_string(&clean).map_err(|e| format!("serialize disabled: {e}"))?;
    settings_set_inner(conn, SETTING_DISABLED, &stored)?;
    Ok(clean)
}

/// Former `stremio_addon_set_enabled(url, enabled) -> Vec<StremioAddon>`.
///
/// Toggles ONE configured addon's enabled state and returns the updated addon
/// list (each carrying its `enabled` flag). Enabling removes the URL from the
/// disabled list; disabling adds it. A URL that is not configured is ignored.
///
/// **Ungated — writes nothing.** Use [`addon_set_enabled_gated`].
pub fn addon_set_enabled(
    _conn: &Connection,
    _url: &str,
    _enabled: bool,
) -> Result<Vec<StremioAddon>, String> {
    Err(WRITE_GATE_MSG.to_string())
}

/// Gated [`addon_set_enabled`].
pub fn addon_set_enabled_gated(
    conn: &Connection,
    gate: &WriteGate,
    url: &str,
    enabled: bool,
) -> Result<Vec<StremioAddon>, String> {
    gate_and_backup(conn, gate)?;
    addon_set_enabled_inner(conn, url, enabled)
}

fn addon_set_enabled_inner(
    conn: &Connection,
    url: &str,
    enabled: bool,
) -> Result<Vec<StremioAddon>, String> {
    let base = normalize_base(url);
    let configured = configured_urls(conn);
    if !configured.iter().any(|c| normalize_base(c) == base) {
        // Not configured — nothing to toggle; return the list unchanged.
        return Ok(addon_views(configured, &disabled_urls(conn)));
    }
    let mut disabled = disabled_urls(conn);
    disabled.retain(|d| normalize_base(d) != base);
    if !enabled {
        disabled.push(base);
    }
    let stored = serde_json::to_string(&disabled).map_err(|e| format!("serialize disabled: {e}"))?;
    settings_set_inner(conn, SETTING_DISABLED, &stored)?;
    Ok(addon_views(configured, &disabled))
}

/// Former `stremio_streams(tmdb_id, media_type, season, episode)`.
///
/// Resolves the IMDb id via TMDB `external_ids`, builds the Stremio id, then
/// queries EVERY **enabled** configured addon's `stream` resource and merges
/// the results. Requires a configured TMDB key and at least one enabled addon;
/// otherwise an honest `Err`.
pub fn streams(
    conn: &Connection,
    tmdb_id: &str,
    media_type: &str,
    season: Option<u32>,
    episode: Option<u32>,
) -> Result<Vec<StremioStream>, String> {
    let tmdb_id = tmdb_id.trim().to_string();
    if tmdb_id.is_empty() {
        return Err("tmdb_id is required".to_string());
    }
    if enabled_urls(conn).is_empty() {
        return Err("no Stremio addons configured or enabled".to_string());
    }
    let imdb_id = resolve_imdb(conn, media_type, &tmdb_id).ok_or_else(|| {
        if tmdb_key(conn).is_none() {
            "no TMDB API key configured — cannot resolve an IMDb id".to_string()
        } else {
            format!("no IMDb id found for TMDB id {tmdb_id}")
        }
    })?;
    let ty = stremio_type(media_type);
    let stremio_id = build_stremio_id(&imdb_id, media_type, season, episode);
    Ok(gather_streams(conn, ty, &stremio_id))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::{Read, Write};

    // ---- realistic fixture JSON (inlined; no fixture files) -----------------

    /// Cinemeta-shaped manifest with STRING resources.
    const SAMPLE_MANIFEST: &str = r#"{
        "id": "org.stremio.cinemeta",
        "version": "3.1.8",
        "name": "Cinemeta",
        "description": "The official Stremio metadata addon",
        "resources": ["catalog", "meta"],
        "types": ["movie", "series"],
        "catalogs": [{"type": "movie", "id": "top", "name": "Top"}],
        "idPrefixes": ["tt"]
    }"#;

    /// Torrentio-shaped manifest with OBJECT resources.
    const SAMPLE_MANIFEST_OBJ: &str = r#"{
        "id": "org.stremio.torrentio",
        "version": "0.0.1",
        "name": "Torrentio",
        "description": "Torrent streams",
        "resources": ["stream", { "name": "meta", "types": ["movie"], "idPrefixes": ["tt"] }],
        "types": ["movie", "series"]
    }"#;

    /// A `{streams:[...]}` body with url / ytId / infoHash entries.
    const SAMPLE_STREAMS: &str = r#"{
        "streams": [
            { "name": "Cinema", "title": "1080p direct", "url": "https://example-cdn.test/media/tt0111161/1080p.mp4" },
            { "name": "Torrent", "title": "1080p", "infoHash": "dd8255ecdc7ca55fb0bbf81323d87062db1f6d1c", "fileIdx": 0 },
            { "title": "YouTube trailer", "ytId": "abc123", "url": "https://www.youtube.com/watch?v=abc123" }
        ]
    }"#;

    fn mem() -> Connection {
        Connection::open_in_memory().unwrap()
    }

    // ---- a self-written local addon server (real TCP, no third party) ------

    type Routes = HashMap<String, (u16, String)>;

    /// Spawn a minimal single-threaded HTTP/1.1 server on an ephemeral
    /// 127.0.0.1 port serving `routes`, and return its base URL.
    fn spawn_addon(routes: Routes) -> String {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { continue };
                let mut buf = Vec::new();
                let mut tmp = [0u8; 1024];
                loop {
                    match s.read(&mut tmp) {
                        Ok(0) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&tmp[..n]);
                            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                let req = String::from_utf8_lossy(&buf);
                let path = req.split_whitespace().nth(1).unwrap_or("/").to_string();
                if path.contains("slow") {
                    std::thread::sleep(Duration::from_secs(ADDON_TIMEOUT_SECS + 3));
                }
                let (status, body) = routes
                    .get(&path)
                    .cloned()
                    .unwrap_or((404, "{\"error\":\"not found\"}".to_string()));
                let reason = match status {
                    200 => "OK",
                    404 => "Not Found",
                    500 => "Internal Server Error",
                    503 => "Service Unavailable",
                    _ => "Status",
                };
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
            }
        });
        format!("http://{addr}")
    }

    fn manifest_body() -> String {
        r#"{
            "id": "org.test.local",
            "version": "1.2.0",
            "name": "Local Test Addon",
            "description": "a tiny addon served over localhost",
            "resources": ["stream", { "name": "meta", "types": ["movie"] }],
            "types": ["movie", "series"]
        }"#
        .to_string()
    }

    fn stream_body() -> String {
        r#"{
            "streams": [
                { "name": "LocalCDN", "title": "720p direct", "url": "https://media.test/tt0111161/720p.mp4" },
                { "name": "Tor", "title": "1080p", "infoHash": "dd8255ecdc7ca55fb0bbf81323d87062db1f6d1c" }
            ]
        }"#
        .to_string()
    }

    fn std_routes() -> Routes {
        let mut r: Routes = HashMap::new();
        r.insert("/manifest.json".to_string(), (200, manifest_body()));
        r.insert(
            "/stream/movie/tt0111161.json".to_string(),
            (200, stream_body()),
        );
        r
    }

    // ---- end-to-end against the local addon ---------------------------------

    #[test]
    fn local_addon_manifest_parsed_real_fields() {
        let base = spawn_addon(std_routes());
        let a = resolve_manifest(&base);
        assert!(a.ok, "error: {}", a.error);
        assert_eq!(a.url, base);
        assert_eq!(a.id, "org.test.local");
        assert_eq!(a.name, "Local Test Addon");
        assert_eq!(a.version, "1.2.0");
        assert_eq!(a.description, "a tiny addon served over localhost");
        assert_eq!(a.resources, vec!["stream", "meta"]);
        assert_eq!(a.types, vec!["movie", "series"]);
        assert!(a.error.is_empty());
        assert!(a.enabled);
    }

    #[test]
    fn local_addon_streams_end_to_end() {
        let base = spawn_addon(std_routes());
        let streams = gather_streams_from(vec![base.clone()], "movie", "tt0111161");
        assert_eq!(streams.len(), 2);
        assert_eq!(streams[0].addon, "Local Test Addon");
        assert_eq!(
            streams[0].url.as_deref(),
            Some("https://media.test/tt0111161/720p.mp4")
        );
        assert!(streams[0].playable);
        assert!(!streams[1].playable);
        assert_eq!(
            streams[1].info_hash.as_deref(),
            Some("dd8255ecdc7ca55fb0bbf81323d87062db1f6d1c")
        );
        assert_eq!(streams[1].note, NOTE_TORRENT);
    }

    #[test]
    fn local_addon_http_error_is_reported_not_fabricated() {
        let mut routes = std_routes();
        routes.insert("/manifest.json".to_string(), (500, "{}".to_string()));
        let base = spawn_addon(routes);
        let streams = gather_streams_from(vec![base.clone()], "movie", "tt0111161");
        assert_eq!(streams.len(), 1);
        assert!(!streams[0].playable);
        assert_eq!(streams[0].url, None);
        assert!(
            streams[0].note.contains("HTTP 500"),
            "note was: {}",
            streams[0].note
        );
    }

    #[test]
    fn local_addon_transport_error_is_reported() {
        let streams =
            gather_streams_from(vec!["http://127.0.0.1:1".to_string()], "movie", "tt0111161");
        assert_eq!(streams.len(), 1);
        assert!(!streams[0].playable);
        assert!(
            streams[0].note.starts_with("addon unavailable: request failed"),
            "note was: {}",
            streams[0].note
        );
    }

    #[test]
    fn local_addon_empty_streams_is_explicit() {
        let mut routes = std_routes();
        routes.insert(
            "/stream/movie/tt0111161.json".to_string(),
            (200, "{\"streams\":[]}".to_string()),
        );
        let base = spawn_addon(routes);
        let streams = gather_streams_from(vec![base.clone()], "movie", "tt0111161");
        assert_eq!(streams.len(), 1);
        assert!(!streams[0].playable);
        assert_eq!(streams[0].url, None);
        assert_eq!(streams[0].note, NOTE_NO_STREAMS);
        assert_eq!(streams[0].addon, "Local Test Addon");
    }

    #[test]
    fn local_addon_slow_manifest_times_out_without_blocking_others() {
        let mut slow: Routes = HashMap::new();
        slow.insert("/manifest.json".to_string(), (200, manifest_body()));
        let slow_base = spawn_addon(slow);
        let slow_base = format!("{slow_base}/slow");

        let fast_base = spawn_addon(std_routes());
        let t0 = std::time::Instant::now();
        let streams =
            gather_streams_from(vec![fast_base, slow_base], "movie", "tt0111161");
        let elapsed = t0.elapsed();
        assert!(
            streams.iter().any(|s| s.playable),
            "fast addon's playable stream missing: {streams:?}"
        );
        assert!(
            streams.iter().any(|s| s.note.starts_with("addon unavailable")),
            "slow addon note missing: {streams:?}"
        );
        assert!(
            elapsed < Duration::from_secs(ADDON_TIMEOUT_SECS * 2 + 5),
            "call took {:?}",
            elapsed
        );
    }

    // ---- disabled-list filtering --------------------------------------------

    #[test]
    fn disabled_list_filters_enabled_urls() {
        let urls = vec![
            "https://a.test".to_string(),
            "https://b.test".to_string(),
            "https://c.test".to_string(),
        ];
        let disabled = vec!["https://b.test".to_string()];
        assert_eq!(
            filter_enabled(urls.clone(), &disabled),
            vec!["https://a.test", "https://c.test"]
        );
        assert_eq!(
            filter_enabled(
                urls.clone(),
                &["https://b.test/".to_string(), "  https://a.test ".to_string()]
            ),
            vec!["https://c.test"]
        );
        assert_eq!(filter_enabled(urls.clone(), &[]), urls);
        assert!(filter_enabled(
            urls,
            &[
                "https://a.test".to_string(),
                "https://b.test".to_string(),
                "https://c.test".to_string()
            ]
        )
        .is_empty());
    }

    #[test]
    fn disabled_list_parse_and_dedupe() {
        let raw = r#"["https://a.test/","https://a.test","http://b.test","ftp://bad","",null]"#;
        assert_eq!(
            parse_disabled_list(raw),
            vec!["https://a.test", "http://b.test"]
        );
        assert!(parse_disabled_list("{}").is_empty());
        assert!(parse_disabled_list(DEFAULT_DISABLED).is_empty());
    }

    #[test]
    fn disabled_addon_is_skipped_by_gather() {
        let a = spawn_addon(std_routes());
        let b = spawn_addon(std_routes());
        let all = vec![a.clone(), b.clone()];
        let enabled = filter_enabled(all, &[b.clone()]);
        assert_eq!(enabled, vec![a.clone()]);
        let streams = gather_streams_from(enabled, "movie", "tt0111161");
        assert_eq!(streams.len(), 2);
    }

    // ---- settings round-trips (in-memory DB) --------------------------------

    #[test]
    fn settings_set_then_get_roundtrips() {
        let conn = mem();
        // A fresh DB has no `settings` table yet -> settings_get is an honest Err.
        assert!(settings_get(&conn, SETTING_ADDONS).is_err());
        // settings_set creates the table; an absent key then reads as Ok(None).
        settings_set_gated(&conn, &WriteGate::Allowed, "seed", "1").unwrap();
        assert_eq!(settings_get(&conn, SETTING_ADDONS).unwrap(), None);
        settings_set_gated(&conn, &WriteGate::Allowed, SETTING_ADDONS, "[\"https://a.test\"]").unwrap();
        assert_eq!(
            settings_get(&conn, SETTING_ADDONS).unwrap().as_deref(),
            Some("[\"https://a.test\"]")
        );
    }

    #[test]
    fn configured_disabled_enabled_urls_from_db() {
        let conn = mem();
        settings_set_gated(
            &conn,
            &WriteGate::Allowed,
            SETTING_ADDONS,
            "[\"https://a.test/\",\"https://b.test\"]",
        )
        .unwrap();
        settings_set_gated(&conn, &WriteGate::Allowed, SETTING_DISABLED, "[\"https://b.test\"]").unwrap();
        assert_eq!(
            configured_urls(&conn),
            vec!["https://a.test", "https://b.test"]
        );
        assert_eq!(disabled_urls(&conn), vec!["https://b.test"]);
        assert_eq!(enabled_urls(&conn), vec!["https://a.test"]);
    }

    #[test]
    fn defaults_when_keys_absent() {
        let conn = mem();
        // Create the table via a write, then confirm the defaults.
        settings_set_gated(&conn, &WriteGate::Allowed, "unrelated", "x").unwrap();
        assert!(configured_urls(&conn).is_empty());
        assert!(disabled_urls(&conn).is_empty());
        assert!(enabled_urls(&conn).is_empty());
    }

    #[test]
    fn addons_set_dedupes_drops_invalid_and_prunes_disabled() {
        let conn = mem();
        // Pre-seed a disabled entry that will not survive (invalid/absent).
        settings_set_gated(&conn, &WriteGate::Allowed, SETTING_DISABLED, "[\"https://gone.test\"]").unwrap();
        let _ = addons_set_gated(
            &conn,
            &WriteGate::Allowed,
            vec![
                "https://a.test/".to_string(),
                "https://a.test".to_string(),
                "ftp://bad".to_string(),
            ],
        )
        .unwrap();
        assert_eq!(
            settings_get(&conn, SETTING_ADDONS).unwrap().as_deref(),
            Some("[\"https://a.test\"]")
        );
        // `https://gone.test` was pruned (not configured); empty list stored.
        assert_eq!(disabled_urls(&conn), Vec::<String>::new());
    }

    #[test]
    fn addons_disabled_set_keeps_only_configured() {
        let conn = mem();
        addons_set_gated(&conn, &WriteGate::Allowed, vec!["https://a.test".to_string()]).unwrap();
        let kept = addons_disabled_set_gated(
            &conn,
            &WriteGate::Allowed,
            vec!["https://a.test".to_string(), "https://notconfigured.test".to_string()],
        )
        .unwrap();
        assert_eq!(kept, vec!["https://a.test"]);
        assert_eq!(addons_disabled_get(&conn), vec!["https://a.test"]);
    }

    #[test]
    fn addon_set_enabled_toggles_and_ignores_unconfigured() {
        let conn = mem();
        addons_set_gated(&conn, &WriteGate::Allowed, vec!["https://a.test".to_string()]).unwrap();
        // disable
        let _ = addon_set_enabled_gated(&conn, &WriteGate::Allowed, "https://a.test", false).unwrap();
        assert_eq!(disabled_urls(&conn), vec!["https://a.test"]);
        // re-enable
        let _ = addon_set_enabled_gated(&conn, &WriteGate::Allowed, "https://a.test", true).unwrap();
        assert!(disabled_urls(&conn).is_empty());
        // unknown URL is a no-op (never added to the disabled list)
        let _ = addon_set_enabled_gated(&conn, &WriteGate::Allowed, "https://nope.test", false).unwrap();
        assert!(disabled_urls(&conn).is_empty());
    }

    #[test]
    fn streams_requires_tmdb_id_and_enabled_addon() {
        let conn = mem();
        assert!(streams(&conn, "  ", "movie", None, None)
            .unwrap_err()
            .contains("tmdb_id is required"));
        assert!(streams(&conn, "278", "movie", None, None)
            .unwrap_err()
            .contains("no Stremio addons"));
    }

    // ---- pure helpers (ported) ----------------------------------------------

    #[test]
    fn addon_url_validation() {
        assert!(is_valid_addon_url("https://addon.example.com"));
        assert!(is_valid_addon_url("http://127.0.0.1:7000/"));
        assert!(!is_valid_addon_url("ftp://addon.example.com"));
        assert!(!is_valid_addon_url("addon.example.com"));
        assert!(!is_valid_addon_url(""));
        assert!(!is_valid_addon_url("javascript:alert(1)"));
    }

    #[test]
    fn normalize_base_strips_trailing_slash() {
        assert_eq!(normalize_base("https://x.test/addon/"), "https://x.test/addon");
        assert_eq!(normalize_base("  https://x.test/  "), "https://x.test");
    }

    #[test]
    fn manifest_string_resources() {
        let json: serde_json::Value = serde_json::from_str(SAMPLE_MANIFEST).unwrap();
        let a = parse_manifest("https://cinemeta.test/", &json);
        assert!(a.ok, "error: {}", a.error);
        assert_eq!(a.url, "https://cinemeta.test");
        assert_eq!(a.id, "org.stremio.cinemeta");
        assert_eq!(a.name, "Cinemeta");
        assert_eq!(a.version, "3.1.8");
        assert_eq!(a.resources, vec!["catalog", "meta"]);
        assert_eq!(a.types, vec!["movie", "series"]);
        assert!(a.error.is_empty());
        assert!(a.enabled);
    }

    #[test]
    fn manifest_object_resources() {
        let json: serde_json::Value = serde_json::from_str(SAMPLE_MANIFEST_OBJ).unwrap();
        let a = parse_manifest("https://torrentio.test", &json);
        assert!(a.ok, "error: {}", a.error);
        assert_eq!(a.resources, vec!["stream", "meta"]);
        assert_eq!(a.types, vec!["movie", "series"]);
    }

    #[test]
    fn manifest_missing_id_is_error() {
        let json: serde_json::Value =
            serde_json::from_str(r#"{"name":"X","resources":["stream"]}"#).unwrap();
        let a = parse_manifest("https://x.test", &json);
        assert!(!a.ok);
        assert!(a.error.contains("id"));
    }

    #[test]
    fn manifest_non_object_is_error() {
        let json: serde_json::Value = serde_json::from_str("[1,2,3]").unwrap();
        let a = parse_manifest("https://x.test", &json);
        assert!(!a.ok);
        assert!(!a.error.is_empty());
    }

    #[test]
    fn manifest_missing_name_falls_back_to_id() {
        let json: serde_json::Value = serde_json::from_str(r#"{"id":"org.x"}"#).unwrap();
        let a = parse_manifest("https://x.test", &json);
        assert!(a.ok);
        assert_eq!(a.name, "org.x");
    }

    #[test]
    fn stremio_id_movie_is_bare_imdb() {
        assert_eq!(
            build_stremio_id("tt0111161", "movie", None, None),
            "tt0111161"
        );
        assert_eq!(
            build_stremio_id("tt0111161", "movie", Some(1), Some(2)),
            "tt0111161"
        );
    }

    #[test]
    fn stremio_id_series_is_imdb_season_episode() {
        assert_eq!(
            build_stremio_id("tt0903747", "series", Some(5), Some(14)),
            "tt0903747:5:14"
        );
        assert_eq!(
            build_stremio_id("tt0903747", "tv", Some(1), Some(1)),
            "tt0903747:1:1"
        );
        assert_eq!(
            build_stremio_id("tt0903747", "series", None, None),
            "tt0903747:1:1"
        );
    }

    #[test]
    fn stream_parse_classifies_url_vs_hash() {
        let json: serde_json::Value = serde_json::from_str(SAMPLE_STREAMS).unwrap();
        let streams = parse_streams("Cinema", &json);
        assert_eq!(streams.len(), 3);

        // 1: direct url -> playable
        assert_eq!(
            streams[0].url.as_deref(),
            Some("https://example-cdn.test/media/tt0111161/1080p.mp4")
        );
        assert!(streams[0].playable);
        assert_eq!(streams[0].info_hash, None);
        assert!(streams[0].note.is_empty());

        // 2: infoHash only -> NOT playable, honest note, no fabricated url
        assert_eq!(streams[1].url, None);
        assert!(!streams[1].playable);
        assert_eq!(
            streams[1].info_hash.as_deref(),
            Some("dd8255ecdc7ca55fb0bbf81323d87062db1f6d1c")
        );
        assert_eq!(streams[1].note, NOTE_TORRENT);

        // 3: ytId entry with a url -> still playable (url wins)
        assert!(streams[2].playable);
        assert_eq!(streams[2].title, "YouTube trailer");
    }

    #[test]
    fn stream_parse_never_playable_without_url() {
        let json: serde_json::Value = serde_json::from_str(
            r#"{"streams":[{"title":"nolicense"},{"infoHash":"abc"},{"url":"not-a-url"}]}"#,
        )
        .unwrap();
        let streams = parse_streams("A", &json);
        assert_eq!(streams.len(), 3);
        for s in &streams {
            assert!(!s.playable);
            assert_eq!(s.url, None);
        }
        assert_eq!(streams[0].note, "stream has no url or infoHash");
        assert_eq!(streams[1].note, NOTE_TORRENT);
    }

    #[test]
    fn stream_parse_empty_body_is_empty() {
        let json: serde_json::Value = serde_json::from_str(r#"{}"#).unwrap();
        assert!(parse_streams("A", &json).is_empty());
        let json2: serde_json::Value = serde_json::from_str(r#"{"streams":null}"#).unwrap();
        assert!(parse_streams("A", &json2).is_empty());
    }

    #[test]
    fn stream_parse_name_falls_back_to_addon() {
        let json: serde_json::Value =
            serde_json::from_str(r#"{"streams":[{"url":"https://ok.test/a.mp4"}]}"#).unwrap();
        let s = parse_streams("MyAddon", &json);
        assert_eq!(s[0].name, "MyAddon");
    }

    #[test]
    fn addon_list_parsing_dedupes_and_filters() {
        let raw = r#"["https://a.test/","https://a.test","http://b.test","ftp://bad","not a url",""]"#;
        assert_eq!(parse_addon_list(raw), vec!["https://a.test", "http://b.test"]);
    }

    #[test]
    fn addon_list_non_array_is_empty() {
        assert!(parse_addon_list("{}").is_empty());
        assert!(parse_addon_list("garbage").is_empty());
        assert!(parse_addon_list("[]").is_empty());
    }

    #[test]
    fn stream_url_well_formed() {
        assert_eq!(
            stream_url("https://x.test/", "series", "tt0903747:5:14"),
            "https://x.test/stream/series/tt0903747%3A5%3A14.json"
        );
        assert_eq!(
            stream_url("https://x.test", "movie", "tt0111161"),
            "https://x.test/stream/movie/tt0111161.json"
        );
    }

    #[test]
    fn tmdb_external_ids_url_movie_vs_tv() {
        let m = tmdb_external_ids_url("movie", "278", "KEY");
        assert_eq!(
            m,
            "https://api.themoviedb.org/3/movie/278/external_ids?api_key=KEY"
        );
        let s = tmdb_external_ids_url("tv", "1396", "KEY");
        assert_eq!(
            s,
            "https://api.themoviedb.org/3/tv/1396/external_ids?api_key=KEY"
        );
    }

    #[test]
    fn imdb_from_external_ids_extracts_valid_only() {
        let j: serde_json::Value =
            serde_json::from_str(r#"{"id":278,"imdb_id":"tt0111161"}"#).unwrap();
        assert_eq!(imdb_from_external_ids(&j).as_deref(), Some("tt0111161"));
        let none: serde_json::Value = serde_json::from_str(r#"{"imdb_id":null}"#).unwrap();
        assert_eq!(imdb_from_external_ids(&none), None);
        let bad: serde_json::Value = serde_json::from_str(r#"{"imdb_id":"nope"}"#).unwrap();
        assert_eq!(imdb_from_external_ids(&bad), None);
    }

    #[test]
    fn type_mapping_default_is_movie() {
        assert_eq!(stremio_type("tv"), "series");
        assert_eq!(stremio_type("series"), "series");
        assert_eq!(stremio_type("movie"), "movie");
        assert_eq!(stremio_type(""), "movie");
    }

    #[test]
    fn is_series_type_aliases() {
        assert!(is_series_type("SERIES"));
        assert!(is_series_type(" tv "));
        assert!(is_series_type("show"));
        assert!(!is_series_type("movie"));
        assert!(!is_series_type(""));
    }
}
