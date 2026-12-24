//! Cinejoy source plugin (cinejoy.pk) — browser-free resolve via the sealed gateway.
//!
//! Tauri-free port of `E:/MediaHub/src-tauri/src/cinejoy.rs`. Only the HTTP-only
//! resolver is ported: lane list (`api.wing.st/servers`), title-URL build, the
//! sealed exchange (seal via `enc-dec.app/api/enc-cinejoy`, POST to
//! `api.wing.st/g`, unseal via `dec-cinejoy`) and the ad-URL guard. The Tauri
//! commands `cinejoy_play` / `cinejoy_download` need mpv + the download queue
//! and are deferred to MP3/P8; the UI page is SRC4.
//!
//! Cinejoy's resolver (`https://api.wing.st`) does NOT speak plain HTTP: the
//! request URL is *sealed* (ECDH P-256 + AES-GCM, HKDF dirs `c2s`/`s2c`, done
//! in-browser by the site's `crush.wasm`) before it is POSTed to
//! `https://api.wing.st/g`, and the reply comes back sealed too. Rather than
//! re-implement the WASM crypto, we delegate the seal/unseal to the public
//! oracle the working reference uses (`https://enc-dec.app/api/enc-cinejoy` /
//! `dec-cinejoy`), which the research snapshot verified live for Inception
//! TMDB 27205 (see `docs/SOURCE-RESEARCH-20261222.md`, section CINEJOY).
//!
//! Verified flow (probed live 2026-12-22, all HTTP 200):
//!   1. `GET https://api.wing.st/servers` -> lane list (Light/Lisbon/Nebula/
//!      Sirius/Polaris).
//!   2. Build title URL `https://api.wing.st/?title=&type=movie|series&year=&
//!      imdb=&tmdb=&server=&season=&episode=`.
//!   3. `GET enc-dec.app/api/enc-cinejoy?url=<url-encoded title URL>` ->
//!      `{status, result:{data:<base64url sealed body>, state:{...}}}`.
//!   4. `POST https://api.wing.st/g` with the decoded sealed body ->
//!      sealed reply bytes.
//!   5. `POST enc-dec.app/api/dec-cinejoy` `{text:<base64url reply>, state}` ->
//!      `{status, result:{data:{stream:[{type,id,playlist,captions},…]}}}`.
//!   6. The `playlist` is a DIRECT HLS manifest URL (verified: `GET` returns
//!      200 `#EXTM3U` with a browser UA, no Referer required), so mpv/yt-dlp
//!      can load it straight — no manifest-text shim is needed (unlike NEPU).
//!
//! HONESTY: no endpoints or results are fabricated. Every network step reports
//! the real HTTP status on failure. The sealed scheme can rotate and
//! enc-dec.app is a third-party dependency — a failure there is surfaced
//! verbatim, never masked.

use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::adblock::ad_url_marker;

/// Browser UA. Required by `enc-dec.app` (a bare client UA is answered with
/// 403) and is the UA mpv/yt-dlp send to the CDN.
pub const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/137.0.0.0 Safari/537.36";
/// Origin/Referer the site itself sends to the gateway + oracle.
const ORIGIN: &str = "https://cinejoy.pk";
const SITE: &str = "https://cinejoy.pk/";
/// Title-request base (step 2).
const TITLE_BASE: &str = "https://api.wing.st/";
/// Lane list (step 1).
const LANES_URL: &str = "https://api.wing.st/servers";
/// Sealed gateway (step 4).
const GATEWAY_URL: &str = "https://api.wing.st/g";
/// Public seal/unseal oracle (steps 3 & 5).
const ENC_URL: &str = "https://enc-dec.app/api/enc-cinejoy";
const DEC_URL: &str = "https://enc-dec.app/api/dec-cinejoy";

/// The `Referer` the CDN expects with playback (the site root).
pub fn referer() -> &'static str {
    SITE
}

/// mpv `http-header-fields` value for a Cinejoy playlist.
pub fn mpv_header_fields() -> String {
    mpv_header_fields_for(SITE)
}

/// mpv `http-header-fields` value for a playlist whose playback `Referer` is
/// `referer` (the resolved site root, which honours a prefs domain override).
/// [`mpv_header_fields`] delegates here with the build default [`SITE`].
pub fn mpv_header_fields_for(referer: &str) -> String {
    format!("Referer: {referer},User-Agent: {UA}")
}

/// The site Origin/Referer to send to the gateway + oracle for a resolve: the
/// override (trimmed, with an `https://` scheme if none, no trailing slash) when
/// one is set, else the build default [`ORIGIN`]. Pure.
fn normalize_origin(origin: Option<&str>) -> String {
    match origin.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => {
            let s = s.trim_end_matches('/');
            if s.starts_with("http://") || s.starts_with("https://") {
                s.to_string()
            } else {
                format!("https://{s}")
            }
        }
        None => ORIGIN.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Serializable payloads (UI contract)
// ---------------------------------------------------------------------------

/// One streaming lane advertised by `api.wing.st/servers`.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct CinejoyLane {
    pub name: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub description: String,
    /// Regional flag image URL the site shows next to the lane.
    #[serde(default)]
    pub language: String,
    /// The lane advertises a (possibly inflated) 4K tier.
    #[serde(rename = "4k", default)]
    pub four_k: bool,
}

/// A subtitle track attached to a stream.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct CinejoyCaption {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub language: String,
    pub url: String,
}

/// One decrypted stream entry. `kind` is the wire `type` (`"hls"`).
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct CinejoyStream {
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub id: String,
    /// Direct HLS manifest URL — loadable by mpv/yt-dlp as-is.
    pub playlist: String,
    #[serde(default)]
    pub captions: Vec<CinejoyCaption>,
}

/// The result of resolving a title: the chosen playable manifest plus every
/// stream/caption returned, so the UI can offer an honest picker.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct CinejoyResolved {
    pub title: String,
    #[serde(rename = "type", default)]
    pub media_type: String,
    pub server: String,
    /// The primary playlist URL (== `streams[0].playlist`).
    pub playlist: String,
    #[serde(default)]
    pub streams: Vec<CinejoyStream>,
    #[serde(default)]
    pub captions: Vec<CinejoyCaption>,
    /// `Referer`/origin to send to the CDN with playback (the site root).
    pub referer: String,
}

/// The inputs of a resolve: title + identifiers + lane + (for series) season/
/// episode. Mirrors the query parameters of the title URL (step 2).
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct CinejoyQuery {
    pub title: String,
    /// `"movie"` (default) or `"series"`.
    #[serde(rename = "type", default)]
    pub media_type: String,
    /// Lane name from [`CinejoyLane::name`]; empty = first available lane.
    #[serde(default)]
    pub server: String,
    #[serde(default)]
    pub year: String,
    #[serde(default)]
    pub imdb: String,
    #[serde(default)]
    pub tmdb: String,
    #[serde(default)]
    pub season: String,
    #[serde(default)]
    pub episode: String,
}

// ---------------------------------------------------------------------------
// Pure helpers (unit-tested)
// ---------------------------------------------------------------------------

/// Percent-encode a URL component, keeping only RFC 3986 unreserved bytes.
fn enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Normalize the media type: empty -> `movie`; anything else must be a known
/// value so a typo never silently resolves the wrong kind.
fn norm_media_type(s: &str) -> Result<&'static str, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "" | "movie" | "film" => Ok("movie"),
        "series" | "tv" | "show" => Ok("series"),
        other => Err(format!("media type must be 'movie' or 'series', got '{other}'")),
    }
}

/// Build the title-request URL (step 2) from a [`CinejoyQuery`].
///
/// `title` is required. `type` defaults to `movie`. `season`/`episode` are
/// appended only for a series (matching the site's own movie-vs-tv URL shapes).
/// Every value is percent-encoded.
pub fn build_title_url(q: &CinejoyQuery) -> Result<String, String> {
    let title = q.title.trim();
    if title.is_empty() {
        return Err("title is required".into());
    }
    let ty = norm_media_type(&q.media_type)?;
    let mut url = format!(
        "{TITLE_BASE}?title={}&type={}&year={}&imdb={}&tmdb={}&server={}",
        enc(title),
        ty,
        enc(q.year.trim()),
        enc(q.imdb.trim()),
        enc(q.tmdb.trim()),
        enc(q.server.trim()),
    );
    if ty == "series" {
        url.push_str(&format!(
            "&season={}&episode={}",
            enc(q.season.trim()),
            enc(q.episode.trim())
        ));
    }
    Ok(url)
}

/// Parse the `api.wing.st/servers` reply (step 1).
pub fn parse_servers(v: &Value) -> Result<Vec<CinejoyLane>, String> {
    let arr = v
        .get("servers")
        .and_then(|x| x.as_array())
        .ok_or_else(|| "servers reply missing 'servers' array".to_string())?;
    let mut out = Vec::new();
    for s in arr {
        let name = s.get("name").and_then(|x| x.as_str()).unwrap_or("").trim();
        if name.is_empty() {
            continue;
        }
        out.push(CinejoyLane {
            name: name.to_string(),
            status: s.get("status").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            description: s.get("description").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            language: s.get("language").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            four_k: s.get("4k").and_then(|x| x.as_bool()).unwrap_or(false),
        });
    }
    if out.is_empty() {
        return Err("servers reply contained no usable lanes".into());
    }
    Ok(out)
}

/// Parse the `enc-cinejoy` reply (step 3): `{status,result:{data,state}}`.
/// Returns the base64url sealed body and the opaque `state` to echo back at
/// decrypt time.
pub fn parse_enc(v: &Value) -> Result<(String, Value), String> {
    let status = v.get("status").and_then(|x| x.as_i64()).unwrap_or(0);
    if status != 200 {
        return Err(format!(
            "enc-cinejoy oracle returned status {status} ({})",
            v.get("error").and_then(|e| e.as_str()).unwrap_or("no error field")
        ));
    }
    let result = v
        .get("result")
        .ok_or_else(|| "enc-cinejoy reply missing 'result'".to_string())?;
    let data = result
        .get("data")
        .and_then(|x| x.as_str())
        .ok_or_else(|| "enc-cinejoy 'result.data' missing".to_string())?
        .trim()
        .to_string();
    if data.is_empty() {
        return Err("enc-cinejoy returned an empty sealed body".into());
    }
    let state = result
        .get("state")
        .cloned()
        .ok_or_else(|| "enc-cinejoy 'result.state' missing".to_string())?;
    Ok((data, state))
}

/// Parse the `dec-cinejoy` reply (step 5) into stream entries. Tolerant of the
/// several nesting shapes the oracle has used: it looks for a `stream` array
/// at `/result/data/stream`, `/result/stream`, `/data/stream` or `/stream`.
pub fn parse_dec(v: &Value) -> Result<Vec<CinejoyStream>, String> {
    let status = v.get("status").and_then(|x| x.as_i64()).unwrap_or(0);
    if status != 200 {
        return Err(format!(
            "dec-cinejoy oracle returned status {status} ({})",
            v.get("error").and_then(|e| e.as_str()).unwrap_or("no error field")
        ));
    }
    let arr = ["/result/data/stream", "/result/stream", "/data/stream", "/stream"]
        .iter()
        .find_map(|p| v.pointer(p).and_then(|x| x.as_array()))
        .ok_or_else(|| "dec-cinejoy reply contained no 'stream' array".to_string())?;
    let mut out = Vec::new();
    for s in arr {
        let playlist = s
            .get("playlist")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if playlist.is_empty() {
            continue;
        }
        let captions = s
            .get("captions")
            .and_then(|x| x.as_array())
            .map(|cs| {
                cs.iter()
                    .filter_map(|c| {
                        let url = c.get("url").and_then(|x| x.as_str())?.to_string();
                        Some(CinejoyCaption {
                            id: c.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                            language: c
                                .get("language")
                                .and_then(|x| x.as_str())
                                .unwrap_or("")
                                .to_string(),
                            url,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        out.push(CinejoyStream {
            kind: s.get("type").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            id: s.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            playlist,
            captions,
        });
    }
    if out.is_empty() {
        return Err("dec-cinejoy reply contained no playable stream".into());
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// base64url (no padding) — the seal exchange's wire encoding
// ---------------------------------------------------------------------------

fn b64url_encode(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(T[((n >> 6) & 63) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(T[(n & 63) as usize] as char);
        }
    }
    out
}

fn b64url_decode(s: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut acc: u32 = 0;
    let mut nbits: u32 = 0;
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            b'\n' | b'\r' | b' ' | b'=' => continue,
            _ => return Err(format!("invalid base64url byte 0x{c:02x}")),
        } as u32;
        acc = (acc << 6) | v;
        nbits += 6;
        if nbits >= 8 {
            nbits -= 8;
            out.push((acc >> nbits) as u8);
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// HTTP (blocking reqwest)
// ---------------------------------------------------------------------------

/// One shared blocking HTTP client for the whole process: a single connection
/// pool + TLS session reused across every resolve (rather than a fresh client
/// per call). Built lazily and memoized.
static CLIENT: OnceLock<Client> = OnceLock::new();

fn client() -> Result<&'static Client, String> {
    if let Some(c) = CLIENT.get() {
        return Ok(c);
    }
    let built = Client::builder()
        .timeout(Duration::from_secs(60))
        .connect_timeout(Duration::from_secs(20))
        .user_agent(UA)
        .build()
        .map_err(|e| format!("http client: {e}"))?;
    // A racing initializer may win; both build identical clients, so either is
    // fine — return whatever ended up stored.
    let _ = CLIENT.set(built);
    CLIENT
        .get()
        .ok_or_else(|| "http client unavailable".to_string())
}

/// How long the lane list is reused before re-hitting `api.wing.st/servers`.
const LANES_TTL: Duration = Duration::from_secs(300);

/// Short-lived cache of the lane list so an unparameterised resolve does not
/// re-fetch `/servers` on every call.
static LANES_CACHE: Mutex<Option<(Instant, Vec<CinejoyLane>)>> = Mutex::new(None);

/// `fetch_lanes` with a brief memo so repeated resolves reuse the lane list.
fn fetch_servers_cached() -> Result<Vec<CinejoyLane>, String> {
    {
        let g = LANES_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, lanes)) = g.as_ref() {
            if at.elapsed() < LANES_TTL {
                return Ok(lanes.clone());
            }
        }
    }
    let lanes = fetch_lanes()?;
    {
        let mut g = LANES_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        *g = Some((Instant::now(), lanes.clone()));
    }
    Ok(lanes)
}

/// The site's own browser headers (Origin/Referer + UA) — required by the
/// oracle and sent to the gateway. `origin` is the site root (no trailing
/// slash, e.g. `https://cinejoy.pk`); the `Referer` carries a trailing slash,
/// matching the build default. [`ORIGIN`] for the default.
fn site_headers(origin: &str) -> [(&'static str, String); 3] {
    let referer = format!("{origin}/");
    [
        ("Accept", "*/*".to_string()),
        ("Origin", origin.to_string()),
        ("Referer", referer),
    ]
}

fn http_error(what: &str, status: reqwest::StatusCode) -> String {
    format!("{what}: HTTP {}", status.as_u16())
}

/// List Cinejoy's streaming lanes (Light/Lisbon/Nebula/Sirius/Polaris) with
/// their advertised 4K tier. Live from `api.wing.st/servers`. Blocking; call
/// from a worker thread. (`cinejoy_lanes` command in the Tauri app.)
pub fn fetch_lanes() -> Result<Vec<CinejoyLane>, String> {
    let c = client()?;
    let mut rq = c.get(LANES_URL);
    for (k, v) in site_headers(ORIGIN) {
        rq = rq.header(k, v);
    }
    let resp = rq.send().map_err(|e| format!("fetch lanes: {e}"))?;
    if !resp.status().is_success() {
        return Err(http_error("fetch lanes", resp.status()));
    }
    let v: Value = resp.json().map_err(|e| format!("parse lanes: {e}"))?;
    parse_servers(&v)
}

/// Resolve a whole title through the sealed gateway (steps 2-6 of the module
/// doc). Blocking; call from `spawn_blocking` / a worker thread.
pub fn resolve_query(q: &CinejoyQuery) -> Result<CinejoyResolved, String> {
    resolve_query_with_origin(q, None)
}

/// Like [`resolve_query`] but overrides the site Origin/Referer with `origin`
/// (a prefs domain override; a bare host or a full URL, else the build default
/// [`ORIGIN`]). The API + oracle hosts (`api.wing.st`, `enc-dec.app`) are fixed;
/// only the site Origin/Referer the gateway expects changes. Blocking.
pub fn resolve_query_with_origin(
    q: &CinejoyQuery,
    origin: Option<&str>,
) -> Result<CinejoyResolved, String> {
    let origin = normalize_origin(origin);
    let site = format!("{origin}/");
    // Default the lane to the first advertised one when the caller left it out.
    let server = if q.server.trim().is_empty() {
        fetch_servers_cached()?
            .into_iter()
            .find(|l| l.status.eq_ignore_ascii_case("ok") || l.status.is_empty())
            .map(|l| l.name)
            .ok_or_else(|| "no Cinejoy lane available".to_string())?
    } else {
        q.server.trim().to_string()
    };
    let mut q = q.clone();
    q.server = server.clone();

    let title_url = build_title_url(&q)?;
    let media_type = norm_media_type(&q.media_type)?.to_string();
    let c = client()?;

    // Step 3: seal the title URL via the oracle.
    let enc_ep = format!("{ENC_URL}?url={}", enc(&title_url));
    let mut rq = c.get(&enc_ep);
    for (k, v) in site_headers(&origin) {
        rq = rq.header(k, v);
    }
    let resp = rq.send().map_err(|e| format!("enc-cinejoy request: {e}"))?;
    if !resp.status().is_success() {
        return Err(http_error("enc-cinejoy request", resp.status()));
    }
    let enc_json: Value = resp.json().map_err(|e| format!("parse enc-cinejoy: {e}"))?;
    let (sealed_b64, state) = parse_enc(&enc_json)?;
    let sealed_body = b64url_decode(&sealed_b64)?;

    // Step 4: POST the sealed body to the gateway.
    let mut rq = c
        .post(GATEWAY_URL)
        .header("Content-Type", "application/octet-stream")
        .body(sealed_body);
    for (k, v) in site_headers(&origin) {
        rq = rq.header(k, v);
    }
    let resp = rq.send().map_err(|e| format!("gateway request: {e}"))?;
    if !resp.status().is_success() {
        return Err(http_error("gateway request", resp.status()));
    }
    let sealed_reply = resp.bytes().map_err(|e| format!("read gateway reply: {e}"))?;
    if sealed_reply.is_empty() {
        return Err("gateway returned an empty sealed reply".into());
    }

    // Step 5: unseal the reply via the oracle.
    let dec_body = serde_json::json!({
        "text": b64url_encode(&sealed_reply),
        "state": state,
    });
    let mut rq = c.post(DEC_URL).json(&dec_body);
    for (k, v) in site_headers(&origin) {
        rq = rq.header(k, v);
    }
    let resp = rq.send().map_err(|e| format!("dec-cinejoy request: {e}"))?;
    if !resp.status().is_success() {
        return Err(http_error("dec-cinejoy request", resp.status()));
    }
    let dec_json: Value = resp.json().map_err(|e| format!("parse dec-cinejoy: {e}"))?;
    let streams = parse_dec(&dec_json)?;

    let primary = streams[0].clone();
    let captions = primary.captions.clone();
    let playlist = primary.playlist.clone();

    // MPV-side guard: never hand mpv an ad/tracking manifest URL.
    if let Some(m) = ad_url_marker(&playlist) {
        return Err(format!(
            "refusing ad/tracking manifest URL (matched '{m}'): {playlist}"
        ));
    }

    Ok(CinejoyResolved {
        title: q.title.trim().to_string(),
        media_type,
        server,
        playlist,
        streams,
        captions,
        referer: site,
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn q(f: impl FnOnce(&mut CinejoyQuery)) -> CinejoyQuery {
        let mut q = CinejoyQuery {
            title: "Inception".into(),
            media_type: "movie".into(),
            server: "Polaris".into(),
            year: "2010".into(),
            imdb: "tt1375666".into(),
            tmdb: "27205".into(),
            ..Default::default()
        };
        f(&mut q);
        q
    }

    #[test]
    fn build_movie_url_omits_season_episode() {
        let u = build_title_url(&q(|_| {})).unwrap();
        assert!(u.starts_with("https://api.wing.st/?title=Inception&type=movie"));
        assert!(u.contains("&tmdb=27205"));
        assert!(u.contains("&server=Polaris"));
        assert!(!u.contains("season"));
        assert!(!u.contains("episode"));
    }

    #[test]
    fn build_series_url_includes_season_episode() {
        let u = build_title_url(&q(|q| {
            q.media_type = "series".into();
            q.season = "1".into();
            q.episode = "2".into();
        }))
        .unwrap();
        assert!(u.contains("&type=series"));
        assert!(u.contains("&season=1"));
        assert!(u.contains("&episode=2"));
    }

    #[test]
    fn build_url_percent_encodes_title() {
        let u = build_title_url(&q(|q| q.title = "Game of Thrones".into())).unwrap();
        assert!(u.contains("title=Game%20of%20Thrones"));
        assert!(!u.contains(' '));
    }

    #[test]
    fn empty_title_is_rejected() {
        assert!(build_title_url(&q(|q| q.title = "  ".into())).is_err());
    }

    #[test]
    fn bad_media_type_is_rejected() {
        assert!(build_title_url(&q(|q| q.media_type = "banana".into())).is_err());
        // Empty and aliases are normalized.
        assert_eq!(norm_media_type("").unwrap(), "movie");
        assert_eq!(norm_media_type("TV").unwrap(), "series");
    }

    #[test]
    fn parse_servers_reads_the_live_shape() {
        // Verbatim (trimmed) `api.wing.st/servers` reply, probed live.
        let v: Value = serde_json::from_str(
            r#"{"servers":[
                {"name":"Light","status":"ok","language":"https://flagsapi.com/US/flat/64.png","description":"","4k":true},
                {"name":"Nebula","status":"ok","language":"https://flagsapi.com/US/flat/64.png","description":"","4k":false}
            ]}"#,
        )
        .unwrap();
        let lanes = parse_servers(&v).unwrap();
        assert_eq!(lanes.len(), 2);
        assert_eq!(lanes[0].name, "Light");
        assert!(lanes[0].four_k);
        assert_eq!(lanes[1].name, "Nebula");
        assert!(!lanes[1].four_k);
    }

    #[test]
    fn parse_servers_errors_without_array() {
        let v: Value = serde_json::from_str("{}").unwrap();
        assert!(parse_servers(&v).is_err());
    }

    #[test]
    fn parse_servers_skips_nameless_lanes() {
        let v: Value =
            serde_json::from_str(r#"{"servers":[{"name":"  ","status":"ok"},{"name":"Lisbon"}]}"#)
                .unwrap();
        let lanes = parse_servers(&v).unwrap();
        assert_eq!(lanes.len(), 1);
        assert_eq!(lanes[0].name, "Lisbon");
        assert_eq!(lanes[0].status, "");
    }

    #[test]
    fn parse_enc_extracts_data_and_state() {
        let v: Value = serde_json::from_str(
            r#"{"status":200,"result":{"data":"AgIEqAdK","state":{"responseKey":"k","aad":"a"}}}"#,
        )
        .unwrap();
        let (data, state) = parse_enc(&v).unwrap();
        assert_eq!(data, "AgIEqAdK");
        assert_eq!(state.get("responseKey").unwrap(), "k");
    }

    #[test]
    fn parse_enc_surfaces_oracle_error() {
        let v: Value = serde_json::from_str(r#"{"status":400,"error":"bad url"}"#).unwrap();
        let e = parse_enc(&v).unwrap_err();
        assert!(e.contains("400") && e.contains("bad url"));
    }

    #[test]
    fn parse_dec_reads_streams_and_captions() {
        let v: Value = serde_json::from_str(
            r#"{"status":200,"result":{"data":{"stream":[
                {"type":"hls","id":"primary","playlist":"https://erebus.cursed.st/playlists/movie/27205/1080p.m3u8?token=x",
                 "captions":[{"type":"vtt","id":"en","url":"https://cdn/en.vtt","language":"en"}]}
            ]}}}"#,
        )
        .unwrap();
        let s = parse_dec(&v).unwrap();
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].kind, "hls");
        assert_eq!(s[0].id, "primary");
        assert!(s[0].playlist.ends_with("token=x"));
        assert_eq!(s[0].captions.len(), 1);
        assert_eq!(s[0].captions[0].language, "en");
        assert_eq!(s[0].captions[0].url, "https://cdn/en.vtt");
    }

    #[test]
    fn parse_dec_reads_flatter_nesting() {
        let v: Value = serde_json::from_str(
            r#"{"status":200,"stream":[{"type":"hls","playlist":"https://cdn/x.m3u8"}]}"#,
        )
        .unwrap();
        let s = parse_dec(&v).unwrap();
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].playlist, "https://cdn/x.m3u8");
    }

    #[test]
    fn parse_dec_errors_without_stream() {
        let v: Value = serde_json::from_str(r#"{"status":200,"result":{"data":{}}}"#).unwrap();
        assert!(parse_dec(&v).is_err());
    }

    #[test]
    fn parse_dec_drops_streams_with_empty_playlist() {
        let v: Value = serde_json::from_str(
            r#"{"status":200,"stream":[{"type":"hls","playlist":"  "},{"type":"hls","playlist":"https://cdn/y.m3u8"}]}"#,
        )
        .unwrap();
        let s = parse_dec(&v).unwrap();
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].playlist, "https://cdn/y.m3u8");
    }

    #[test]
    fn b64url_roundtrips_binary() {
        let data: Vec<u8> = (0u16..64).map(|b| b as u8).collect();
        let s = b64url_encode(&data);
        assert!(!s.contains('='));
        assert!(!s.contains('+') && !s.contains('/'));
        assert_eq!(b64url_decode(&s).unwrap(), data);
    }

    #[test]
    fn b64url_decodes_with_padding_and_ignores_ws() {
        assert_eq!(b64url_decode("Ag==\n").unwrap(), vec![2]);
        assert!(b64url_decode("!!").is_err());
    }

    #[test]
    fn site_root_is_pinned() {
        assert_eq!(referer(), "https://cinejoy.pk/");
        assert_eq!(ORIGIN, "https://cinejoy.pk");
        assert_eq!(
            mpv_header_fields(),
            format!("Referer: https://cinejoy.pk/,User-Agent: {UA}")
        );
    }

    #[test]
    fn origin_override_normalises_and_defaults() {
        // None / blank -> the build default site root.
        assert_eq!(normalize_origin(None), "https://cinejoy.pk");
        assert_eq!(normalize_origin(Some("   ")), "https://cinejoy.pk");
        // A bare host gains the https scheme; a trailing slash is dropped.
        assert_eq!(normalize_origin(Some("cinejoy.xyz")), "https://cinejoy.xyz");
        assert_eq!(normalize_origin(Some("  cinejoy.xyz/  ")), "https://cinejoy.xyz");
        // A full URL is kept (only the trailing slash trimmed).
        assert_eq!(
            normalize_origin(Some("http://cinejoy.xyz/")),
            "http://cinejoy.xyz"
        );
        // The header helper carries the override referer.
        assert_eq!(
            mpv_header_fields_for("https://cinejoy.xyz/"),
            format!("Referer: https://cinejoy.xyz/,User-Agent: {UA}")
        );
    }

    /// Live network probe — never part of the gate (`cargo test -- --ignored`).
    /// Probed live on 2026-12-22: Inception TMDB 27205 resolved to an HLS
    /// manifest on a real lane. The sealed scheme / oracle may rotate.
    #[test]
    #[ignore]
    fn live_lanes_and_resolve_inception() {
        let lanes = fetch_lanes().unwrap();
        assert!(!lanes.is_empty());
        let r = resolve_query(&q(|q| q.server = String::new())).unwrap();
        assert_eq!(r.title, "Inception");
        assert_eq!(r.media_type, "movie");
        assert!(r.playlist.starts_with("http"));
        assert_eq!(r.playlist, r.streams[0].playlist);
        assert_eq!(r.referer, "https://cinejoy.pk/");
    }
}
