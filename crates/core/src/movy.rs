//! Movy source plugin (movy.sc) — pure half: `mvm1` stream decryption, lane
//! query building, sources parsing, ad-manifest guard, origin compare and the
//! lane-walk state machine.
//!
//! Ported from `E:/MediaHub/src-tauri/src/movy.rs`. movy.sc is a TMDB-keyed
//! front end over the wecollege stream API (`api.wecollege.net`):
//!
//!   1. `GET {API}/seed?mediaId=<tmdbId>` -> `{seed, ttlMs:30000}`. The seed
//!      endpoint is Cloudflare-gated and only answers a real browser page
//!      context, so the live fetcher is a hidden WebView2 on `https://www.movy.sc/`
//!      that `fetch()`es the API from inside the page (the `nepu.rs` resolver
//!      pattern). **Not ported yet** — that half waits for the wry webview host
//!      (SRC1 / SRC3). The page script ([`INIT_JS`]), challenge-title probe
//!      ([`is_challenge_title`]) and seed-body parser ([`parse_seed_body`]) are
//!      pure and live here so SRC3 only has to supply the webview plumbing.
//!
//!   2. `GET {API}/<lane>/sources?title=<double-urlenc>&mediaType=…&seed=<seed>`
//!      -> base64(text) ciphertext of `"mvm1" || <JSON>`, XORed with an `mvm1`
//!      keystream derived from `seed` + `mediaId` (a 61-entry s-box PRNG, ported
//!      from the reference JS `phuanh004/direct-streams-providers`
//!      `src/movy/mvm1-byte-codecs.js`). [`decrypt_mvm1`] validates the magic and
//!      parses `{sources,subtitles}`; `sources[].url` are direct HLS manifests.
//!
//! 19 lanes exist (anikoto..vegas); original-audio ones are tried in the site's
//! own order (miami, boise first — they may carry 4K).
//!
//! Playback: the manifest host needs `Referer: https://www.movy.sx/`;
//! [`mpv_header_fields`] builds the mpv `http-header-fields` value. The
//! `movy_play` / `movy_download` command wrappers need mpv / the download queue
//! and are deferred to MP3/P8.

use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

/// A realistic desktop Chrome UA — matches the WebView2 fingerprint and is the
/// `User-Agent` we send to the CDN via mpv/yt-dlp (mirrors `nepu::UA`).
pub const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// The live site (curl 200 on 2026-12-22). `movy.sx` is NXDOMAIN; `movy.bz`
/// 301 -> movy.sc. We resolve the *page* here (CF clearance + `Origin`), but
/// keep the CDN referer below as the string the CDN wants.
pub const SITE: &str = "https://www.movy.sc";
/// The stream backend. Cloudflare-gated; only reachable from a real browser
/// page context.
pub const API: &str = "https://api.wecollege.net";
/// The `Referer` the media CDNs (goldenkite / vividstone) require on the
/// manifest. It is a header string the CDN validates, not a live host — the
/// reference scraper sends exactly this even though movy.sx no longer resolves.
pub const MEDIA_REFERER: &str = "https://www.movy.sx/";

/// The 19 Movy lanes, in the site's original-audio order (miami/boise first —
/// the site marks them "may have 4K"), then the rest, anime last.
pub const LANES: &[&str] = &[
    "miami", "boise", "nashville", "chicago", "vegas", "reno", "oakland", "seattle", "phoenix",
    "atlanta", "portland", "austin", "dallas", "berlin", "paris", "delhi", "cancun", "munich",
    "anikoto",
];

// ---------------------------------------------------------------------------
// mvm1 keystream + base64/utf8 codecs  (pure; ported from the reference JS)
// ---------------------------------------------------------------------------

const MVM1_MAGIC: &[u8; 4] = b"mvm1";

/// fmix32 (the murmur3 finalizer) — the reference JS `mix()`.
fn fmix(mut e: u32) -> u32 {
    e ^= e >> 16;
    e = e.wrapping_mul(0x85eb_ca6b);
    e ^= e >> 13;
    e = e.wrapping_mul(0xc2b2_ae35);
    e ^ (e >> 16)
}

/// 32-bit rotate-left. Matches `rotl(e, a & 31)` with a==0 short-circuit.
fn rotl(e: u32, a: u32) -> u32 {
    let a = a & 31;
    if a == 0 {
        e
    } else {
        (e << a) | (e >> (32 - a))
    }
}

/// `initState`: an FNV-1a hash of `seed`, folded with `mediaId`, seeds a
/// 61-entry `s`-box (`used` marks entries the initialisation touched) and the
/// initial accumulator. Returns `(s, used, acc)`.
fn init_state(seed: &str, media_id: u32) -> ([u32; 61], [bool; 61], u32) {
    let mut fnv: u32 = 0x811c_9dc5;
    for c in seed.chars() {
        fnv = (fnv ^ (c as u32)).wrapping_mul(0x0100_0193);
    }
    let mut s = [0u32; 61];
    let mut used = [false; 61];
    let mut n = fmix(fmix(fnv) ^ fmix(media_id ^ 0x9e37_79b9));
    for e in 0..8u32 {
        let a = (n % 61) as usize;
        n = rotl(n.wrapping_add(0x9e37_79b9), 7 + (7 & e));
        s[a] = n ^ fmix(n);
        used[a] = true;
        n = fmix(n.wrapping_add(a as u32));
    }
    let acc = fmix(0xa5a5_a5a5 ^ n);
    (s, used, acc)
}

/// XOR `data` in place with the mvm1 keystream (one 32-bit word per ≤4 bytes,
/// little-endian). The operation is its own inverse.
fn xor_keystream(data: &mut [u8], seed: &str, media_id: u32) {
    let len = data.len();
    let (mut s, mut used, mut acc) = init_state(seed, media_id);
    let mut counter: u32 = 0;
    let mut e = 0usize;
    while e < len {
        let dd = (acc % 61) as usize;
        let neg_in: u32 = if used[dd] { 0xffff_ffff } else { 0 };
        let r = s[dd];
        let cc = 0x9e37_79b9u32.wrapping_mul(counter.wrapping_add(1));
        let nn = r ^ cc;
        let mut b = (acc ^ nn) | (acc & nn & neg_in);
        b = rotl(b.wrapping_add(acc), 31 & dd as u32)
            ^ rotl(acc, 31 & (dd as u32).wrapping_mul(7));
        acc = fmix(b.wrapping_add(0x9e37_79b9));
        s[dd] = acc;
        used[dd] = true;
        let word = acc;
        counter = counter.wrapping_add(1);
        data[e] ^= (255 & word) as u8;
        e += 1;
        if e < len {
            data[e] ^= ((word >> 8) & 255) as u8;
            e += 1;
        }
        if e < len {
            data[e] ^= ((word >> 16) & 255) as u8;
            e += 1;
        }
        if e < len {
            data[e] ^= ((word >> 24) & 255) as u8;
            e += 1;
        }
    }
}

/// The raw keystream bytes (XOR of a zero buffer). Used by the tests to pin
/// fidelity against the reference JS.
#[cfg(test)]
fn keystream(seed: &str, media_id: u32, len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    xor_keystream(&mut out, seed, media_id);
    out
}

/// Base64 decode tolerant of BOTH the standard (`+/`) and URL-safe (`-_`)
/// alphabets: any character outside those alphabets (padding `=`, whitespace,
/// quotes) is skipped, exactly like the reference `B64_LOOKUP`.
pub fn b64_decode(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => continue,
        };
        buf = (buf << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 255) as u8);
            buf &= (1 << bits) - 1;
        }
    }
    out
}

/// Minimal standard-alphabet base64 encoder (test vector construction only;
/// the decoder accepts its output).
#[cfg(test)]
fn b64_encode(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            T[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Decrypt an `mvm1` payload: base64-decode, XOR off the keystream, verify the
/// 4-byte `mvm1` magic, then UTF-8 decode the remainder (the JSON).
pub fn decrypt_mvm1(payload: &str, seed: &str, media_id: u32) -> Result<String, String> {
    let mut data = b64_decode(payload);
    if data.len() < MVM1_MAGIC.len() {
        return Err("mvm1 payload too short".into());
    }
    xor_keystream(&mut data, seed, media_id);
    if &data[..MVM1_MAGIC.len()] != MVM1_MAGIC {
        return Err("mvm1 magic mismatch (wrong seed or mediaId)".into());
    }
    // Valid JSON is valid UTF-8; a lenient decode matches the reference's own
    // tolerant utf8 step.
    Ok(String::from_utf8_lossy(&data[MVM1_MAGIC.len()..]).into_owned())
}

// ---------------------------------------------------------------------------
// Sources parsing + query building (pure)
// ---------------------------------------------------------------------------

/// One playable HLS source returned by a lane.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct MovySource {
    pub url: String,
    #[serde(default)]
    pub quality: String,
    #[serde(default)]
    pub label: String,
}

/// One subtitle track.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct MovySubtitle {
    pub url: String,
    #[serde(default)]
    pub language: String,
    #[serde(default)]
    pub name: String,
}

/// Result of a successful resolve.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct MovyResolved {
    /// The lane that answered (`miami`, `boise`, …).
    pub lane: String,
    /// The chosen/best manifest URL (`sources[].url`).
    pub m3u8_url: String,
    /// Every source the lane returned, best-quality first.
    pub sources: Vec<MovySource>,
    #[serde(default)]
    pub subtitles: Vec<MovySubtitle>,
    /// The `Referer` the CDN needs for the manifest.
    pub referer: String,
}

/// Request parameters shared by resolve/play/download (mirrors the fields
/// movy.sx sends to its server endpoints).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MovyRequest {
    pub tmdb_id: i64,
    /// `movie` | `tv` (also accepts `series`/`show`).
    #[serde(default)]
    pub media_type: Option<String>,
    /// Raw title (NOT pre-encoded — we encode it, twice, like the site).
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub year: Option<i64>,
    #[serde(default)]
    pub imdb_id: Option<String>,
    #[serde(default)]
    pub total_seasons: Option<i64>,
    #[serde(default)]
    pub season: Option<i64>,
    #[serde(default)]
    pub episode: Option<i64>,
}

/// Normalize a media-type token to the site's `movie` | `tv`.
fn normalize_media_type(t: &Option<String>) -> &'static str {
    match t.as_deref().map(|s| s.trim().to_ascii_lowercase()) {
        Some(s) if s == "tv" || s == "series" || s == "show" => "tv",
        _ => "movie",
    }
}

/// `encodeURIComponent`-compatible percent-encoding (unreserved set matches JS).
fn pct(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric()
            || matches!(b, b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')')
        {
            out.push(b as char);
        } else {
            out.push('%');
            out.push_str(&format!("{b:02X}"));
        }
    }
    out
}

/// Build the `/<lane>/sources` query string the site sends. `title` is
/// double-percent-encoded; empty/None optional fields are omitted; `enc=2` is
/// always present.
pub fn build_sources_query(req: &MovyRequest, seed: &str) -> String {
    let is_tv = normalize_media_type(&req.media_type) == "tv";
    let mut parts: Vec<String> = Vec::new();
    if let Some(t) = req.title.as_deref().filter(|t| !t.is_empty()) {
        parts.push(format!("title={}", pct(&pct(t))));
    }
    parts.push(format!(
        "mediaType={}",
        if is_tv { "tv" } else { "movie" }
    ));
    if let Some(y) = req.year {
        parts.push(format!("year={y}"));
    }
    // NOTE: the shared TMDB `/search/multi` row the frontend builds this
    // request from carries no season count, so `total_seasons` arrives as `None`
    // and TV resolves send `totalSeasons=0`; the backend currently tolerates 0.
    let total_seasons = if is_tv { req.total_seasons.unwrap_or(0) } else { 0 };
    parts.push(format!("totalSeasons={total_seasons}"));
    let episode_id = if is_tv { req.episode.unwrap_or(1) } else { 1 };
    let season_id = if is_tv { req.season.unwrap_or(1) } else { 1 };
    parts.push(format!("episodeId={episode_id}"));
    parts.push(format!("seasonId={season_id}"));
    parts.push(format!("tmdbId={}", req.tmdb_id));
    if let Some(imdb) = req.imdb_id.as_deref().filter(|s| !s.is_empty()) {
        parts.push(format!("imdbId={}", pct(imdb)));
    }
    parts.push("enc=2".to_string());
    parts.push(format!("seed={}", pct(seed)));
    parts.join("&")
}

/// Parse a decrypted `{sources,subtitles}` JSON body, tolerating unknown fields
/// and keeping only sources that carry a URL.
pub fn parse_sources(body: &str) -> Result<(Vec<MovySource>, Vec<MovySubtitle>), String> {
    let v: serde_json::Value =
        serde_json::from_str(body).map_err(|e| format!("parse sources JSON: {e}"))?;
    let grab_str = |o: &serde_json::Value, keys: &[&str]| -> String {
        for k in keys {
            if let Some(s) = o.get(*k).and_then(|x| x.as_str()) {
                if !s.is_empty() {
                    return s.to_string();
                }
            }
        }
        String::new()
    };
    let mut sources = Vec::new();
    if let Some(arr) = v.get("sources").and_then(|x| x.as_array()) {
        for o in arr {
            let url = grab_str(o, &["url", "file", "src"]);
            if url.is_empty() {
                continue;
            }
            sources.push(MovySource {
                url,
                quality: grab_str(o, &["quality", "label", "name"]),
                label: grab_str(o, &["label", "name", "server", "provider"]),
            });
        }
    }
    let mut subtitles = Vec::new();
    if let Some(arr) = v.get("subtitles").and_then(|x| x.as_array()) {
        for o in arr {
            let url = grab_str(o, &["url", "file", "src"]);
            if url.is_empty() {
                continue;
            }
            subtitles.push(MovySubtitle {
                url,
                language: grab_str(o, &["language", "lang", "srclang"]),
                name: grab_str(o, &["name", "display", "label"]),
            });
        }
    }
    Ok((sources, subtitles))
}

/// Rank a quality label (`4K`/`2160p` highest, unknown lowest) for sorting.
fn quality_rank(q: &str) -> i32 {
    let lower = q.trim().to_ascii_lowercase();
    if lower.contains("4k") || lower.contains("2160") {
        return 2160;
    }
    if let Some(rest) = lower.strip_suffix('p') {
        if let Ok(n) = rest.trim().parse::<i32>() {
            return n;
        }
    }
    let digits: String = lower.chars().filter(|c| c.is_ascii_digit()).collect();
    if let Ok(n) = digits.parse::<i32>() {
        return n;
    }
    0
}

/// Sort sources best-first (stable) and return them.
fn sorted_sources(mut sources: Vec<MovySource>) -> Vec<MovySource> {
    sources.sort_by(|a, b| quality_rank(&b.quality).cmp(&quality_rank(&a.quality)));
    sources
}

/// Build a [`MovyResolved`] from one lane's decrypted payload.
pub fn resolved_from(
    lane: &str,
    sources: Vec<MovySource>,
    subtitles: Vec<MovySubtitle>,
) -> MovyResolved {
    let sources = sorted_sources(sources);
    let best = sources.first().map(|s| s.url.clone()).unwrap_or_default();
    MovyResolved {
        lane: lane.to_string(),
        m3u8_url: best,
        sources,
        subtitles,
        referer: MEDIA_REFERER.to_string(),
    }
}

/// Pick a source by explicit index, else the best-quality one.
pub fn pick_source(r: &MovyResolved, source_index: Option<usize>) -> Result<MovySource, String> {
    if let Some(i) = source_index {
        return r.sources.get(i).cloned().ok_or_else(|| {
            format!(
                "movy: source index {i} out of range ({} sources)",
                r.sources.len()
            )
        });
    }
    r.sources
        .first()
        .cloned()
        .ok_or_else(|| "movy: no sources resolved".to_string())
}

/// Refuse an ad/tracking manifest URL. Shared by play and download so a lane's
/// ad HLS URL is neither played nor queued — the `MPV_AD_MARKERS` invariant.
pub fn guard_ad_url(url: &str) -> Result<(), String> {
    if let Some(m) = crate::adblock::ad_url_marker(url) {
        return Err(format!(
            "refusing ad/tracking manifest URL (matched '{m}'): {url}"
        ));
    }
    Ok(())
}

/// Same-origin test (scheme + host + effective port). Used to decide whether an
/// existing resolver page is already usable for a target URL.
pub fn same_origin(a: &reqwest::Url, b: &reqwest::Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

/// Value for mpv's `http-header-fields` when playing a Movy manifest: the CDN
/// Referer plus the browser UA.
pub fn mpv_header_fields() -> String {
    format!("Referer: {MEDIA_REFERER},User-Agent: {UA}")
}

// ---------------------------------------------------------------------------
// Resolver page script + helpers (pure; the webview host itself is SRC1/SRC3)
// ---------------------------------------------------------------------------

/// Initialization script run on every document load in the Movy resolver page.
/// Defines the CF block probe (`__movyBlockInfo`), the ready probe
/// (`__movyReady`), and a one-shot async fetch runner (`__movyFetch`) whose
/// result Rust polls via `__movyPoll`. `fetch()` runs from the movy.sc page
/// origin so the browser supplies the right `Origin`/`Referer`.
pub const INIT_JS: &str = r##"
(function () {
  window.__movy = { state: 'idle', out: null, err: null };
  window.__movyPoll = function () {
    return { state: window.__movy.state, out: window.__movy.out, err: window.__movy.err };
  };
  window.__movyBlockInfo = function () {
    try {
      var t = (document.title || '');
      var body = (document.body && (document.body.innerText || document.body.textContent)) || '';
      var hl = body.slice(0, 6000).toLowerCase();
      var tl = t.toLowerCase();
      var challenge = /just a moment|attention required|checking your browser|verify you are human|performing security verification/.test(tl)
        || /just a moment|checking your browser before accessing|enable javascript and cookies to continue|cf-challenge|challenge-platform|cf-browser-verification|verify you are human/.test(hl);
      return { blocked: challenge, kind: challenge ? 'challenge' : '', title: t };
    } catch (e) { return { blocked: false, kind: '', title: '', err: String(e) }; }
  };
  window.__movyReady = function () {
    try {
      var b = window.__movyBlockInfo();
      var ready = (!b.blocked) && !!document.body && document.readyState !== 'loading';
      return { ready: ready, blocked: !!b.blocked, kind: b.kind || '', title: b.title || '', href: location.href };
    } catch (e) { return { ready: false, blocked: false, kind: '', title: '', href: '', err: String(e) }; }
  };
  window.__movyFetch = function (url) {
    window.__movy.state = 'pending'; window.__movy.out = null; window.__movy.err = null;
    try {
      // Do NOT request credentials on this cross-origin fetch. The API answers
      // `Access-Control-Allow-Origin: *`, which a browser rejects for a
      // credentialed request and then `fetch` throws "TypeError: Failed to
      // fetch". Omitting the option keeps credentials off this cross-origin
      // call and the endpoint answers 200 (verified live).
      fetch(url, { headers: { 'Accept': '*/*' } }).then(function (r) {
        return r.text().then(function (t) {
          window.__movy.out = JSON.stringify({ status: r.status, body: t });
          window.__movy.state = 'done';
        });
      }).catch(function (e) {
        window.__movy.err = String(e); window.__movy.state = 'error';
      });
    } catch (e) { window.__movy.err = String(e); window.__movy.state = 'error'; }
    return { started: true };
  };
  (function () {
    function silence(el) {
      try { el.muted = true; el.volume = 0; } catch (e) {}
    }
    try {
      var proto = window.HTMLMediaElement && HTMLMediaElement.prototype;
      if (proto && proto.play) {
        var orig = proto.play;
        proto.play = function () { silence(this); return orig.apply(this, arguments); };
      }
    } catch (e) {}
    var evs = ['play', 'playing', 'volumechange'];
    for (var i = 0; i < evs.length; i++) {
      document.addEventListener(evs[i], function (ev) {
        var t = ev.target; if (t && t.tagName && (t.tagName === 'VIDEO' || t.tagName === 'AUDIO')) silence(t);
      }, true);
    }
    setInterval(function () {
      try { var vs = document.querySelectorAll('video,audio'); for (var j = 0; j < vs.length; j++) silence(vs[j]); } catch (e) {}
    }, 1000);
  })();
})();
"##;

/// True when a page title looks like a Cloudflare interstitial.
pub fn is_challenge_title(t: &str) -> bool {
    let t = t.to_lowercase();
    t.contains("just a moment")
        || t.contains("attention required")
        || t.contains("checking your browser")
        || t.contains("verify you are human")
        || t.contains("performing security verification")
}

/// Parse the body of `GET {API}/seed?mediaId=…` and return the non-empty
/// `seed`, with the same error text the Tauri command produced.
pub fn parse_seed_body(body: &str) -> Result<String, String> {
    let v: serde_json::Value =
        serde_json::from_str(body).map_err(|e| format!("parse seed JSON: {e}"))?;
    v.get("seed")
        .and_then(|s| s.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .ok_or_else(|| "seed response had no 'seed' field".to_string())
}

// ---------------------------------------------------------------------------
// Lane walk (state machine; the WebView2 fetcher is SRC3)
// ---------------------------------------------------------------------------

/// A lane-fetch failure. Carries the HTTP status when the lane answered a
/// non-200, so callers can react to a specific status (e.g. a stale-seed 401)
/// without substring-matching the message text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneError {
    pub status: Option<u16>,
    pub msg: String,
}

impl LaneError {
    pub fn new(status: Option<u16>, msg: impl Into<String>) -> Self {
        Self {
            status,
            msg: msg.into(),
        }
    }
}

impl std::fmt::Display for LaneError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.msg)
    }
}

impl std::error::Error for LaneError {}

/// The transport a lane walk needs: fetch a seed for a title, and fetch+decrypt
/// one lane. SRC3 implements this over the WebView2 resolver page; tests use a
/// fake.
pub trait LaneFetcher {
    fn fetch_seed(&mut self, media_id: i64) -> Result<String, String>;
    /// `Ok(None)` = the lane answered 200 but carried no sources.
    fn fetch_lane(
        &mut self,
        lane: &str,
        req: &MovyRequest,
        seed: &str,
    ) -> Result<Option<(Vec<MovySource>, Vec<MovySubtitle>)>, LaneError>;
}

/// Resolve: seed once, then walk `lanes` in order until one returns sources. A
/// `401` on a lane triggers one re-seed (stale seed) and a retry of that lane.
/// `budget` caps the whole walk (the caller's wall-clock allowance).
pub fn resolve_with(
    fetcher: &mut dyn LaneFetcher,
    req: &MovyRequest,
    lanes: &[&str],
    budget: Option<Duration>,
) -> Result<MovyResolved, String> {
    if req.tmdb_id <= 0 {
        return Err("movy_resolve: a positive tmdb_id is required".into());
    }
    let mut seed = fetcher.fetch_seed(req.tmdb_id)?;
    let start = Instant::now();
    let mut errors: Vec<String> = Vec::new();
    for lane in lanes {
        if let Some(b) = budget {
            if start.elapsed() >= b {
                errors.push("lane budget exceeded".to_string());
                break;
            }
        }
        match fetcher.fetch_lane(lane, req, &seed) {
            Ok(Some((sources, subtitles))) => {
                return Ok(resolved_from(lane, sources, subtitles));
            }
            Ok(None) => {}
            Err(e) => {
                // A 401 usually means the seed went stale mid-walk: re-seed and
                // retry this lane once. Always report the original error; if the
                // retry fails too, report its own error rather than dropping it
                // behind the stale 401. Match the parsed status, not a "401"
                // substring.
                errors.push(e.to_string());
                if e.status == Some(401) {
                    match fetcher.fetch_seed(req.tmdb_id) {
                        Ok(s) => {
                            seed = s;
                            match fetcher.fetch_lane(lane, req, &seed) {
                                Ok(Some((sources, subtitles))) => {
                                    return Ok(resolved_from(lane, sources, subtitles));
                                }
                                Ok(None) => {}
                                Err(retry) => {
                                    errors.push(format!("retry after re-seed: {retry}"))
                                }
                            }
                        }
                        Err(reseed) => errors.push(format!("re-seed failed: {reseed}")),
                    }
                }
            }
        }
    }
    Err(format!(
        "movy: no lane returned sources for tmdbId {}{}",
        req.tmdb_id,
        if errors.is_empty() {
            String::new()
        } else {
            format!(" (last: {})", errors.last().cloned().unwrap_or_default())
        }
    ))
}

// ---------------------------------------------------------------------------
// Seed lifecycle + full resolve flow (SeedProvider seam; the webview host is
// SRC3). The reference drove all of this through a Tauri WebView2; here the
// page transport is a trait so the seed/ready logic stays pure and testable.
// ---------------------------------------------------------------------------

/// How long to wait for the resolver page to become ready (usually it is
/// already cleared when reused).
pub const READY_TIMEOUT: Duration = Duration::from_secs(60);
/// Per-request timeout inside the resolver page.
pub const REQ_TIMEOUT: Duration = Duration::from_secs(25);
/// Whole-lane-walk budget (all 19 lanes are rarely needed; a couple usually win).
pub const LANE_BUDGET: Duration = Duration::from_secs(40);
/// Default seed lifetime when the server omits `ttlMs` (matches the endpoint's
/// documented `ttlMs:30000`).
pub const SEED_TTL: Duration = Duration::from_secs(30);
/// Hard cap on re-seeds within one resolve: a stale-seed `401` (or an expired
/// seed) may trigger at most this many refresh round-trips before the walk
/// gives up, so a permanently-`401` lane cannot loop the page transport.
pub const MAX_RESEEDS: usize = 3;

/// `GET {API}/seed?mediaId=…` — the seed endpoint URL (pure).
pub fn seed_url(media_id: i64) -> String {
    format!("{API}/seed?mediaId={media_id}")
}

/// `GET {API}/<lane>/sources?…` — the per-lane sources URL (pure), reusing
/// [`build_sources_query`]. The reference built this inline in the webview
/// layer; keeping it here lets the page transport stay a thin `fetch` wrapper.
pub fn lane_url(lane: &str, req: &MovyRequest, seed: &str) -> String {
    format!("{API}/{lane}/sources?{}", build_sources_query(req, seed))
}

/// A seed string with its server-supplied lifetime. `expires_at` is captured at
/// construction, so [`Seed::is_expired`] needs no shared clock.
#[derive(Debug, Clone)]
pub struct Seed {
    value: String,
    expires_at: Instant,
}

impl Seed {
    /// A seed fetched *now* with `ttl` remaining.
    pub fn new(value: impl Into<String>, ttl: Duration) -> Self {
        Self::at(value, ttl, Instant::now())
    }
    /// A seed considered fetched at `fetched_at`. Tests pass
    /// `Instant::now() - age` to age a seed without sleeping.
    pub fn at(value: impl Into<String>, ttl: Duration, fetched_at: Instant) -> Self {
        Self {
            value: value.into(),
            expires_at: fetched_at + ttl,
        }
    }
    pub fn value(&self) -> &str {
        &self.value
    }
    pub fn is_expired_at(&self, now: Instant) -> bool {
        now >= self.expires_at
    }
    pub fn is_expired(&self) -> bool {
        self.is_expired_at(Instant::now())
    }
}

/// Whether a walk must (re)seed before making a lane request: no seed yet, the
/// seed has outlived its TTL, or the last lane answered `401` (stale seed).
pub fn needs_reseed(seed: Option<&Seed>, now: Instant, last_status: Option<u16>) -> bool {
    match seed {
        None => true,
        Some(s) => last_status == Some(401) || s.is_expired_at(now),
    }
}

/// Whether another re-seed is allowed under the bounded [`MAX_RESEEDS`] budget.
pub fn reseed_allowed(used: usize) -> bool {
    used < MAX_RESEEDS
}

/// A tiny per-resolve seed cache that honours the TTL: [`SeedCache::get`] never
/// returns a stale seed, so a `Some` result is always reusable as-is.
#[derive(Debug, Default)]
pub struct SeedCache {
    seed: Option<Seed>,
}

impl SeedCache {
    pub fn get(&self, now: Instant) -> Option<&Seed> {
        self.seed.as_ref().filter(|s| !s.is_expired_at(now))
    }
    pub fn put(&mut self, seed: Seed) {
        self.seed = Some(seed);
    }
    pub fn clear(&mut self) {
        self.seed = None;
    }
}

/// Parse the `GET {API}/seed` body: the non-empty `seed` plus its `ttlMs`
/// (defaulted to [`SEED_TTL`] when absent). Same error text as the reference.
pub fn parse_seed_response(body: &str) -> Result<(String, Duration), String> {
    let v: serde_json::Value =
        serde_json::from_str(body).map_err(|e| format!("parse seed JSON: {e}"))?;
    let seed = v
        .get("seed")
        .and_then(|s| s.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .ok_or_else(|| "seed response had no 'seed' field".to_string())?;
    let ttl = v
        .get("ttlMs")
        .and_then(|t| t.as_u64())
        .map(Duration::from_millis)
        .unwrap_or(SEED_TTL);
    Ok((seed, ttl))
}

/// The decoded `__movyReady()` probe result from the resolver page.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PageReady {
    pub ready: bool,
    pub blocked: bool,
    pub kind: String,
    pub title: String,
    pub href: String,
}

/// Decode the JSON string `window.__movyReady()` returns. A malformed/empty
/// result is treated as "not ready, not blocked" so a transport hiccup is
/// retried rather than mistaken for a challenge.
pub fn parse_ready(raw: &str) -> PageReady {
    let v: serde_json::Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(_) => return PageReady::default(),
    };
    PageReady {
        ready: v.get("ready").and_then(|b| b.as_bool()).unwrap_or(false),
        blocked: v.get("blocked").and_then(|b| b.as_bool()).unwrap_or(false),
        kind: v.get("kind").and_then(|s| s.as_str()).unwrap_or("").to_string(),
        title: v.get("title").and_then(|s| s.as_str()).unwrap_or("").to_string(),
        href: v.get("href").and_then(|s| s.as_str()).unwrap_or("").to_string(),
    }
}

/// Whether a page state means Cloudflare is still interposing (its `blocked`
/// flag, or a challenge-shaped page title).
pub fn is_page_challenge(blocked: bool, title: &str) -> bool {
    blocked || is_challenge_title(title)
}

/// The page transport the seed lifecycle runs over. SRC3 implements it over the
/// offscreen WebView2 resolver; tests use a fake. It mirrors the three things
/// the reference webview layer did — evaluate a script, load a URL, watch the
/// page title — so the seed/ready logic above stays pure and unit-testable.
pub trait SeedProvider {
    /// Evaluate `js` in the resolver page; return its JSON-serialized result.
    fn eval_js(&mut self, js: &str) -> Result<String, String>;
    /// Navigate/load `url` in the resolver page (a no-op if already there).
    fn navigate(&mut self, url: &str) -> Result<(), String>;
    /// The current page title.
    fn page_title(&mut self) -> Result<String, String>;

    /// Wait for the page to finish loading and any Cloudflare interstitial to
    /// clear. The default polls the page's `__movyReady()` probe (and its
    /// title); a transport with a native wait hook may override this. On timeout
    /// the error names the challenge so a caller can prompt an interactive solve.
    fn wait_ready(&mut self, timeout: Duration) -> Result<(), String> {
        let start = Instant::now();
        let mut last = String::new();
        loop {
            let title = self.page_title().unwrap_or_default();
            match self.eval_js("window.__movyReady && window.__movyReady()") {
                Ok(raw) => {
                    let r = parse_ready(&raw);
                    let eff_title = if r.title.is_empty() { &title } else { &r.title };
                    if r.ready && !is_challenge_title(eff_title) {
                        return Ok(());
                    }
                    if is_page_challenge(r.blocked, eff_title) {
                        last = format!("cloudflare challenge ({eff_title})");
                    }
                }
                Err(e) => last = e,
            }
            if start.elapsed() >= timeout {
                return Err(format!(
                    "cloudflare-challenge: movy resolver page not ready after {}s{}",
                    timeout.as_secs(),
                    if last.is_empty() {
                        String::new()
                    } else {
                        format!(" ({last})")
                    }
                ));
            }
            std::thread::sleep(Duration::from_millis(400));
        }
    }
}

/// Load the resolver page at `site` and block until it is ready (CF cleared).
pub fn prepare_site(
    sp: &mut dyn SeedProvider,
    site: &str,
    timeout: Duration,
) -> Result<(), String> {
    sp.navigate(site)?;
    sp.wait_ready(timeout)
}

/// Run `__movyFetch(url)` in the page and poll `__movyPoll()` until it resolves,
/// returning the raw `(status, body)`. Pure glue over [`SeedProvider`] — the page
/// origin supplies the right `Origin`/`Referer` + CF clearance, as in the
/// reference's hidden webview.
pub fn fetch_via_page(
    sp: &mut dyn SeedProvider,
    url: &str,
    timeout: Duration,
) -> Result<(u16, String), String> {
    let arg = serde_json::to_string(url).map_err(|e| e.to_string())?;
    sp.eval_js(&format!("window.__movyFetch && window.__movyFetch({arg})"))?;
    let start = Instant::now();
    loop {
        let raw = match sp.eval_js("window.__movyPoll && window.__movyPoll()") {
            Ok(s) => s,
            Err(_) => {
                if start.elapsed() >= timeout {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        let v: serde_json::Value = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(_) => {
                if start.elapsed() >= timeout {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        match v.get("state").and_then(|s| s.as_str()) {
            Some("done") => {
                let out = v
                    .get("out")
                    .and_then(|s| s.as_str())
                    .ok_or("fetch produced no output")?;
                let o: serde_json::Value =
                    serde_json::from_str(out).map_err(|e| format!("parse fetch result: {e}"))?;
                let status = o.get("status").and_then(|s| s.as_u64()).unwrap_or(0) as u16;
                let body = o
                    .get("body")
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_string();
                return Ok((status, body));
            }
            Some("error") => {
                return Err(v
                    .get("err")
                    .and_then(|s| s.as_str())
                    .unwrap_or("movy fetch error")
                    .to_string())
            }
            _ => {}
        }
        if start.elapsed() >= timeout {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err("movy fetch timed out".into())
}

/// Fetch and parse a fresh seed through the page. Returns the [`Seed`] carrying
/// its server TTL.
pub fn fetch_seed_via(sp: &mut dyn SeedProvider, media_id: i64) -> Result<Seed, String> {
    let (status, body) = fetch_via_page(sp, &seed_url(media_id), REQ_TIMEOUT)?;
    if status != 200 {
        return Err(format!(
            "seed request failed: HTTP {status}{}",
            if body.is_empty() {
                String::new()
            } else {
                format!(" ({})", body.chars().take(160).collect::<String>())
            }
        ));
    }
    let (value, ttl) = parse_seed_response(&body)?;
    Ok(Seed::new(value, ttl))
}

/// The final playable selection from a resolve: the chosen manifest URL, the
/// mpv `http-header-fields` value, the source's quality label, and the full
/// [`MovyResolved`] (all sources + subtitles) it came from.
#[derive(Debug, Clone, PartialEq)]
pub struct MovyPlayable {
    pub url: String,
    pub headers: String,
    pub quality: String,
    pub resolved: MovyResolved,
}

/// Build the playable from a resolve, picking the best-quality source.
pub fn playable_from(r: MovyResolved) -> MovyPlayable {
    let best = r.sources.first().cloned().unwrap_or_default();
    let url = if best.url.is_empty() {
        r.m3u8_url.clone()
    } else {
        best.url.clone()
    };
    MovyPlayable {
        url,
        headers: mpv_header_fields(),
        quality: best.quality,
        resolved: r,
    }
}

/// The full Movy resolve: load the resolver page, seed through it, then walk the
/// lanes with a bounded re-seed budget. Combines a [`SeedProvider`] (page
/// transport) with a [`LaneFetcher`] (lane transport) and returns the best
/// playable source. `budget` caps the lane-walk wall-clock; `None` uses
/// [`LANE_BUDGET`]. A stale-seed `401` re-seeds and retries that lane once; once
/// the [`MAX_RESEEDS`] budget is spent the walk returns an error rather than
/// looping the page transport.
pub fn resolve_title(
    sp: &mut dyn SeedProvider,
    lf: &mut dyn LaneFetcher,
    req: &MovyRequest,
    budget: Option<Duration>,
) -> Result<MovyPlayable, String> {
    resolve_title_with_site(sp, lf, req, budget, SITE)
}

/// Like [`resolve_title`] but prepares the seed page host at `site` instead of
/// the build default [`SITE`], so a prefs domain override can point the Movy
/// host at a moved domain. The default constant [`SITE`] is left intact;
/// [`resolve_title`] delegates here with it.
pub fn resolve_title_with_site(
    sp: &mut dyn SeedProvider,
    lf: &mut dyn LaneFetcher,
    req: &MovyRequest,
    budget: Option<Duration>,
    site: &str,
) -> Result<MovyPlayable, String> {
    if req.tmdb_id <= 0 {
        return Err("movy_resolve: a positive tmdb_id is required".into());
    }
    prepare_site(sp, site, READY_TIMEOUT)?;
    let budget = budget.unwrap_or(LANE_BUDGET);
    let start = Instant::now();
    let mut cache = SeedCache::default();
    let mut reseeds = 0usize;
    let mut errors: Vec<String> = Vec::new();

    // Seed once up-front, through the freshly-loaded page.
    let first = fetch_seed_via(sp, req.tmdb_id)?;
    let mut seed_str = first.value().to_string();
    cache.put(first);

    for lane in LANES {
        if start.elapsed() >= budget {
            errors.push("lane budget exceeded".to_string());
            break;
        }
        // Refresh a seed that already outlived its TTL (bounded).
        if needs_reseed(cache.get(Instant::now()), Instant::now(), None) {
            if !reseed_allowed(reseeds) {
                errors.push("re-seed budget exhausted".to_string());
                break;
            }
            match fetch_seed_via(sp, req.tmdb_id) {
                Ok(s) => {
                    reseeds += 1;
                    seed_str = s.value().to_string();
                    cache.put(s);
                }
                Err(e) => {
                    errors.push(format!("re-seed failed: {e}"));
                    break;
                }
            }
        }
        match lf.fetch_lane(lane, req, &seed_str) {
            Ok(Some((sources, subtitles))) => {
                return Ok(playable_from(resolved_from(lane, sources, subtitles)));
            }
            Ok(None) => {}
            Err(e) => {
                errors.push(e.to_string());
                if e.status == Some(401) {
                    if !reseed_allowed(reseeds) {
                        errors.push("re-seed budget exhausted".to_string());
                        break;
                    }
                    reseeds += 1;
                    match fetch_seed_via(sp, req.tmdb_id) {
                        Ok(s) => {
                            seed_str = s.value().to_string();
                            cache.put(s);
                            match lf.fetch_lane(lane, req, &seed_str) {
                                Ok(Some((sources, subtitles))) => {
                                    return Ok(playable_from(resolved_from(
                                        lane, sources, subtitles,
                                    )));
                                }
                                Ok(None) => {}
                                Err(retry) => {
                                    errors.push(format!("retry after re-seed: {retry}"))
                                }
                            }
                        }
                        Err(reseed) => {
                            errors.push(format!("re-seed failed: {reseed}"));
                            break;
                        }
                    }
                }
            }
        }
    }
    Err(format!(
        "movy: no lane returned sources for tmdbId {}{}",
        req.tmdb_id,
        if errors.is_empty() {
            String::new()
        } else {
            format!(" (last: {})", errors.last().cloned().unwrap_or_default())
        }
    ))
}

/// Convenience for TV: resolve a specific season/episode. Forces
/// `mediaType=tv` and the given season/episode on the request, then runs the
/// full [`resolve_title`] walk.
pub fn resolve_episode(
    sp: &mut dyn SeedProvider,
    lf: &mut dyn LaneFetcher,
    req: &MovyRequest,
    season: i64,
    episode: i64,
    budget: Option<Duration>,
) -> Result<MovyPlayable, String> {
    let mut r = req.clone();
    r.media_type = Some("tv".to_string());
    r.season = Some(season);
    r.episode = Some(episode);
    resolve_title(sp, lf, &r, budget)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// Known-answer vectors generated INDEPENDENTLY by running the reference JS
    /// (`phuanh004/direct-streams-providers` `src/movy/mvm1-byte-codecs.js`)
    /// under Node on 2026-12-22. These pin the Rust port to the reference.
    const KS_INCEPTION_8: &str = "90d2959a16d2096e";
    const KS_SEED123_16: &str = "bab80eb4ce69b26d317f6b783be79613";
    const REAL_CT: &str = "_aT4q23wegF5XyqeyrPC0ZiYF5fNW1SbJjvAofn6UC5a8ejbIKwpNeI-8lXEvj7PVfvtZ7LW4TIpSsgt4Q_hYvrW9VOJgC_Os6KInGBI1rMciTCosj5_xPUdPzirW0Q4grTy-a3-U0bokxyM";
    const REAL_JSON: &str = r#"{"sources":[{"url":"https://moon.goldenkite.top/hls/abc/master.m3u8","quality":"1080p"}],"subtitles":[]}"#;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    fn src(url: &str, quality: &str) -> MovySource {
        MovySource {
            url: url.into(),
            quality: quality.into(),
            label: String::new(),
        }
    }

    #[test]
    fn keystream_matches_reference_js() {
        assert_eq!(hex(&keystream("inception", 27205, 8)), KS_INCEPTION_8);
        assert_eq!(hex(&keystream("seed123", 27205, 16)), KS_SEED123_16);
    }

    #[test]
    fn decrypts_reference_ciphertext_to_expected_json() {
        let out = decrypt_mvm1(REAL_CT, "inception", 27205).unwrap();
        assert_eq!(out, REAL_JSON);
    }

    #[test]
    fn wrong_seed_fails_magic_check() {
        assert!(decrypt_mvm1(REAL_CT, "inaption", 27205).is_err());
        assert!(decrypt_mvm1(REAL_CT, "inception", 27206).is_err());
    }

    #[test]
    fn round_trip_encrypt_decrypt() {
        let json = r#"{"sources":[{"url":"https://x/y.m3u8","quality":"720p"}],"subtitles":[]}"#;
        let plain = format!("mvm1{json}");
        let mut data = plain.into_bytes();
        xor_keystream(&mut data, "s3cr3t-seed", 550);
        let ct = b64_encode(&data);
        let out = decrypt_mvm1(&ct, "s3cr3t-seed", 550).unwrap();
        assert_eq!(out, json);
    }

    #[test]
    fn b64_decode_accepts_url_safe_and_padding() {
        assert_eq!(b64_decode("bXZtMQ=="), b"mvm1");
        assert_eq!(b64_decode("bXZtMQ"), b"mvm1");
        assert_eq!(b64_decode(" bXZtMQ==\n"), b"mvm1");
    }

    #[test]
    fn query_builder_double_encodes_title_and_includes_enc() {
        let req = MovyRequest {
            tmdb_id: 27205,
            media_type: Some("movie".into()),
            title: Some("Fast & Furious".into()),
            year: Some(2009),
            imdb_id: Some("tt1013752".into()),
            ..Default::default()
        };
        let q = build_sources_query(&req, "abc");
        // title double-encoded: space -> %2520, & -> %2526
        assert!(q.contains("title=Fast%2520%2526%2520Furious"), "got {q}");
        assert!(q.contains("mediaType=movie"));
        assert!(q.contains("year=2009"));
        assert!(q.contains("totalSeasons=0"));
        assert!(q.contains("episodeId=1"));
        assert!(q.contains("seasonId=1"));
        assert!(q.contains("tmdbId=27205"));
        assert!(q.contains("imdbId=tt1013752"));
        assert!(q.contains("enc=2"));
        assert!(q.contains("seed=abc"));
    }

    #[test]
    fn query_builder_movie_uses_season_episode_one() {
        let req = MovyRequest {
            tmdb_id: 550,
            media_type: Some("movie".into()),
            ..Default::default()
        };
        let q = build_sources_query(&req, "s");
        assert!(q.contains("totalSeasons=0"));
        assert!(q.contains("episodeId=1") && q.contains("seasonId=1"));
        assert!(!q.contains("title="));
        assert!(!q.contains("year="));
    }

    #[test]
    fn query_builder_tv_uses_real_season_episode() {
        let req = MovyRequest {
            tmdb_id: 1396,
            media_type: Some("series".into()),
            title: Some("Breaking Bad".into()),
            total_seasons: Some(5),
            season: Some(2),
            episode: Some(3),
            ..Default::default()
        };
        let q = build_sources_query(&req, "s");
        assert!(q.contains("mediaType=tv"));
        assert!(q.contains("totalSeasons=5"));
        assert!(q.contains("seasonId=2"));
        assert!(q.contains("episodeId=3"));
    }

    #[test]
    fn parse_sources_extracts_urls_and_subtitles() {
        let body = r#"{"sources":[
            {"url":"https://a/1.m3u8","quality":"1080p"},
            {"url":"https://a/2.m3u8","quality":"720p","label":"Reno"},
            {"quality":"480p"}
        ],"subtitles":[{"url":"https://s/en.vtt","language":"en","name":"English"}]}"#;
        let (sources, subs) = parse_sources(body).unwrap();
        assert_eq!(sources.len(), 2); // the URL-less entry is dropped
        assert_eq!(sources[0].url, "https://a/1.m3u8");
        assert_eq!(sources[1].label, "Reno");
        assert_eq!(subs.len(), 1);
        assert_eq!(subs[0].language, "en");
    }

    #[test]
    fn sorted_sources_puts_4k_first() {
        let s = sorted_sources(vec![
            src("a", "720p"),
            src("b", "4K"),
            src("c", "1080p"),
        ]);
        assert_eq!(s[0].quality, "4K");
        assert_eq!(s[1].quality, "1080p");
        assert_eq!(s[2].quality, "720p");
    }

    #[test]
    fn normalize_media_type_maps_aliases() {
        assert_eq!(normalize_media_type(&Some("movie".into())), "movie");
        assert_eq!(normalize_media_type(&Some("tv".into())), "tv");
        assert_eq!(normalize_media_type(&Some("series".into())), "tv");
        assert_eq!(normalize_media_type(&Some("SHOW".into())), "tv");
        assert_eq!(normalize_media_type(&None), "movie");
    }

    #[test]
    fn guard_ad_url_blocks_ad_and_allows_legit_manifests() {
        // download + play share this guard, so it must refuse ad/tracking URLs...
        assert!(guard_ad_url("https://pubads.g.doubleclick.net/gampad/ads?x=1").is_err());
        assert!(guard_ad_url("https://imasdk.googleapis.com/js/sdkloader/ima3.js").is_err());
        assert!(guard_ad_url("https://cdn.example/vast.xml").is_err());
        // ...and hand a normal CDN manifest through untouched.
        assert!(guard_ad_url("https://moon.goldenkite.top/hls/abc/master.m3u8").is_ok());
        // "vast" only matches on token boundaries, never inside a word.
        assert!(guard_ad_url("https://cdn.example/devastating/stream.m3u8").is_ok());
    }

    #[test]
    fn same_origin_ignores_trailing_slash_and_query() {
        let site: reqwest::Url = "https://www.movy.sc".parse().unwrap();
        let landed: reqwest::Url = "https://www.movy.sc/".parse().unwrap();
        let with_path: reqwest::Url = "https://www.movy.sc/?utm=1#frag".parse().unwrap();
        let other: reqwest::Url = "https://evil.example/".parse().unwrap();
        let port: reqwest::Url = "https://www.movy.sc:8443/".parse().unwrap();
        assert!(same_origin(&site, &landed));
        assert!(same_origin(&site, &with_path));
        assert!(!same_origin(&site, &other));
        assert!(!same_origin(&site, &port));
    }

    // ---- new coverage beyond the source tests ----

    #[test]
    fn challenge_titles_are_detected_case_insensitively() {
        assert!(is_challenge_title("Just a moment..."));
        assert!(is_challenge_title("Attention Required! | Cloudflare"));
        assert!(is_challenge_title("Checking your browser before accessing"));
        assert!(!is_challenge_title("Movy - watch anything"));
    }

    #[test]
    fn parse_seed_body_requires_a_non_empty_seed() {
        assert_eq!(parse_seed_body(r#"{"seed":"abc","ttlMs":30000}"#).unwrap(), "abc");
        assert!(parse_seed_body(r#"{"seed":""}"#).is_err());
        assert!(parse_seed_body(r#"{}"#).is_err());
        assert!(parse_seed_body("not json").is_err());
    }

    #[test]
    fn resolved_from_sorts_and_picks_best() {
        let r = resolved_from(
            "miami",
            vec![src("https://a/720.m3u8", "720p"), src("https://a/4k.m3u8", "4K")],
            vec![],
        );
        assert_eq!(r.lane, "miami");
        assert_eq!(r.m3u8_url, "https://a/4k.m3u8");
        assert_eq!(r.referer, MEDIA_REFERER);
        assert_eq!(pick_source(&r, None).unwrap().url, "https://a/4k.m3u8");
        assert_eq!(pick_source(&r, Some(1)).unwrap().quality, "720p");
        assert!(pick_source(&r, Some(5)).is_err());
        assert!(pick_source(&MovyResolved::default(), None).is_err());
    }

    #[test]
    fn init_js_keeps_both_trigger_phrases() {
        // Guard against accidental truncation of the page script SRC3 injects.
        for needle in ["__movyPoll", "__movyFetch", "__movyReady", "window.__movyBlockInfo"] {
            assert!(INIT_JS.contains(needle), "INIT_JS missing {needle}");
        }
    }

    #[test]
    fn init_js_fetch_omits_cross_origin_credentials() {
        // Live regression (2026-12-24): the wecollege API is cross-origin from
        // movy.sc and answers `Access-Control-Allow-Origin: *`, which a browser
        // rejects for a *credentialed* request — `fetch` then throws
        // "TypeError: Failed to fetch" and the seed never arrives. The page
        // fetch must therefore NOT request credentials.
        assert!(
            !INIT_JS.contains("credentials:"),
            "INIT_JS must not set a credentials option on the cross-origin API fetch"
        );
        assert!(
            INIT_JS.contains("fetch(url, { headers: { 'Accept': '*/*' } })"),
            "INIT_JS must keep the credential-free page fetch"
        );
    }

    #[test]
    fn header_fields_carry_referer_and_ua() {
        let h = mpv_header_fields();
        assert!(h.starts_with("Referer: https://www.movy.sx/,User-Agent: Mozilla/5.0"));
    }

    type LaneOut = Result<Option<(Vec<MovySource>, Vec<MovySubtitle>)>, LaneError>;

    /// Scripted fake transport for the lane walk.
    struct Fake {
        seeds: Vec<Result<String, String>>,
        seed_calls: usize,
        /// lane -> scripted results, consumed in order (last one repeats).
        lanes: std::collections::HashMap<&'static str, Vec<LaneOut>>,
        lane_calls: Vec<String>,
    }

    impl Fake {
        fn new(seeds: Vec<Result<String, String>>) -> Self {
            Self {
                seeds,
                seed_calls: 0,
                lanes: Default::default(),
                lane_calls: Vec::new(),
            }
        }
        fn lane(mut self, name: &'static str, r: LaneOut) -> Self {
            self.lanes.entry(name).or_default().push(r);
            self
        }
    }

    impl LaneFetcher for Fake {
        fn fetch_seed(&mut self, _media_id: i64) -> Result<String, String> {
            let i = self.seed_calls.min(self.seeds.len().saturating_sub(1));
            self.seed_calls += 1;
            self.seeds.get(i).cloned().unwrap_or_else(|| Ok("seed0".into()))
        }
        fn fetch_lane(
            &mut self,
            lane: &str,
            _req: &MovyRequest,
            _seed: &str,
        ) -> LaneOut {
            self.lane_calls.push(lane.to_string());
            match self.lanes.get_mut(lane) {
                Some(v) if v.len() > 1 => v.remove(0),
                Some(v) if !v.is_empty() => v[0].clone(),
                _ => Ok(None),
            }
        }
    }

    #[test]
    fn lane_walk_skips_empty_and_stops_at_first_hit() {
        let req = MovyRequest { tmdb_id: 27205, ..Default::default() };
        let mut f = Fake::new(vec![Ok("seedA".into())])
            .lane("miami", Err(LaneError::new(Some(404), "miami: HTTP 404")))
            .lane("boise", Ok(None))
            .lane("nashville", Ok(Some((vec![src("https://a/1.m3u8", "1080p")], vec![]))));
        let r = resolve_with(&mut f, &req, &["miami", "boise", "nashville", "chicago"], None).unwrap();
        assert_eq!(r.lane, "nashville");
        assert_eq!(r.m3u8_url, "https://a/1.m3u8");
        assert_eq!(f.lane_calls, vec!["miami", "boise", "nashville"]);
        assert_eq!(f.seed_calls, 1);
    }

    #[test]
    fn lane_walk_reseeds_once_on_401_and_retries_the_lane() {
        let req = MovyRequest { tmdb_id: 550, ..Default::default() };
        let mut f = Fake::new(vec![Ok("stale".into()), Ok("fresh".into())])
            .lane("boise", Err(LaneError::new(Some(401), "boise: HTTP 401")))
            .lane("boise", Ok(Some((vec![src("https://b/1.m3u8", "1080p")], vec![]))))
            .lane("miami", Ok(Some((vec![src("https://a/1.m3u8", "1080p")], vec![]))));
        let r = resolve_with(&mut f, &req, &["boise", "miami"], None).unwrap();
        assert_eq!(r.lane, "boise");
        assert_eq!(r.m3u8_url, "https://b/1.m3u8");
        assert_eq!(f.seed_calls, 2);
        assert_eq!(f.lane_calls, vec!["boise", "boise"]);
    }

    #[test]
    fn lane_walk_reports_retry_and_reseed_failures() {
        let req = MovyRequest { tmdb_id: 550, ..Default::default() };
        let mut f = Fake::new(vec![Ok("s1".into()), Err("seed endpoint down".into())])
            .lane("miami", Err(LaneError::new(Some(401), "miami: HTTP 401")));
        let e = resolve_with(&mut f, &req, &["miami"], None).unwrap_err();
        assert!(e.contains("re-seed failed: seed endpoint down"), "{e}");
        assert!(e.contains("tmdbId 550"), "{e}");

        // 401 then retry yields no sources: both errors are surfaced, last wins.
        let mut f = Fake::new(vec![Ok("s1".into()), Ok("s2".into())])
            .lane("miami", Err(LaneError::new(Some(401), "miami: HTTP 401")))
            .lane("miami", Ok(None))
            .lane("boise", Err(LaneError::new(Some(500), "boise: HTTP 500")));
        let e = resolve_with(&mut f, &req, &["miami", "boise"], None).unwrap_err();
        assert!(e.contains("last: boise: HTTP 500"), "{e}");
    }

    #[test]
    fn lane_walk_requires_positive_tmdb_id_and_honours_zero_budget() {
        let req = MovyRequest { tmdb_id: 0, ..Default::default() };
        let mut f = Fake::new(vec![Ok("s".into())]);
        assert!(resolve_with(&mut f, &req, &["miami"], None).unwrap_err().contains("positive tmdb_id"));
        assert_eq!(f.seed_calls, 0);

        let req = MovyRequest { tmdb_id: 1, ..Default::default() };
        let mut f = Fake::new(vec![Ok("s".into())]);
        let e = resolve_with(&mut f, &req, &["miami"], Some(Duration::ZERO)).unwrap_err();
        assert!(e.contains("lane budget exceeded"), "{e}");
        assert!(f.lane_calls.is_empty());
    }

    // ---- seed lifecycle + full resolve (SeedProvider seam) ----

    const READY_OK: &str =
        r#"{"ready":true,"blocked":false,"title":"Movy","href":"https://www.movy.sc/"}"#;
    const READY_CHALLENGE: &str =
        r#"{"ready":false,"blocked":true,"kind":"challenge","title":"Just a moment...","href":"https://www.movy.sc/"}"#;

    /// Scripted fake page transport. `eval_js` answers the three INIT_JS probes:
    /// `__movyReady` replays `ready`, `__movyPoll` replays `fetches`, and
    /// `__movyFetch` just starts. Uses the trait's default `wait_ready`, so the
    /// ready sequence genuinely drives the wait loop.
    #[derive(Default)]
    struct FakeProvider {
        ready: Vec<String>,
        ready_calls: usize,
        fetches: Vec<(u16, String)>,
        fetch_calls: usize,
        navigated: Vec<String>,
    }

    impl FakeProvider {
        fn new() -> Self {
            Self::default()
        }
        fn ready(mut self, seq: Vec<&str>) -> Self {
            self.ready = seq.into_iter().map(str::to_string).collect();
            self
        }
        fn fetch(mut self, status: u16, body: &str) -> Self {
            self.fetches.push((status, body.to_string()));
            self
        }
    }

    impl SeedProvider for FakeProvider {
        fn eval_js(&mut self, js: &str) -> Result<String, String> {
            if js.contains("__movyReady") {
                let i = self.ready_calls.min(self.ready.len().saturating_sub(1));
                self.ready_calls += 1;
                return Ok(self
                    .ready
                    .get(i)
                    .cloned()
                    .unwrap_or_else(|| READY_OK.to_string()));
            }
            if js.contains("__movyPoll") {
                let i = self.fetch_calls.min(self.fetches.len().saturating_sub(1));
                self.fetch_calls += 1;
                let (status, body) = self
                    .fetches
                    .get(i)
                    .cloned()
                    .unwrap_or((200, r#"{"seed":"seed0","ttlMs":30000}"#.to_string()));
                let out = serde_json::json!({ "status": status, "body": body }).to_string();
                return Ok(
                    serde_json::json!({ "state": "done", "out": out, "err": null }).to_string(),
                );
            }
            // __movyFetch start
            Ok(r#"{"started":true}"#.to_string())
        }
        fn navigate(&mut self, url: &str) -> Result<(), String> {
            self.navigated.push(url.to_string());
            Ok(())
        }
        fn page_title(&mut self) -> Result<String, String> {
            Ok("Movy".to_string())
        }
    }

    /// Records the request each lane saw (so resolve_episode's forced tv fields
    /// are observable) and answers one chosen lane.
    struct RecordingFetcher {
        seen: Vec<MovyRequest>,
        hit_lane: &'static str,
    }

    impl LaneFetcher for RecordingFetcher {
        fn fetch_seed(&mut self, _media_id: i64) -> Result<String, String> {
            Ok("unused".into())
        }
        fn fetch_lane(&mut self, lane: &str, req: &MovyRequest, _seed: &str) -> LaneOut {
            self.seen.push(req.clone());
            if lane == self.hit_lane {
                Ok(Some((vec![src("https://x/1.m3u8", "1080p")], vec![])))
            } else {
                Ok(None)
            }
        }
    }

    #[test]
    fn seed_expiry_and_reseed_budget_logic() {
        let now = Instant::now();
        let s = Seed::at("s", Duration::from_secs(30), now);
        assert!(!s.is_expired_at(now));
        assert!(!s.is_expired_at(now + Duration::from_secs(29)));
        assert!(s.is_expired_at(now + Duration::from_secs(30))); // TTL boundary
        assert!(s.is_expired_at(now + Duration::from_secs(31)));

        // needs_reseed: no seed -> seed; fresh seed -> reuse; 401 or expiry -> reseed.
        assert!(needs_reseed(None, now, None));
        assert!(!needs_reseed(Some(&s), now, None));
        assert!(needs_reseed(Some(&s), now, Some(401)));
        assert!(needs_reseed(Some(&s), now + Duration::from_secs(30), None));
        assert!(!needs_reseed(Some(&s), now, Some(500)));

        // bounded re-seed budget
        assert!(reseed_allowed(0));
        assert!(reseed_allowed(MAX_RESEEDS - 1));
        assert!(!reseed_allowed(MAX_RESEEDS));
        assert!(!reseed_allowed(MAX_RESEEDS + 5));

        // SeedCache honours the TTL and clears.
        let mut c = SeedCache::default();
        assert!(c.get(now).is_none());
        c.put(Seed::at("abc", Duration::from_secs(30), now));
        assert_eq!(c.get(now).unwrap().value(), "abc");
        assert!(c.get(now + Duration::from_secs(30)).is_none());
        c.clear();
        assert!(c.get(now).is_none());
    }

    #[test]
    fn parse_seed_response_reads_ttl_and_defaults_it() {
        let (s, ttl) = parse_seed_response(r#"{"seed":"abc","ttlMs":15000}"#).unwrap();
        assert_eq!(s, "abc");
        assert_eq!(ttl, Duration::from_millis(15000));
        let (s, ttl) = parse_seed_response(r#"{"seed":"abc"}"#).unwrap();
        assert_eq!(s, "abc");
        assert_eq!(ttl, SEED_TTL);
        assert!(parse_seed_response(r#"{"seed":""}"#).is_err());
        assert!(parse_seed_response(r#"{}"#).is_err());
        assert!(parse_seed_response("not json").is_err());
    }

    #[test]
    fn parse_ready_decodes_page_state() {
        let r = parse_ready(READY_CHALLENGE);
        assert!(!r.ready);
        assert!(r.blocked);
        assert_eq!(r.kind, "challenge");
        assert!(is_page_challenge(r.blocked, &r.title));
        let ok = parse_ready(READY_OK);
        assert!(ok.ready);
        assert!(!is_challenge_title(&ok.title));
        assert!(!is_page_challenge(ok.blocked, &ok.title));
        // a malformed probe is "not ready, not blocked" (retried, not mistaken
        // for a challenge).
        let bad = parse_ready("not json");
        assert!(!bad.ready && !bad.blocked && bad.kind.is_empty());
    }

    #[test]
    fn url_helpers_build_seed_and_lane_urls() {
        assert_eq!(seed_url(27205), "https://api.wecollege.net/seed?mediaId=27205");
        let req = MovyRequest {
            tmdb_id: 550,
            media_type: Some("movie".into()),
            ..Default::default()
        };
        let u = lane_url("miami", &req, "abcd");
        assert!(u.starts_with("https://api.wecollege.net/miami/sources?"), "{u}");
        assert!(u.contains("tmdbId=550"), "{u}");
        assert!(u.contains("seed=abcd"), "{u}");
        assert!(u.contains("enc=2"), "{u}");
    }

    #[test]
    fn resolve_title_happy_path_combines_seed_and_lane() {
        let req = MovyRequest {
            tmdb_id: 27205,
            title: Some("Inception".into()),
            ..Default::default()
        };
        let mut sp = FakeProvider::new()
            .fetch(200, r#"{"seed":"S","ttlMs":30000}"#)
            .ready(vec![READY_OK]);
        let mut lf = Fake::new(vec![])
            .lane("miami", Err(LaneError::new(Some(404), "miami: HTTP 404")))
            .lane(
                "boise",
                Ok(Some((
                    vec![src("https://b/720.m3u8", "720p"), src("https://b/4k.m3u8", "4K")],
                    vec![],
                ))),
            );
        let p = resolve_title(&mut sp, &mut lf, &req, None).unwrap();
        assert_eq!(p.url, "https://b/4k.m3u8");
        assert_eq!(p.quality, "4K");
        assert_eq!(p.resolved.lane, "boise");
        assert!(p
            .headers
            .starts_with("Referer: https://www.movy.sx/,User-Agent: Mozilla/5.0"));
        assert_eq!(sp.navigated, vec![SITE.to_string()]);
        assert_eq!(sp.fetch_calls, 1); // exactly one seed fetch
        assert_eq!(lf.lane_calls, vec!["miami", "boise"]);
    }

    #[test]
    fn resolve_title_waits_through_challenge_page_before_seeding() {
        let req = MovyRequest { tmdb_id: 550, ..Default::default() };
        let mut sp = FakeProvider::new()
            .fetch(200, r#"{"seed":"S2","ttlMs":30000}"#)
            .ready(vec![READY_CHALLENGE, READY_OK]);
        let mut lf = Fake::new(vec![]).lane(
            "miami",
            Ok(Some((vec![src("https://a/1.m3u8", "1080p")], vec![]))),
        );
        let p = resolve_title(&mut sp, &mut lf, &req, None).unwrap();
        assert_eq!(p.url, "https://a/1.m3u8");
        assert_eq!(sp.ready_calls, 2); // the challenge, then the cleared page
        assert_eq!(sp.fetch_calls, 1);
    }

    #[test]
    fn resolve_title_errors_when_all_lanes_fail() {
        let req = MovyRequest { tmdb_id: 550, ..Default::default() };
        let mut sp = FakeProvider::new().fetch(200, r#"{"seed":"S","ttlMs":30000}"#);
        let mut lf = Fake::new(vec![])
            .lane("miami", Err(LaneError::new(Some(500), "miami: HTTP 500")))
            .lane("boise", Ok(None));
        let e = resolve_title(&mut sp, &mut lf, &req, None).unwrap_err();
        assert!(e.contains("tmdbId 550"), "{e}");
        assert!(e.contains("last: miami: HTTP 500"), "{e}");
        // every lane was visited (the un-scripted ones answered Ok(None)).
        assert_eq!(lf.lane_calls.len(), LANES.len());
    }

    #[test]
    fn resolve_title_reseeds_on_401_and_errors_when_budget_exhausted() {
        let req = MovyRequest { tmdb_id: 550, ..Default::default() };
        let mut sp = FakeProvider::new().fetch(200, r#"{"seed":"S","ttlMs":30000}"#);
        let mut lf = Fake::new(vec![]);
        for lane in ["miami", "boise", "nashville", "chicago"] {
            lf = lf.lane(lane, Err(LaneError::new(Some(401), format!("{lane}: HTTP 401"))));
        }
        let e = resolve_title(&mut sp, &mut lf, &req, None).unwrap_err();
        assert!(e.contains("re-seed budget exhausted"), "{e}");
        // one initial seed plus MAX_RESEEDS refreshes — never unbounded.
        assert_eq!(sp.fetch_calls, 1 + MAX_RESEEDS);
    }

    #[test]
    fn resolve_episode_forces_tv_season_and_episode() {
        let req = MovyRequest {
            tmdb_id: 1396,
            title: Some("Breaking Bad".into()),
            ..Default::default()
        };
        let mut sp = FakeProvider::new().fetch(200, r#"{"seed":"S","ttlMs":30000}"#);
        let mut lf = RecordingFetcher {
            seen: Vec::new(),
            hit_lane: "miami",
        };
        let p = resolve_episode(&mut sp, &mut lf, &req, 2, 3, None).unwrap();
        assert_eq!(p.url, "https://x/1.m3u8");
        let r = &lf.seen[0];
        assert_eq!(r.media_type.as_deref(), Some("tv"));
        assert_eq!(r.season, Some(2));
        assert_eq!(r.episode, Some(3));
    }

    #[test]
    fn parsed_constants_are_unchanged() {
        assert_eq!(LANES.len(), 19);
        assert_eq!(LANES[0], "miami");
        assert_eq!(LANES[1], "boise");
        assert_eq!(*LANES.last().unwrap(), "anikoto");
        assert_eq!(UA, "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36");
        assert_eq!(SITE, "https://www.movy.sc");
        assert_eq!(API, "https://api.wecollege.net");
        assert_eq!(MEDIA_REFERER, "https://www.movy.sx/");
        assert_eq!(SEED_TTL, Duration::from_secs(30));
        assert_eq!(MAX_RESEEDS, 3);
        assert_eq!(READY_TIMEOUT, Duration::from_secs(60));
        assert_eq!(REQ_TIMEOUT, Duration::from_secs(25));
        assert_eq!(LANE_BUDGET, Duration::from_secs(40));
    }
}
