//! Pluto TV source plugin — the free, ad-supported linear streaming service.
//!
//! Tauri-free port of `E:/MediaHub/src-tauri/src/plutotv.rs`. The Tauri
//! `#[tauri::command]` wrappers (`pluto_channels`, `pluto_resolve`) become plain
//! blocking functions returning `Result<_, String>`; there is no `AppState` and
//! no `spawn_blocking` (the caller's transport decides the thread, and playback
//! is handed to the app's existing player rather than a Tauri `play_url`
//! command). This module is pure HTTP — it opens no database.
//!
//! Pluto's consumer API is public and needs NO authentication and NO API key,
//! so — unlike the Twitch module — this module talks to the real endpoints
//! directly.
//!
//! Endpoints (all verified live with curl — see real responses in every field):
//!   * `https://api.pluto.tv/v2/channels`
//!       -> HTTP 200, a JSON array of ~194 channels. Each carries `_id` (the
//!          channel id), `number`, `name`, `slug`, `category`, `summary`,
//!          `logo.path`, and `stitched.urls` (a list of playable URLs).
//!   * `https://api.pluto.tv/v2/channels?start=<ISO>&stop=<ISO>`
//!       -> HTTP 200, the same array with a per-channel `timelines` array added:
//!          the EPG. Each timeline entry has `start`, `stop`, `title` and an
//!          `episode` object. The window is honoured: requesting
//!          `start=<now>` returns entries whose ranges cover the present.
//!   * The stitched HLS master URL from `stitched.urls` (a
//!       `...service-channel-stitcher-....prd.pluto.tv/stitch/hls/channel/<id>/
//!       master.m3u8?...` URL) -> HTTP 200 HLS master, BUT ONLY once the
//!       `deviceModel`/`deviceMake`/`deviceType`/`deviceVersion`/`appName`/
//!       `appVersion` query params are filled in. Left empty the shim answers
//!       HTTP 400 "empty plutotv-device-model header or deviceModel query
//!       param". [`augment_stitcher_url`] fills exactly those params.
//!
//! Honesty contract (the owner will not accept mock data):
//!   * Channel numbers come from `number` as-is. Pluto uses `0` for several
//!     "virtual"/pop-up channels — `0` is reported verbatim, never invented.
//!   * A current programme is reported ONLY when a real timeline entry covers
//!     `now` in the fetched window. When none does, `current` is `None` and the
//!     UI shows an explicit "schedule not available" state.
//!   * No `LIVE` badge is fabricated. `has_current` is true only when a genuine
//!     timeline entry covers `now`; it means "a programme is scheduled now",
//!     nothing more.
//!   * Free-text fields equal to Pluto's own placeholder `"no info available"`
//!     are reported as `None` rather than echoed as if they were real metadata.

use serde::Serialize;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The channel-list endpoint (public, unauthenticated).
const CHANNELS_URL: &str = "https://api.pluto.tv/v2/channels";

/// How far ahead of `now` the EPG window extends (seconds). The window start is
/// `now`, which is what makes `timelines` line up with the present.
const EPG_AHEAD_SECS: i64 = 6 * 60 * 60;

/// Pluto's own "we have no metadata for this" placeholder — treated as absent.
const NO_INFO: &str = "no info available";

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Time formatting (no chrono/time crate in this project)
// ---------------------------------------------------------------------------

/// Format a Unix timestamp as a UTC ISO-8601 string `YYYY-MM-DDTHH:MM:SSZ`.
/// Pure (Howard Hinnant's `civil_from_days` algorithm) — unit-tested below.
fn iso_from_unix(secs: i64) -> String {
    let days = secs.div_euclid(86400);
    let sod = secs.rem_euclid(86400);
    let (h, mi, s) = (sod / 3600, (sod % 3600) / 60, sod % 60);

    // days since 1970-01-01 -> civil date
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let y = if m <= 2 { y + 1 } else { y };

    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        y, m, d, h, mi, s
    )
}

/// Compare two ISO-8601 strings by their zero-padded datetime prefix (the first
/// 19 chars, `YYYY-MM-DDTHH:MM:SS`). Both Pluto's `start`/`stop` values and the
/// strings we generate share that fixed-width prefix, so a lexicographic
/// compare is exact and avoids a date parser. Returns `false` for short/garbled
/// input so a malformed value never wins a "current" test.
fn ts_le(a: &str, b: &str) -> bool {
    if a.len() < 19 || b.len() < 19 {
        return false;
    }
    a.as_bytes()[..19] <= b.as_bytes()[..19]
}

// ---------------------------------------------------------------------------
// Stitcher URL augmentation
// ---------------------------------------------------------------------------

/// Fill the device query params Pluto's stitcher requires. The URL embedded in
/// `/v2/channels` ships them empty, which makes the shim answer HTTP 400
/// ("empty plutotv-device-model header or deviceModel query param"); the web
/// player fills them at request time. We mimic the web client's values.
/// Non-destructive: existing params are preserved, only the device keys are
/// overwritten. Pure — unit-tested below.
fn augment_stitcher_url(raw: &str) -> String {
    let (base, query) = raw.split_once('?').unwrap_or((raw, ""));
    let mut pairs: Vec<(String, String)> = Vec::new();
    for kv in query.split('&') {
        if kv.is_empty() {
            continue;
        }
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        pairs.push((k.to_string(), v.to_string()));
    }
    let overrides = [
        ("deviceModel", "web"),
        ("deviceMake", "web"),
        ("deviceType", "web"),
        ("deviceVersion", "unknown"),
        ("appName", "web"),
        ("appVersion", "5.0.0"),
    ];
    for (k, val) in overrides {
        if let Some(p) = pairs.iter_mut().find(|(pk, _)| pk == k) {
            p.1 = val.to_string();
        } else {
            pairs.push((k.to_string(), val.to_string()));
        }
    }
    let q = pairs
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&");
    if q.is_empty() {
        base.to_string()
    } else {
        format!("{base}?{q}")
    }
}

/// Pull the `hls` entry out of a channel's `stitched.urls` array and augment it.
fn stitched_hls_url(ch: &serde_json::Value) -> Option<String> {
    let urls = ch.get("stitched")?.get("urls")?.as_array()?;
    let raw = urls
        .iter()
        .find(|u| u.get("type").and_then(|t| t.as_str()) == Some("hls"))
        .or_else(|| urls.first())
        .and_then(|u| u.get("url").and_then(|x| x.as_str()))
        .filter(|u| u.starts_with("http"))?;
    Some(augment_stitcher_url(raw))
}

// ---------------------------------------------------------------------------
// Serialized row types
// ---------------------------------------------------------------------------

/// The programme airing in a timeline slot.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct PlutoProgramme {
    pub title: String,
    /// ISO-8601 start (verbatim from Pluto).
    pub start: String,
    /// ISO-8601 stop (verbatim from Pluto).
    pub stop: String,
    /// Episode/programme description when Pluto supplies one; `None` when the
    /// field is missing or is Pluto's `"no info available"` placeholder.
    pub description: Option<String>,
}

/// One Pluto TV channel.
#[derive(Debug, Clone, Serialize)]
pub struct PlutoChannel {
    /// Pluto's `_id` — the stable handle `pluto_resolve` keys on.
    pub id: String,
    /// Channel number. `0` is reported verbatim (Pluto uses it for several
    /// virtual channels); it is never replaced with a guessed number.
    pub number: i64,
    pub name: String,
    pub slug: String,
    pub category: Option<String>,
    pub summary: Option<String>,
    pub logo: Option<String>,
    /// The playable HLS master URL (device params filled). `None` when the
    /// channel exposes no stitched stream.
    pub stream_url: Option<String>,
    /// The programme airing now — only when a real timeline entry covers `now`.
    pub current: Option<PlutoProgramme>,
    /// True iff `current` is `Some`. Grounded in a fetched timeline entry; not a
    /// fabricated network "live" flag.
    pub has_current: bool,
}

/// Result of resolving a chosen channel to a playable URL.
#[derive(Debug, Clone, Serialize)]
pub struct PlutoResolve {
    pub id: String,
    pub name: String,
    pub logo: Option<String>,
    /// The playable HLS master URL, when the channel exposes one.
    pub play_url: Option<String>,
    /// Honest reason the channel is not playable, when it isn't.
    pub error: Option<String>,
}

// ---------------------------------------------------------------------------
// HTTP fetch
// ---------------------------------------------------------------------------

fn http_client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent("GalaHub/0.1 (+https://github.com)")
        .build()
        .map_err(|e| format!("pluto http client: {e}"))
}

/// Fetch the channel list. When `epg` is set, the request window is
/// `[now, now + EPG_AHEAD_SECS]` so each channel's `timelines` include the
/// currently-airing slot.
fn fetch_channels(epg: bool) -> Result<Vec<PlutoChannel>, String> {
    let url = if epg {
        let start = iso_from_unix(now_secs());
        let stop = iso_from_unix(now_secs() + EPG_AHEAD_SECS);
        format!("{CHANNELS_URL}?start={start}&stop={stop}")
    } else {
        CHANNELS_URL.to_string()
    };

    let client = http_client()?;
    let resp = client
        .get(&url)
        .send()
        .map_err(|e| format!("Pluto TV request failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("Pluto TV channels: HTTP {}", resp.status()));
    }
    let arr: Vec<serde_json::Value> = resp
        .json()
        .map_err(|e| format!("Pluto TV returned unparseable JSON: {e}"))?;

    let now = iso_from_unix(now_secs());
    Ok(arr.iter().filter_map(|ch| parse_channel(ch, &now)).collect())
}

/// A trimmed non-empty string field, or `None`. Filters Pluto's `"no info
/// available"` placeholder so the UI can show a real "not available" state
/// instead of echoing a fake-looking value.
fn text_field(v: &serde_json::Value, key: &str) -> Option<String> {
    let s = v.get(key)?.as_str()?.trim();
    if s.is_empty() || s.eq_ignore_ascii_case(NO_INFO) {
        None
    } else {
        Some(s.to_string())
    }
}

/// Parse one channel object. Returns `None` only when a channel has no usable
/// id/name (which would make it unplayable and unresolvable anyway).
fn parse_channel(ch: &serde_json::Value, now: &str) -> Option<PlutoChannel> {
    let id = ch.get("_id").and_then(|x| x.as_str()).filter(|s| !s.is_empty())?.to_string();
    let name = ch.get("name").and_then(|x| x.as_str()).map(|s| s.trim().to_string()).filter(|s| !s.is_empty())?;
    let slug = ch.get("slug").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let number = ch.get("number").and_then(|x| x.as_i64()).unwrap_or(0);
    let category = text_field(ch, "category");
    let summary = text_field(ch, "summary");
    let logo = ch
        .get("logo")
        .and_then(|l| l.get("path"))
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let stream_url = stitched_hls_url(ch);
    let current = current_programme(ch.get("timelines"), now);

    Some(PlutoChannel {
        id,
        number,
        name,
        slug,
        category,
        summary,
        logo,
        stream_url,
        has_current: current.is_some(),
        current,
    })
}

/// The timeline entry whose `[start, stop]` range contains `now`, if any.
/// Returns `None` when there are no timelines or none covers the present — the
/// UI must then say "schedule not available", never invent a programme.
fn current_programme(timelines: Option<&serde_json::Value>, now: &str) -> Option<PlutoProgramme> {
    let entries = timelines?.as_array()?;
    for t in entries {
        let start = t.get("start").and_then(|x| x.as_str()).unwrap_or("");
        let stop = t.get("stop").and_then(|x| x.as_str()).unwrap_or("");
        if ts_le(start, now) && ts_le(now, stop) {
            // A covering slot with no usable title is SKIPPED (we cannot show a
            // programme we can't name) — keep scanning for a later covering slot
            // instead of aborting the whole lookup with `?`.
            let title = match t
                .get("title")
                .and_then(|x| x.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
            {
                Some(title) => title,
                None => continue,
            };
            let description = t
                .get("episode")
                .and_then(|e| e.get("description"))
                .and_then(|x| x.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case(NO_INFO));
            return Some(PlutoProgramme {
                title,
                start: start.to_string(),
                stop: stop.to_string(),
                description,
            });
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Public API (plain functions — Tauri commands removed)
// ---------------------------------------------------------------------------

/// List every Pluto TV channel with its logo, number and — when the EPG window
/// covers the present — the currently-airing programme.
///
/// Blocking network call (30s timeout); run it off the UI thread.
pub fn pluto_channels() -> Result<Vec<PlutoChannel>, String> {
    fetch_channels(true)
}

/// Resolve a chosen channel id to a playable HLS URL. The UI then hands that
/// URL to the player. Returns an honest `error` when the channel exists but
/// exposes no stitched stream, or when the id is unknown.
pub fn pluto_resolve(channel_id: &str) -> Result<PlutoResolve, String> {
    let id = channel_id.trim();
    let channels = fetch_channels(false)?;
    let ch = channels
        .into_iter()
        .find(|c| c.id == id)
        .ok_or_else(|| format!("Pluto TV channel {id} not found"))?;
    let error = if ch.stream_url.is_none() {
        Some("This channel exposes no stitched stream (it may be an on-demand or office-only channel).".to_string())
    } else {
        None
    };
    Ok(PlutoResolve {
        id: ch.id,
        name: ch.name,
        logo: ch.logo,
        play_url: ch.stream_url,
        error,
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn iso_from_unix_formats_utc() {
        assert_eq!(iso_from_unix(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso_from_unix(1_700_000_000), "2023-11-14T22:13:20Z");
        // A leap day round-trips (2000-02-29 is a real leap day).
        assert_eq!(iso_from_unix(951_782_400), "2000-02-29T00:00:00Z");
    }

    #[test]
    fn augment_fills_device_params_and_keeps_existing() {
        let raw = "https://x/stitch/master.m3u8?deviceModel=&deviceLat=51.5100&sid=abc";
        let out = augment_stitcher_url(raw);
        assert!(out.contains("deviceModel=web"), "{out}");
        assert!(out.contains("deviceMake=web"));
        assert!(out.contains("appVersion=5.0.0"));
        // Existing params survive untouched.
        assert!(out.contains("deviceLat=51.5100"));
        assert!(out.contains("sid=abc"));
    }

    #[test]
    fn augment_adds_missing_params() {
        let out = augment_stitcher_url("https://x/m.m3u8?a=1");
        assert!(out.contains("a=1"));
        assert!(out.contains("deviceType=web"));
    }

    #[test]
    fn ts_le_compares_datetime_prefix() {
        assert!(ts_le("2026-12-15T22:41:33.000Z", "2026-12-15T23:36:08Z"));
        assert!(ts_le("2026-12-15T23:36:00.000Z", "2026-12-15T23:36:08Z"));
        assert!(!ts_le("2026-12-16T00:25:33.000Z", "2026-12-15T23:36:08Z"));
        // Malformed short input never wins.
        assert!(!ts_le("bad", "2026-12-15T23:36:08Z"));
    }

    #[test]
    fn current_programme_picks_the_slot_covering_now() {
        let times = json!([
            {"start":"2026-12-15T22:41:33.000Z","stop":"2026-12-16T00:25:33.000Z","title":"Bad Teacher",
             "episode":{"description":"A foul-mouthed teacher."}},
            {"start":"2026-12-16T00:25:33.000Z","stop":"2026-12-16T02:00:48.000Z","title":"30 Minutes or Less",
             "episode":{"description":"no info available"}}
        ]);
        let now = "2026-12-15T23:36:08Z";
        let cur = current_programme(Some(&times), now).unwrap();
        assert_eq!(cur.title, "Bad Teacher");
        assert_eq!(cur.description.as_deref(), Some("A foul-mouthed teacher."));
        // The second slot is in the future -> not "current" now.
        assert_eq!(current_programme(Some(&times), "2026-12-16T01:00:00Z").unwrap().title, "30 Minutes or Less");
        // "no info available" description is dropped, not echoed.
        let later = current_programme(Some(&times), "2026-12-16T01:00:00Z").unwrap();
        assert_eq!(later.description, None);
    }

    #[test]
    fn current_programme_is_none_when_nothing_covers_now() {
        let times = json!([
            {"start":"2026-12-15T00:00:00.000Z","stop":"2026-12-15T20:59:03.000Z","title":"Pluto TV Movies",
             "episode":{"description":"no info available"}}
        ]);
        // Now is past the only slot's stop -> honest None, not a fabricated pick.
        assert!(current_programme(Some(&times), "2026-12-15T23:36:08Z").is_none());
        // No timelines at all -> also None.
        assert!(current_programme(None, "2026-12-15T23:36:08Z").is_none());
    }

    #[test]
    fn parse_channel_maps_real_fields_and_augments_url() {
        let ch = json!({
            "_id": "5ad8d3a31b95267e225e4e09",
            "number": 1,
            "name": "Pluto TV Movies",
            "slug": "pluto-tv-movies-gb-1",
            "category": "Movies",
            "summary": "Movie lovers' one-stop shop.",
            "logo": {"path": "https://images.pluto.tv/channels/x/logo.png"},
            "stitched": {"urls": [{"type": "hls", "url": "https://x/stitch/master.m3u8?deviceModel="}]},
            "timelines": [{"start":"2026-12-15T22:41:33.000Z","stop":"2026-12-16T00:25:33.000Z","title":"Bad Teacher","episode":{}}]
        });
        let c = parse_channel(&ch, "2026-12-15T23:36:08Z").unwrap();
        assert_eq!(c.id, "5ad8d3a31b95267e225e4e09");
        assert_eq!(c.number, 1);
        assert_eq!(c.name, "Pluto TV Movies");
        assert_eq!(c.category.as_deref(), Some("Movies"));
        assert_eq!(c.logo.as_deref(), Some("https://images.pluto.tv/channels/x/logo.png"));
        assert!(c.stream_url.as_deref().unwrap().contains("deviceModel=web"));
        assert!(c.has_current);
        assert_eq!(c.current.unwrap().title, "Bad Teacher");
    }

    #[test]
    fn parse_channel_reports_number_zero_verbatim_and_missing_summary_as_none() {
        let ch = json!({
            "_id": "abc", "number": 0, "name": "Pluto TV Inside+", "slug": "x",
            "summary": "no info available"
        });
        let c = parse_channel(&ch, "2026-12-15T23:36:08Z").unwrap();
        assert_eq!(c.number, 0, "0 is a real Pluto channel number, reported as-is");
        assert_eq!(c.summary, None, "'no info available' is not echoed as data");
        assert!(c.stream_url.is_none());
        assert!(!c.has_current);
    }

    // --- Added parser tests (M4 port) -------------------------------------

    #[test]
    fn parse_channel_rejects_missing_id_or_name() {
        // No `_id` -> dropped (unplayable/unresolvable).
        assert!(parse_channel(&json!({"name": "X"}), "2026-12-15T23:36:08Z").is_none());
        // Empty `_id` -> dropped.
        assert!(parse_channel(&json!({"_id": "", "name": "X"}), "2026-12-15T23:36:08Z").is_none());
        // Whitespace-only name -> dropped.
        assert!(parse_channel(&json!({"_id": "a", "name": "   "}), "2026-12-15T23:36:08Z").is_none());
        // No `name` at all -> dropped.
        assert!(parse_channel(&json!({"_id": "a"}), "2026-12-15T23:36:08Z").is_none());
    }

    #[test]
    fn parse_channel_defaults_absent_fields() {
        let ch = json!({"_id": "only", "name": "Bare"});
        let c = parse_channel(&ch, "2026-12-15T23:36:08Z").unwrap();
        assert_eq!(c.number, 0, "absent number defaults to 0 (reported verbatim)");
        assert_eq!(c.slug, "");
        assert_eq!(c.category, None);
        assert_eq!(c.summary, None);
        assert_eq!(c.logo, None);
        assert!(c.stream_url.is_none());
        assert!(!c.has_current);
        assert!(c.current.is_none());
    }

    #[test]
    fn stitched_hls_url_prefers_hls_and_requires_http() {
        // Picks the `hls` entry, not merely the first.
        let ch = json!({"stitched": {"urls": [
            {"type": "dash", "url": "https://x/dash.mpd"},
            {"type": "hls", "url": "https://x/master.m3u8?deviceModel="}
        ]}});
        let u = stitched_hls_url(&ch).unwrap();
        assert!(u.starts_with("https://x/master.m3u8?"));
        assert!(u.contains("deviceModel=web"));

        // Falls back to the first entry when no `hls` type is present, but only
        // if it is http(s).
        let ch2 = json!({"stitched": {"urls": [{"type": "other", "url": "https://x/a.m3u8"}]}});
        assert!(stitched_hls_url(&ch2).is_some());

        // A non-http first entry (and no hls) yields None.
        let ch3 = json!({"stitched": {"urls": [{"type": "other", "url": "ftp://x/a"}]}});
        assert!(stitched_hls_url(&ch3).is_none());

        // No stitched/urls at all -> None.
        assert!(stitched_hls_url(&json!({})).is_none());
    }

    #[test]
    fn text_field_trims_and_filters_placeholder() {
        let v = json!({"a": "  hi  ", "b": "no info available", "c": "NO INFO AVAILABLE", "d": ""});
        assert_eq!(text_field(&v, "a").as_deref(), Some("hi"));
        assert_eq!(text_field(&v, "b"), None);
        assert_eq!(text_field(&v, "c"), None);
        assert_eq!(text_field(&v, "d"), None);
        assert_eq!(text_field(&v, "missing"), None);
    }

    #[test]
    fn current_programme_skips_slot_without_title(/* A3-02 */) {
        // A covering slot with no usable title is SKIPPED (cannot fabricate),
        // and a later covering slot with a real title IS returned — the lookup
        // must not abort to None because an earlier covering slot was unnamed.
        let times = json!([
            {"start":"2026-12-15T22:00:00.000Z","stop":"2026-12-16T00:00:00.000Z","title":""},
            {"start":"2026-12-15T22:00:00.000Z","stop":"2026-12-16T00:00:00.000Z","title":"Real"}
        ]);
        let cur = current_programme(Some(&times), "2026-12-15T23:00:00Z").unwrap();
        assert_eq!(cur.title, "Real");
        // Whitespace-only title is treated the same way.
        let ws = json!([
            {"start":"2026-12-15T22:00:00.000Z","stop":"2026-12-16T00:00:00.000Z","title":"   "},
            {"start":"2026-12-15T22:00:00.000Z","stop":"2026-12-16T00:00:00.000Z","title":"Later"}
        ]);
        assert_eq!(current_programme(Some(&ws), "2026-12-15T23:00:00Z").unwrap().title, "Later");
        // When NO covering slot has a usable title, the honest result is None.
        let none = json!([
            {"start":"2026-12-15T22:00:00.000Z","stop":"2026-12-16T00:00:00.000Z","title":""}
        ]);
        assert!(current_programme(Some(&none), "2026-12-15T23:00:00Z").is_none());
    }
}
