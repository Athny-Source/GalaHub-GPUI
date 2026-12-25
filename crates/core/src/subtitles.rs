//! Subtitle auto-fetch via the OpenSubtitles **legacy REST** API (ported from
//! `E:/MediaHub/src-tauri/src/subtitles.rs`).
//!
//! Tauri-free port: the `#[tauri::command]` wrappers and every mpv touch point
//! (`subtitle_state`, `subtitle_toggle`, `load_into_mpv`, `auto_load_sidecar`)
//! wait for the mpv port (MP1/MP3). What lives here is the whole pure/HTTP half:
//! settings read/write against a caller-supplied `&Connection`, the language
//! allowlist, title/year parsing + OpenSubtitles moviehash, the legacy REST
//! search (ranked), `.gz` decode, atomic cache write, cache-stem/dedupe lookup,
//! and sidecar detection next to a local media file.
//!
//! Unlike the Tauri module this never opens hub.db itself: settings go through
//! [`db::settings_get`] / [`settings_set`] on a connection the caller owns, so
//! read-only callers stay read-only. Settings *writes* go through the `writes`
//! single door: [`settings_set_gated`] checks [`writes::WriteGate`], backs
//! hub.db up once per session and sets a busy timeout; the ungated
//! [`settings_set`] refuses with [`WRITE_GATE_MSG`]. [`cache_dir`] is the only
//! filesystem write
//! (creates `%APPDATA%/media-hub/subs/`), same as the source.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use rusqlite::Connection;
use serde::Serialize;

use crate::db;
use crate::writes::{self, WriteGate};

/// Hard cap on the decoded size of a downloaded subtitle (16 MiB). A crafted
/// gzip that expands past this is refused honestly instead of exhausting memory
/// (decompression bomb, A3-06).
pub const MAX_DECODED_SUBTITLE_BYTES: u64 = 16 * 1024 * 1024;

/// Honest refusal returned by the ungated subtitle write door.
pub const WRITE_GATE_MSG: &str =
    "subtitle writes require the write gate (use settings_set_gated)";

/// The single subtitle write door: refuse when the gate is closed, otherwise
/// set a 5 s busy timeout and (for a file-backed connection) take the backup
/// the `writes` module guarantees before the first mutation.
fn gate_and_backup(conn: &Connection, gate: &WriteGate) -> Result<(), String> {
    if !gate.is_allowed() {
        return Err(WRITE_GATE_MSG.to_string());
    }
    let _ = conn.busy_timeout(Duration::from_secs(5));
    if let Some(p) = conn.path().filter(|p| !p.is_empty()) {
        writes::backup_db(Path::new(p), writes::now_unix())
            .map_err(|e| format!("subtitle backup: {e}"))?;
    }
    Ok(())
}

const OS_SEARCH: &str = "https://rest.opensubtitles.org/search";
const SETTING_AUTO: &str = "subtitle_auto";
const SETTING_LANG: &str = "subtitle_lang";

/// Preferred language settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SubtitleSettings {
    /// Auto-fetch on playback start.
    pub auto: bool,
    /// Preferred 2-letter language code (e.g. "en").
    pub lang: String,
}

/// Read the subtitle settings from `conn` (defaults: auto on, lang "en").
/// An absent table or unreadable row falls back to the defaults — same
/// behaviour as the source's `read_setting`. The language is sanitised on
/// read so a hand-edited settings row can never yield a filename-unsafe value.
pub fn get_settings(conn: &Connection) -> SubtitleSettings {
    let read = |k: &str| db::settings_get(conn, k).ok().flatten();
    let auto = read(SETTING_AUTO).map(|v| v != "0").unwrap_or(true);
    let lang = sanitize_lang(&read(SETTING_LANG).unwrap_or_default());
    SubtitleSettings { auto, lang }
}

/// Persist auto + language. The language is validated against the strict
/// `[A-Za-z0-9_-]{1,16}` allowlist and rejected otherwise (security #4 — never
/// store a value that could traverse out of the cache dir). Blank → "en".
///
/// **Ungated — writes nothing.** Use [`settings_set_gated`].
pub fn settings_set(_conn: &Connection, _auto: bool, _lang: &str) -> Result<SubtitleSettings, String> {
    Err(WRITE_GATE_MSG.to_string())
}

/// Gated [`settings_set`] — the only door that may write the subtitle settings.
pub fn settings_set_gated(
    conn: &Connection,
    gate: &WriteGate,
    auto: bool,
    lang: &str,
) -> Result<SubtitleSettings, String> {
    gate_and_backup(conn, gate)?;
    settings_set_inner(conn, auto, lang)
}

fn settings_set_inner(conn: &Connection, auto: bool, lang: &str) -> Result<SubtitleSettings, String> {
    let lang = lang.trim().to_ascii_lowercase();
    let lang = if lang.is_empty() { "en".to_string() } else { lang };
    if !valid_lang(&lang) {
        return Err(format!(
            "invalid language code {lang:?}: expected 1-16 characters of [A-Za-z0-9_-]"
        ));
    }
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
    )
    .map_err(|e| format!("init settings schema: {e}"))?;
    let put = |k: &str, v: &str| -> Result<(), String> {
        conn.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            rusqlite::params![k, v],
        )
        .map(|_| ())
        .map_err(|e| format!("write setting {k}: {e}"))
    };
    put(SETTING_AUTO, if auto { "1" } else { "0" })?;
    put(SETTING_LANG, &lang)?;
    Ok(get_settings(conn))
}

/// The subtitles cache directory: `<app_data_dir>/subs/`.
pub fn cache_dir() -> Option<PathBuf> {
    let dir = crate::paths::app_data_dir()?.join("subs");
    let _ = std::fs::create_dir_all(&dir);
    Some(dir)
}

/// Pure: `<appdata>/media-hub/subs`, created on demand.
pub fn cache_dir_under(appdata: &Path) -> PathBuf {
    let dir = appdata.join("media-hub").join("subs");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// OpenSubtitles uses 3-letter ISO-639-2 codes for `sublanguageid`.
pub fn lang3(lang: &str) -> &'static str {
    match lang.trim().to_ascii_lowercase().as_str() {
        "en" | "eng" => "eng",
        "es" | "spa" => "spa",
        "fr" | "fre" => "fre",
        "de" | "ger" => "ger",
        "pt" | "por" => "por",
        "it" | "ita" => "ita",
        "nl" | "dut" => "dut",
        "pl" | "pol" => "pol",
        "ru" | "rus" => "rus",
        "ja" | "jpn" => "jpn",
        "ko" | "kor" => "kor",
        "zh" | "chi" => "chi",
        "ar" | "ara" => "ara",
        "tr" | "tur" => "tur",
        "sv" | "swe" => "swe",
        "no" | "nor" => "nor",
        "da" | "dan" => "dan",
        "fi" | "fin" => "fin",
        "hi" | "hin" => "hin",
        "cs" | "cze" => "cze",
        "hu" | "hun" => "hun",
        "el" | "ell" => "ell",
        "he" | "heb" => "heb",
        "ro" | "rum" => "rum",
        "uk" | "ukr" => "ukr",
        _ => "eng",
    }
}

/// Strict allowlist for a subtitle language code: 1–16 chars of `[A-Za-z0-9_-]`.
/// Anything else — path separators, `..`, spaces, control chars — is rejected so
/// the value can never be interpolated into a cache filename as a path-traversal
/// sequence (security finding #4).
pub fn valid_lang(lang: &str) -> bool {
    let n = lang.len();
    (1..=16).contains(&n)
        && lang
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Coerce a stored language to a filename-safe value, defaulting to `"en"`.
pub fn sanitize_lang(lang: &str) -> String {
    if valid_lang(lang) { lang.to_string() } else { "en".to_string() }
}

// ---------------------------------------------------------------------------
// Title / year parsing + OpenSubtitles file hash
// ---------------------------------------------------------------------------

fn is_release_tag(t: &str) -> bool {
    let l = t.to_ascii_lowercase();
    const TAGS: &[&str] = &[
        "1080p", "720p", "2160p", "480p", "4k", "uhd", "hdr", "hdr10", "dv", "bluray", "blu-ray",
        "brrip", "bdrip", "webrip", "web-dl", "webdl", "web", "hdrip", "dvdrip", "dvd", "remux",
        "proper", "repack", "extended", "unrated", "multi", "dual", "dubbed", "subbed", "aac",
        "ac3", "dts", "ddp", "dd5", "truehd", "atmos",
    ];
    if TAGS.contains(&l.as_str()) {
        return true;
    }
    l.starts_with("x26") || l.starts_with("h26") || l.starts_with("hevc") || l.starts_with("avc")
}

/// Derive `(title, year)` from a filename or media title. Strips the extension,
/// dot/underscore separators, parenthesised year, and release tags.
pub fn parse_title_year(raw: &str) -> (String, Option<u32>) {
    let seg = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let stem = match seg.rsplit_once('.') {
        Some((a, b))
            if !a.is_empty()
                && b.len() <= 4
                && b.chars().all(|c| c.is_ascii_alphanumeric()) =>
        {
            a
        }
        _ => seg,
    };
    let cleaned: String = stem
        .chars()
        .map(|c| match c {
            '.' | '_' => ' ',
            '(' | ')' | '[' | ']' => ' ',
            _ => c,
        })
        .collect();

    let mut year: Option<u32> = None;
    let mut words: Vec<String> = Vec::new();
    for tok in cleaned.split_whitespace() {
        if year.is_none() && tok.len() == 4 && tok.chars().all(|c| c.is_ascii_digit()) {
            let y: u32 = tok.parse().unwrap_or(0);
            if (1900..=2100).contains(&y) {
                year = Some(y);
                continue;
            }
        }
        if is_release_tag(tok) {
            break;
        }
        words.push(tok.to_string());
    }
    let title = if words.is_empty() {
        cleaned.trim().to_string()
    } else {
        words.join(" ")
    };
    (title, year)
}

/// OpenSubtitles "moviehash": sum of the first and last 64 KiB read as
/// little-endian u64 words, plus the file size. `None` for files < 128 KiB.
pub fn os_hash(path: &Path) -> Option<(u64, u64)> {
    use std::io::{Seek, SeekFrom};
    let meta = std::fs::metadata(path).ok()?;
    let size = meta.len();
    if size < 131_072 {
        return None;
    }
    let mut f = std::fs::File::open(path).ok()?;
    let mut buf = [0u8; 65536];
    let mut hash: u64 = size;
    f.read_exact(&mut buf).ok()?;
    for chunk in buf.chunks_exact(8) {
        hash = hash.wrapping_add(u64::from_le_bytes(chunk.try_into().ok()?));
    }
    f.seek(SeekFrom::End(-65536)).ok()?;
    f.read_exact(&mut buf).ok()?;
    for chunk in buf.chunks_exact(8) {
        hash = hash.wrapping_add(u64::from_le_bytes(chunk.try_into().ok()?));
    }
    Some((hash, size))
}

/// Stable FNV-1a 64-bit hash of a string (used for the cache key).
pub fn fnv1a(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn slugify(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if (c == ' ' || c == '-' || c == '_') && !out.ends_with('_') {
            out.push('_');
        }
    }
    let t = out.trim_matches('_').to_string();
    if t.len() > 40 {
        // ASCII-only by construction, so byte 40 is a char boundary.
        t[..40].to_string()
    } else {
        t
    }
}

/// Extension-agnostic cache stem: `<hash16>_<slug-title>_<lang>`.
/// Local files use the OpenSubtitles moviehash (FNV fallback for < 128 KiB);
/// URLs use the FNV of `title|year`.
pub fn cache_stem(path: &str, title: &str, year: Option<u32>, lang: &str) -> String {
    let is_local = !path.contains("://");
    let hash_hex = if is_local {
        os_hash(Path::new(path))
            .map(|(h, _)| format!("{h:016x}"))
            .unwrap_or_else(|| format!("{:016x}", fnv1a(&format!("{title}|{year:?}"))))
    } else {
        format!("{:016x}", fnv1a(&format!("{title}|{year:?}")))
    };
    format!("{hash_hex}_{}_{}", slugify(title), lang)
}

/// Subtitle extensions recognised for sidecar detection, in preference order.
pub const SIDECAR_EXTS: [&str; 4] = ["srt", "vtt", "ass", "ssa"];

/// Find an already-cached, non-empty subtitle for `stem` in `dir`.
/// `None` when nothing matches — no network here.
pub fn find_cached(dir: &Path, stem: &str) -> Option<PathBuf> {
    SIDECAR_EXTS
        .iter()
        .map(|ext| dir.join(format!("{stem}.{ext}")))
        .find(|p| p.is_file() && std::fs::metadata(p).map(|m| m.len() > 0).unwrap_or(false))
}

// ---------------------------------------------------------------------------
// OpenSubtitles legacy REST
// ---------------------------------------------------------------------------

/// Shared blocking HTTP client (legacy REST needs `X-User-Agent` to answer
/// with JSON; timeout 25 s).
fn client() -> Result<&'static reqwest::blocking::Client, String> {
    static CLIENT: OnceLock<Result<reqwest::blocking::Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            use reqwest::header::{HeaderMap, HeaderValue};
            let mut headers = HeaderMap::new();
            headers.insert("X-User-Agent", HeaderValue::from_static("TemporaryUserAgent"));
            reqwest::blocking::Client::builder()
                .default_headers(headers)
                .user_agent("GalaHub/0.1 (subtitle auto-fetch)")
                .timeout(Duration::from_secs(25))
                .build()
                .map_err(|e| format!("http client: {e}"))
        })
        .as_ref()
        .map_err(|e| e.clone())
}

/// A row from the legacy REST search, trimmed to the fields we use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OsRow {
    pub title: String,
    pub year: Option<u32>,
    pub format: String,
    pub downloads: u64,
    pub link: String,
}

/// Pure: parse the legacy REST JSON array, drop rows without a download link,
/// and rank them (exact normalised title > partial title > year match > srt >
/// popularity). Stable sort so equal scores keep the API's order.
pub fn parse_search_rows(body: &str, title: &str, year: Option<u32>) -> Result<Vec<OsRow>, String> {
    let json: serde_json::Value =
        serde_json::from_str(body).map_err(|e| format!("parse opensubtitles json: {e}"))?;
    let arr = json.as_array().cloned().unwrap_or_default();

    let mut rows: Vec<OsRow> = Vec::new();
    for r in arr {
        let link = r.get("SubDownloadLink").and_then(|v| v.as_str()).unwrap_or("");
        if link.is_empty() {
            continue;
        }
        let rtitle = r
            .get("MovieName")
            .and_then(|v| v.as_str())
            .or_else(|| r.get("MovieReleaseName").and_then(|v| v.as_str()))
            .unwrap_or("")
            .trim()
            .to_string();
        let ryear = r
            .get("MovieYear")
            .and_then(|v| v.as_str())
            .and_then(|s| s.trim().parse::<u32>().ok());
        let format = r
            .get("SubFormat")
            .and_then(|v| v.as_str())
            .unwrap_or("srt")
            .to_string();
        let downloads = r
            .get("SubDownloadsCnt")
            .and_then(|v| v.as_str())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        rows.push(OsRow {
            title: rtitle,
            year: ryear,
            format,
            downloads,
            link: link.to_string(),
        });
    }

    let want = norm_lo(title);
    rows.sort_by(|a, b| score(b, &want, year).cmp(&score(a, &want, year)));
    Ok(rows)
}

/// Network: query `.../search/query-<title>/sublanguageid-<lang3>` and return
/// the ranked rows.
pub fn search_opensubtitles(
    title: &str,
    year: Option<u32>,
    lang: &str,
) -> Result<Vec<OsRow>, String> {
    let c = client()?;
    let enc_title = url_encode(title);
    let url = format!("{OS_SEARCH}/query-{enc_title}/sublanguageid-{}", lang3(lang));
    let resp = c.get(&url).send().map_err(|e| format!("opensubtitles request: {e}"))?;
    let code = resp.status();
    if !code.is_success() {
        return Err(format!("opensubtitles HTTP {code}"));
    }
    let text = resp.text().map_err(|e| format!("read body: {e}"))?;
    parse_search_rows(&text, title, year)
}

fn norm_lo(s: &str) -> String {
    s.to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == ' ')
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn score(r: &OsRow, want: &str, year: Option<u32>) -> i64 {
    let mut s: i64 = 0;
    let rt = norm_lo(&r.title);
    if rt == *want {
        s += 10_000;
    } else if rt.contains(want) || want.contains(&rt) {
        s += 3_000;
    }
    if let (Some(y), Some(ry)) = (year, r.year) {
        if y == ry {
            s += 5_000;
        }
    }
    if r.format.eq_ignore_ascii_case("srt") {
        s += 200;
    }
    s + (r.downloads.min(2_000_000) as i64) / 100
}

/// Minimal percent-encoding for a path segment (spaces + reserved chars).
pub fn url_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        let c = b as char;
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~') {
            out.push(c);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Map an OpenSubtitles `SubFormat` to a safe cache-file extension. Unknown or
/// empty formats fall back to `"srt"` (L3).
pub fn sub_ext(format: &str) -> &'static str {
    match format.trim().to_ascii_lowercase().as_str() {
        "srt" => "srt",
        "vtt" | "webvtt" => "vtt",
        "ass" => "ass",
        "ssa" => "ssa",
        _ => "srt",
    }
}

/// A sibling temp path for an atomic write (same dir, unique name). L3.
fn unique_tmp(dest: &Path) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut s = dest.as_os_str().to_os_string();
    s.push(format!(".{}.{}.tmp", std::process::id(), nanos));
    PathBuf::from(s)
}

/// Write `bytes` to `dest` atomically: sibling temp file, then rename over the
/// destination so a partial file can never pass the `len() > 0` dedupe check.
pub fn write_atomic(dest: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = unique_tmp(dest);
    std::fs::write(&tmp, bytes).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, dest).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("rename {} -> {}: {e}", tmp.display(), dest.display())
    })
}

/// Pure: gunzip a payload when it carries the gzip magic (`1f 8b`), else pass
/// the raw bytes through (defensive). Empty payloads are an error.
///
/// The decoded size is capped at [`MAX_DECODED_SUBTITLE_BYTES`] via a streaming
/// read loop, so a crafted gzip (decompression bomb) is refused honestly
/// instead of exhausting memory (A3-06).
pub fn decode_subtitle_body(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let mut decoded: Vec<u8> = Vec::new();
    if bytes.len() >= 2 && bytes[0] == 0x1f && bytes[1] == 0x8b {
        // Read one byte past the cap so an over-limit stream is detected.
        let mut gz =
            flate2::read::GzDecoder::new(bytes).take(MAX_DECODED_SUBTITLE_BYTES + 1);
        gz.read_to_end(&mut decoded)
            .map_err(|e| format!("gunzip subtitle: {e}"))?;
        if decoded.len() as u64 > MAX_DECODED_SUBTITLE_BYTES {
            return Err(format!(
                "subtitle decompresses past the {MAX_DECODED_SUBTITLE_BYTES}-byte cap; refusing"
            ));
        }
    } else {
        if bytes.len() as u64 > MAX_DECODED_SUBTITLE_BYTES {
            return Err(format!(
                "subtitle is larger than the {MAX_DECODED_SUBTITLE_BYTES}-byte cap; refusing"
            ));
        }
        decoded.extend_from_slice(bytes);
    }
    if decoded.is_empty() {
        return Err("downloaded subtitle was empty".to_string());
    }
    Ok(decoded)
}

/// Network: download the `.gz` payload and write the decoded subtitle to `dest`
/// atomically.
pub fn download_and_gunzip(link: &str, dest: &Path) -> Result<(), String> {
    let c = client()?;
    let resp = c.get(link).send().map_err(|e| format!("download subtitle: {e}"))?;
    let code = resp.status();
    if !code.is_success() {
        return Err(format!("download subtitle HTTP {code}"));
    }
    let bytes = resp.bytes().map_err(|e| format!("read subtitle body: {e}"))?;
    let decoded = decode_subtitle_body(&bytes)?;
    write_atomic(dest, &decoded)
}

/// Outcome of [`fetch_subtitle`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubFetch {
    /// An existing, non-empty cache file was found (no network touched).
    Cached { dest: PathBuf },
    /// A subtitle was downloaded to `dest`.
    Loaded { year: Option<u32>, dest: PathBuf },
    /// The search returned no usable row.
    NoMatch,
}

/// Cache-first fetch: reuse a cached subtitle for the stem, else search
/// OpenSubtitles for `lang`, take the best row, download + decode into `dir`
/// with the row's real extension. Blocking — callers run it off the UI thread.
pub fn fetch_subtitle(
    dir: &Path,
    title: &str,
    year: Option<u32>,
    lang: &str,
    path_for_hash: &str,
) -> Result<SubFetch, String> {
    let lang = sanitize_lang(lang);
    let stem = cache_stem(path_for_hash, title, year, &lang);
    if let Some(dest) = find_cached(dir, &stem) {
        return Ok(SubFetch::Cached { dest });
    }
    let rows = search_opensubtitles(title, year, &lang)?;
    let Some(best) = rows.into_iter().next() else {
        return Ok(SubFetch::NoMatch);
    };
    let dest = dir.join(format!("{stem}.{}", sub_ext(&best.format)));
    download_and_gunzip(&best.link, &dest)?;
    Ok(SubFetch::Loaded { year: best.year, dest })
}

// ---------------------------------------------------------------------------
// Sidecar detection (same-stem sibling subtitle files)
// ---------------------------------------------------------------------------

/// Find a sidecar subtitle file sitting next to a local media file.
///
/// Pure: only inspects the media file's sibling directory, never the network
/// and never invents a path. Returns `None` when nothing matches.
///
/// Preference order: exact same-stem (`movie.mkv` -> `movie.srt`, class 0),
/// then language-tagged (`movie.en.srt`, class 1); each class prefers
/// `.srt` > `.vtt` > `.ass` > `.ssa`, then the lexicographically smallest
/// filename. Matching is ASCII-case-insensitive; a tagged stem must be
/// `<stem>.<tag>` with `<tag>` a single non-empty dot-free segment.
pub fn find_sidecar_for(media_path: &Path) -> Option<PathBuf> {
    let stem = media_path.file_stem()?.to_str()?;
    if stem.is_empty() {
        return None;
    }
    let dir = media_path.parent()?;
    let stem_lower = stem.to_ascii_lowercase();

    // (class: 0 = exact / 1 = tagged, ext_rank, file name, full path)
    let mut best: Option<(usize, usize, String, PathBuf)> = None;

    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = match path.file_name().and_then(|s| s.to_str()) {
            Some(n) => n,
            None => continue,
        };
        let (name_stem, name_ext) = match name.rsplit_once('.') {
            Some(x) => x,
            None => continue,
        };
        let ext_rank = match SIDECAR_EXTS
            .iter()
            .position(|e| name_ext.eq_ignore_ascii_case(e))
        {
            Some(r) => r,
            None => continue,
        };

        let class = if name_stem.eq_ignore_ascii_case(&stem_lower) {
            0
        } else {
            let (prefix, rest) = match (
                name_stem.get(..stem_lower.len()),
                name_stem.get(stem_lower.len()..),
            ) {
                (Some(p), Some(r)) => (p, r),
                _ => continue,
            };
            if !prefix.eq_ignore_ascii_case(&stem_lower) {
                continue;
            }
            let tag = match rest.strip_prefix('.') {
                Some(t) => t,
                None => continue,
            };
            if tag.is_empty() || tag.contains('.') {
                continue;
            }
            1
        };

        let better = match &best {
            Some((bc, br, bn, _)) => {
                (class, ext_rank) < (*bc, *br)
                    || ((class, ext_rank) == (*bc, *br) && name < bn.as_str())
            }
            None => true,
        };
        if better {
            best = Some((class, ext_rank, name.to_string(), path));
        }
    }

    best.map(|(_, _, _, p)| p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// Unique temp dir that removes itself (and its files) on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir().join(format!(
                "galahub_subtest_{tag}_{}_{}",
                std::process::id(),
                nanos
            ));
            fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }

        fn touch(&self, name: &str) -> PathBuf {
            let p = self.0.join(name);
            fs::write(&p, b"1\n00:00:00,000 --> 00:00:01,000\nhi\n").unwrap();
            p
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn mem_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
            .unwrap();
        conn
    }

    // --- sidecar detection (ported) ----------------------------------------

    #[test]
    fn exact_stem_srt_is_found() {
        let d = TempDir::new("exact");
        let media = d.touch("movie.mkv");
        let sub = d.touch("movie.srt");
        assert_eq!(find_sidecar_for(&media), Some(sub));
    }

    #[test]
    fn exact_prefers_srt_over_other_formats() {
        let d = TempDir::new("prefer");
        let media = d.touch("movie.mkv");
        let _ = d.touch("movie.ass");
        let _ = d.touch("movie.vtt");
        let srt = d.touch("movie.srt");
        assert_eq!(find_sidecar_for(&media), Some(srt));
    }

    #[test]
    fn language_tagged_is_found() {
        let d = TempDir::new("tagged");
        let media = d.touch("movie.mkv");
        let sub = d.touch("movie.en.srt");
        assert_eq!(find_sidecar_for(&media), Some(sub));
    }

    #[test]
    fn exact_beats_language_tagged() {
        let d = TempDir::new("exactwins");
        let media = d.touch("movie.mkv");
        let exact = d.touch("movie.srt");
        let _ = d.touch("movie.en.srt");
        assert_eq!(find_sidecar_for(&media), Some(exact));
    }

    #[test]
    fn tagged_prefers_srt_over_vtt() {
        let d = TempDir::new("tagsrt");
        let media = d.touch("movie.mkv");
        let _ = d.touch("movie.en.vtt");
        let srt = d.touch("movie.en.srt");
        assert_eq!(find_sidecar_for(&media), Some(srt));
    }

    #[test]
    fn dotted_stem_with_tagged_sidecar() {
        let d = TempDir::new("dotted");
        let media = d.touch("Movie.2020.1080p.mkv");
        let sub = d.touch("Movie.2020.1080p.en.srt");
        assert_eq!(find_sidecar_for(&media), Some(sub));
    }

    #[test]
    fn case_insensitive_stem_and_ext() {
        let d = TempDir::new("case");
        let media = d.touch("Movie.mkv");
        let sub = d.touch("MOVIE.SRT");
        assert_eq!(find_sidecar_for(&media), Some(sub));
    }

    #[test]
    fn none_when_no_sidecar() {
        let d = TempDir::new("none");
        let media = d.touch("movie.mkv");
        let _ = d.touch("other.srt");
        let _ = d.touch("movie.txt");
        assert_eq!(find_sidecar_for(&media), None);
    }

    #[test]
    fn none_for_missing_directory() {
        let dir = std::env::temp_dir().join("galahub_subtest_missing_does_not_exist");
        let media = dir.join("movie.mkv");
        assert_eq!(find_sidecar_for(&media), None);
    }

    #[test]
    fn multi_dot_tag_not_matched() {
        let d = TempDir::new("multidot");
        let media = d.touch("movie.mkv");
        let _ = d.touch("movie.something.else.srt");
        assert_eq!(find_sidecar_for(&media), None);
    }

    // --- SECURITY #4: language allowlist (path-traversal guard) -------------

    #[test]
    fn lang_allowlist_accepts_real_codes() {
        assert!(valid_lang("en"));
        assert!(valid_lang("en-US"));
        assert!(valid_lang("pt_BR"));
        assert!(valid_lang("zh-Hant"));
        assert!(valid_lang("a"));
        assert!(valid_lang(&"a".repeat(16)));
    }

    #[test]
    fn lang_allowlist_rejects_traversal_and_junk() {
        assert!(!valid_lang(""));
        assert!(!valid_lang("..\\..\\..\\evil"));
        assert!(!valid_lang("../../evil"));
        assert!(!valid_lang("en/us"));
        assert!(!valid_lang("en us"));
        assert!(!valid_lang("en.srt"));
        assert!(!valid_lang("c:"));
        assert!(!valid_lang("evil\0"));
        assert!(!valid_lang(&"a".repeat(17)));
    }

    #[test]
    fn sanitize_lang_defaults_on_bad_input() {
        assert_eq!(sanitize_lang("en"), "en");
        assert_eq!(sanitize_lang("en-US"), "en-US");
        assert_eq!(sanitize_lang("../../evil"), "en");
        assert_eq!(sanitize_lang("..\\..\\..\\evil"), "en");
        assert_eq!(sanitize_lang(""), "en");
    }

    // --- L3: real extension + atomic write ---------------------------------

    #[test]
    fn sub_ext_maps_known_and_defaults() {
        assert_eq!(sub_ext("srt"), "srt");
        assert_eq!(sub_ext("SRT"), "srt");
        assert_eq!(sub_ext("ass"), "ass");
        assert_eq!(sub_ext("vtt"), "vtt");
        assert_eq!(sub_ext("webvtt"), "vtt");
        assert_eq!(sub_ext("ssa"), "ssa");
        assert_eq!(sub_ext(""), "srt");
        assert_eq!(sub_ext("../evil"), "srt");
        assert_eq!(sub_ext("srt/../../evil"), "srt");
    }

    #[test]
    fn write_atomic_writes_and_leaves_no_temp() {
        let d = TempDir::new("atomic");
        let dest = d.0.join("clip.ass");
        write_atomic(&dest, b"1\n00:00:00,000 --> 00:00:01,000\nhi\n").unwrap();
        assert_eq!(
            fs::read(&dest).unwrap(),
            b"1\n00:00:00,000 --> 00:00:01,000\nhi\n"
        );
        let leftovers: Vec<_> = fs::read_dir(&d.0)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp file left behind: {leftovers:?}");
    }

    #[test]
    fn write_atomic_overwrites_existing() {
        let d = TempDir::new("overwrite");
        let dest = d.0.join("clip.srt");
        write_atomic(&dest, b"old").unwrap();
        write_atomic(&dest, b"new content").unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"new content");
    }

    // --- new tests ----------------------------------------------------------

    #[test]
    fn lang3_maps_known_codes_and_defaults() {
        assert_eq!(lang3("en"), "eng");
        assert_eq!(lang3("EN"), "eng");
        assert_eq!(lang3(" fr "), "fre");
        assert_eq!(lang3("ja"), "jpn");
        assert_eq!(lang3("eng"), "eng");
        assert_eq!(lang3("zz"), "eng");
    }

    #[test]
    fn parse_title_year_extracts_title_year_and_drops_tags() {
        assert_eq!(
            parse_title_year("D:/movies/The.Matrix.1999.1080p.BluRay.x264.mkv"),
            ("The Matrix".to_string(), Some(1999))
        );
        assert_eq!(
            parse_title_year("Severance (2022) S01E01 720p WEB-DL.mkv"),
            ("Severance S01E01".to_string(), Some(2022))
        );
        assert_eq!(
            parse_title_year("the_wire_s01e01.mkv"),
            ("the wire s01e01".to_string(), None)
        );
        assert_eq!(parse_title_year("2101.mkv"), ("2101".to_string(), None));
        assert_eq!(
            parse_title_year("2001 A Space Odyssey.mkv"),
            ("A Space Odyssey".to_string(), Some(2001))
        );
    }

    #[test]
    fn os_hash_needs_two_blocks_and_is_size_plus_words() {
        let d = TempDir::new("oshash");
        let small = d.0.join("small.bin");
        fs::write(&small, vec![0u8; 131_071]).unwrap();
        assert_eq!(os_hash(&small), None);

        // 128 KiB of zeros + 8 trailing bytes of 1u64: hash = size + 1
        // (first block all zeros; last block's final LE word is 1).
        let big = d.0.join("big.bin");
        let mut data = vec![0u8; 131_072];
        data.extend_from_slice(&1u64.to_le_bytes());
        fs::write(&big, &data).unwrap();
        let size = data.len() as u64;
        assert_eq!(os_hash(&big), Some((size + 1, size)));
        assert_eq!(os_hash(&d.0.join("missing.bin")), None);
    }

    #[test]
    fn slugify_and_cache_stem_are_filename_safe() {
        assert_eq!(slugify("The Matrix: Reloaded!"), "the_matrix_reloaded");
        assert_eq!(slugify(&"a".repeat(60)).len(), 40);

        let stem_url = cache_stem("https://example/x", "The Matrix", Some(1999), "en");
        assert_eq!(
            stem_url,
            format!("{:016x}_the_matrix_en", fnv1a("The Matrix|Some(1999)"))
        );
        let stem = cache_stem("C:/nope/short.mkv", "Short", None, "fr");
        assert!(stem.ends_with("_short_fr"));
        assert!(!stem.contains('/') && !stem.contains('\\'));
    }

    #[test]
    fn find_cached_prefers_srt_and_skips_empty_files() {
        let d = TempDir::new("cached");
        let stem = "abc123_title_en";
        assert_eq!(find_cached(&d.0, stem), None);
        fs::write(d.0.join(format!("{stem}.srt")), b"").unwrap();
        assert_eq!(find_cached(&d.0, stem), None);
        let srt = d.0.join(format!("{stem}.srt"));
        fs::write(&srt, b"sub").unwrap();
        let _ = fs::write(d.0.join(format!("{stem}.vtt")), b"sub").unwrap();
        assert_eq!(find_cached(&d.0, stem), Some(srt));
    }

    #[test]
    fn parse_search_rows_ranks_and_skips_linkless() {
        let body = r#"[
            {"MovieName":"The Matrix Reloaded","MovieYear":"2003","SubFormat":"srt","SubDownloadsCnt":"900000","SubDownloadLink":"http://a/1.gz"},
            {"MovieName":"The Matrix","MovieYear":"1999","SubFormat":"srt","SubDownloadsCnt":"5000","SubDownloadLink":"http://a/2.gz"},
            {"MovieName":"The Matrix","MovieYear":"1999","SubFormat":"ass","SubDownloadsCnt":"2000000","SubDownloadLink":"http://a/3.gz"},
            {"MovieName":"The Matrix","MovieYear":"1999","SubDownloadLink":""},
            {"MovieReleaseName":"The.Matrix.1999.1080p.BluRay","MovieYear":"1999","SubFormat":"srt","SubDownloadsCnt":"10","SubDownloadLink":"http://a/4.gz"}
        ]"#;
        let rows = parse_search_rows(body, "The Matrix", Some(1999)).unwrap();
        assert_eq!(rows.len(), 4, "linkless row dropped");
        // Exact title + year wins; popularity (capped /100) is the tiebreaker
        // and can outrank the +200 srt preference, as in the source scoring.
        assert_eq!(rows[0].link, "http://a/3.gz"); // exact+year, ass, 2M dl
        assert_eq!(rows[1].link, "http://a/2.gz"); // exact+year, srt, 5k dl
        assert_eq!(rows[2].link, "http://a/1.gz"); // partial title, wrong year
        assert_eq!(rows[3].link, "http://a/4.gz"); // release-name partial, low dl
        assert_eq!(rows[2].title, "The Matrix Reloaded");
        assert_eq!(rows[3].title, "The.Matrix.1999.1080p.BluRay");
        assert!(parse_search_rows("not json", "x", None).is_err());
        assert_eq!(parse_search_rows("{}", "x", None).unwrap().len(), 0);
    }

    #[test]
    fn url_encode_escapes_reserved_bytes() {
        assert_eq!(url_encode("The Matrix"), "The%20Matrix");
        assert_eq!(url_encode("a-b_c.d~e"), "a-b_c.d~e");
        assert_eq!(url_encode("L\u{e9}on"), "L%C3%A9on");
    }

    #[test]
    fn decode_subtitle_body_gunzips_and_passes_raw_through() {
        use flate2::write::GzEncoder;
        use flate2::Compression;
        use std::io::Write;
        let raw = b"1\n00:00:00,000 --> 00:00:01,000\nhi\n";
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(raw).unwrap();
        let gz = enc.finish().unwrap();
        assert_eq!(gz[0], 0x1f);
        assert_eq!(decode_subtitle_body(&gz).unwrap(), raw);
        assert_eq!(decode_subtitle_body(raw).unwrap(), raw);
        assert!(decode_subtitle_body(b"").is_err());
        assert!(decode_subtitle_body(&[0x1f, 0x8b, 0x00]).is_err());
    }

    #[test]
    fn cache_dir_under_creates_subs_dir() {
        let d = TempDir::new("cachedir");
        let dir = cache_dir_under(&d.0);
        assert!(dir.is_dir());
        assert!(dir.ends_with("media-hub/subs") || dir.ends_with("media-hub\\subs"));
    }

    #[test]
    fn settings_roundtrip_and_validation() {
        let conn = mem_db();
        assert_eq!(
            get_settings(&conn),
            SubtitleSettings { auto: true, lang: "en".to_string() }
        );
        let s = settings_set_gated(&conn, &WriteGate::Allowed, false, " FR ").unwrap();
        assert_eq!(s, SubtitleSettings { auto: false, lang: "fr".to_string() });
        let s = settings_set_gated(&conn, &WriteGate::Allowed, true, "  ").unwrap();
        assert_eq!(s, SubtitleSettings { auto: true, lang: "en".to_string() });
        // Traversal rejected and nothing written.
        let err = settings_set_gated(&conn, &WriteGate::Allowed, false, "../../evil").unwrap_err();
        assert!(err.contains("invalid language code"), "{err}");
        assert_eq!(
            get_settings(&conn),
            SubtitleSettings { auto: true, lang: "en".to_string() }
        );

        // Hand-edited bad value is sanitised on read; "0" turns auto off.
        conn.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES ('subtitle_lang','../x'), ('subtitle_auto','0')",
            [],
        )
        .unwrap();
        assert_eq!(
            get_settings(&conn),
            SubtitleSettings { auto: false, lang: "en".to_string() }
        );
    }

    /// A gzip bomb that expands past [`MAX_DECODED_SUBTITLE_BYTES`] is refused
    /// honestly (A3-06), while a normal payload still decodes.
    #[test]
    fn decode_subtitle_body_refuses_a_decompression_bomb() {
        use flate2::write::GzEncoder;
        use flate2::Compression;
        use std::io::Write;
        // ~17 MiB of zeros: compresses tiny but expands past the 16 MiB cap.
        let bomb = vec![0u8; (MAX_DECODED_SUBTITLE_BYTES as usize) + (1024 * 1024)];
        let mut enc = GzEncoder::new(Vec::new(), Compression::best());
        enc.write_all(&bomb).unwrap();
        let gz = enc.finish().unwrap();
        assert!(gz.len() < 64 * 1024, "bomb should compress small: {}", gz.len());
        let err = decode_subtitle_body(&gz).unwrap_err();
        assert!(err.contains("cap"), "{err}");
        // A raw payload past the cap is refused too.
        assert!(decode_subtitle_body(&bomb).unwrap_err().contains("cap"));
        // A payload under the cap still decodes unchanged.
        let ok = b"1\n00:00:00,000 --> 00:00:01,000\nhi\n";
        assert_eq!(decode_subtitle_body(ok).unwrap(), ok);
    }

    /// The ungated subtitle write door refuses; the gated door backs the
    /// file up before writing and refuses when the gate is closed.
    #[test]
    fn ungated_subtitle_writes_refuse_and_gated_door_backs_up() {
        let conn = mem_db();
        assert!(settings_set(&conn, true, "en")
            .unwrap_err()
            .contains("write gate"));
        // Gate closed: the gated door refuses and writes nothing.
        assert!(settings_set_gated(&conn, &WriteGate::Disabled, true, "en").is_err());
        // Gate open on a file-backed db: one backup, then the write lands.
        let dir = TempDir::new("subgate");
        let path = dir.0.join("hub.db");
        let file_conn = Connection::open(&path).unwrap();
        settings_set_gated(&file_conn, &WriteGate::Allowed, false, "fr").unwrap();
        assert_eq!(writes::list_backups(&path).len(), 1);
        assert_eq!(get_settings(&file_conn).lang, "fr");
    }
}
