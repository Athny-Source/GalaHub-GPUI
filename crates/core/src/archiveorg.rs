//! Internet Archive (archive.org) source plugin — keyless search + play.
//!
//! Tauri-free port of `E:/MediaHub/src-tauri/src/archiveorg.rs`. The Tauri
//! `#[tauri::command]` wrappers become plain blocking functions returning
//! `Result<_, String>`; there is no `AppState` and no `spawn_blocking`.
//!
//! `archiveorg_play` is the one command with webview/transport logic: the
//! reference resolved the item and then loaded the chosen file into mpv via
//! `AppHandle` + the shared `AppState` (mpv IPC + a library DB upsert). That mpv
//! wiring is NOT ported here — this core is UI/transport-free — so
//! `archiveorg_play` resolves the item and returns the play URL the caller must
//! load (equivalent to the frontend calling `archiveorg_resolve` then the
//! player's own load path). See the note on `archiveorg_play` below.
//!
//! archive.org exposes a fully PUBLIC, keyless API (verified live with curl):
//!   * Advanced search:
//!       https://archive.org/advancedsearch.php?q=<query>
//!         &fl[]=identifier&fl[]=title&fl[]=year&fl[]=mediatype
//!         &rows=<n>&page=1&output=json
//!   * One item's metadata (title + the full file listing):
//!       https://archive.org/metadata/<identifier>
//!   * Direct file download (302-redirects to a storage node):
//!       https://archive.org/download/<identifier>/<filename>
//!   * Thumbnail:
//!       https://archive.org/services/img/<identifier>
//!
//! An identifier usually holds MULTIPLE files (the original plus derivatives,
//! thumbnails and sidecars), so a playable stream is CHOSEN from the metadata
//! listing rather than guessed: see [`pick_playable`].
//!
//! HONESTY: search results are the real archive.org results; nothing is
//! fabricated or invented. When an item has no playable media file it comes
//! back with `playable: false` and a plain-language `reason` — the item is
//! still returned (never hidden) but no stream URL is invented for it.

use reqwest::blocking::Client;
use serde::Serialize;
use std::time::Duration;

/// Cap on results requested from the search API — respect archive.org.
pub const MAX_SEARCH_ROWS: u32 = 50;
const DEFAULT_ROWS: u32 = 40;

const SEARCH_URL: &str = "https://archive.org/advancedsearch.php";
const METADATA_URL: &str = "https://archive.org/metadata/";
const DOWNLOAD_URL: &str = "https://archive.org/download/";
const THUMB_URL: &str = "https://archive.org/services/img/";

// ---------------------------------------------------------------------------
// Serialized types
// ---------------------------------------------------------------------------

/// One item from a search result. `playable` is `None` until the item's file
/// listing has been inspected via [`archiveorg_resolve`] — a search result
/// must never claim an item is playable without checking.
#[derive(Debug, Clone, Serialize)]
pub struct ArchiveItem {
    pub identifier: String,
    pub title: String,
    pub year: Option<i64>,
    pub mediatype: String,
    /// Public thumbnail URL (`services/img/<identifier>`), always present.
    pub thumbnail: String,
    /// `None` = not determined yet; `Some(..)` once resolved.
    pub playable: Option<bool>,
    /// Honest reason when `playable == Some(false)`.
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ArchiveSearchResult {
    pub total: i64,
    pub items: Vec<ArchiveItem>,
}

/// One file inside an item, as listed by the metadata endpoint.
#[derive(Debug, Clone, Serialize)]
pub struct ArchiveFile {
    pub name: String,
    pub format: String,
    pub size: Option<i64>,
}

/// The resolution of one identifier: the chosen playable file (if any) and the
/// honest reason when there is none.
#[derive(Debug, Clone, Serialize)]
pub struct ArchiveResolve {
    pub identifier: String,
    pub title: String,
    pub year: Option<i64>,
    pub mediatype: String,
    pub thumbnail: String,
    /// True only when a playable media file was actually found.
    pub playable: bool,
    /// Set when not playable (or when the item could not be read).
    pub reason: Option<String>,
    /// The direct file URL to hand to the player (or the app's play path).
    pub play_url: Option<String>,
    /// The chosen file's name within the item.
    pub filename: Option<String>,
    pub size: Option<i64>,
    /// Other playable candidates, best-first, for an honest picker.
    pub alternatives: Vec<ArchiveFile>,
}

// ---------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------

fn client() -> Result<Client, String> {
    Client::builder()
        .timeout(Duration::from_secs(60))
        .user_agent("GalaHub/0.1 (+https://archive.org)")
        .build()
        .map_err(|e| format!("http client: {e}"))
}

fn fetch_json(url: &str) -> Result<serde_json::Value, String> {
    let resp = client()?
        .get(url)
        .send()
        .map_err(|e| format!("fetch {url}: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("fetch {url}: HTTP {}", resp.status()));
    }
    resp.json::<serde_json::Value>()
        .map_err(|e| format!("parse {url}: {e}"))
}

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

// ---------------------------------------------------------------------------
// Playable-file selection (pure — unit-tested below)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaKind {
    Video,
    Audio,
}

/// Extensions we are willing to hand to the player, with a preference rank
/// (lower = preferred). mp4 first (most compatible), then the common
/// original/derivative containers. mpv plays every one of these.
fn video_rank(ext: &str) -> Option<u8> {
    Some(match ext {
        "mp4" => 0,
        "m4v" => 1,
        "webm" => 2,
        "mkv" => 3,
        "ogv" => 4,
        "mov" => 5,
        "avi" => 6,
        "mpg" | "mpeg" | "mpe" => 7,
        "flv" => 8,
        "wmv" => 9,
        "ts" | "m2ts" => 10,
        "3gp" => 11,
        _ => return None,
    })
}

fn audio_rank(ext: &str) -> Option<u8> {
    Some(match ext {
        "mp3" => 0,
        "m4a" | "aac" => 1,
        "opus" => 2,
        "flac" => 3,
        "ogg" | "oga" => 4,
        "wav" => 5,
        "wma" => 6,
        _ => return None,
    })
}

/// Extensions/formats we must NEVER pick: sidecars, metadata, derivative
/// images and archives. (`_meta.xml`, `_files.xml`, `.sqlite`, `.torrent`,
/// `__ia_thumb.jpg`, `.thumbs/…`, spectrograms, PDFs, …)
fn is_excluded(name: &str) -> bool {
    // Anything in a subdirectory (e.g. `<id>.thumbs/…`) is a derivative image.
    if name.contains('/') || name.contains('\\') {
        return true;
    }
    if name.starts_with("__ia_thumb") {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    let ext = lower.rsplit('.').next().unwrap_or("");
    matches!(
        ext,
        "xml"
            | "sqlite"
            | "torrent"
            | "jpg"
            | "jpeg"
            | "png"
            | "gif"
            | "afpk"
            | "gz"
            | "zip"
            | "txt"
            | "pdf"
            | "vtt"
            | "srt"
            | "cue"
            | "md5"
            | "sfv"
            | "json"
    ) || lower.ends_with("_meta.xml")
        || lower.ends_with("_files.xml")
}

fn ext_of(name: &str) -> String {
    name.rsplit('.').next().unwrap_or("").to_ascii_lowercase()
}

/// Rank a candidate as `(kind, preference)`. Lower preference = better.
fn candidate_rank(f: &ArchiveFile) -> Option<(MediaKind, u8)> {
    if is_excluded(&f.name) {
        return None;
    }
    let ext = ext_of(&f.name);
    if let Some(r) = video_rank(&ext) {
        Some((MediaKind::Video, r))
    } else {
        audio_rank(&ext).map(|r| (MediaKind::Audio, r))
    }
}

/// Pick the sensible playable file from an item's file listing.
///
/// Strategy: choose the KINDS to look for from the item's `mediatype` (movies →
/// video first; audio → audio first; anything else → video first, then audio).
/// Within a kind, rank by extension preference and break ties by LARGER size
/// (the bigger file is the higher-quality original, not a low-bitrate
/// derivative). Only files with a real media extension survive; thumbnails,
/// `_meta`/`_files` sidecars, torrents, spectrograms and images are excluded.
///
/// Returns the chosen file plus the remaining ranked candidates, or `None`
/// when nothing playable exists.
fn pick_playable<'a>(
    files: &'a [ArchiveFile],
    mediatype: &str,
) -> Option<(&'a ArchiveFile, Vec<&'a ArchiveFile>)> {
    let primary = if mediatype.eq_ignore_ascii_case("audio") {
        MediaKind::Audio
    } else {
        MediaKind::Video
    };
    let secondary = if primary == MediaKind::Video {
        MediaKind::Audio
    } else {
        MediaKind::Video
    };

    let sorted_for = |kind: MediaKind| -> Vec<&'a ArchiveFile> {
        let mut v: Vec<(&'a ArchiveFile, u8)> = files
            .iter()
            .filter_map(|f| match candidate_rank(f) {
                Some((k, r)) if k == kind => Some((f, r)),
                _ => None,
            })
            .collect();
        // Preference first, then larger size (better quality).
        v.sort_by(|a, b| {
            a.1.cmp(&b.1)
                .then(b.0.size.unwrap_or(0).cmp(&a.0.size.unwrap_or(0)))
                .then(a.0.name.cmp(&b.0.name))
        });
        v.into_iter().map(|(f, _)| f).collect()
    };

    let mut ranked = sorted_for(primary);
    if ranked.is_empty() {
        ranked = sorted_for(secondary);
    }
    let mut it = ranked.into_iter();
    let chosen = it.next()?;
    Some((chosen, it.collect()))
}

/// Build the direct download URL for a file of an item.
fn download_url(identifier: &str, filename: &str) -> String {
    format!("{DOWNLOAD_URL}{}/{}", enc(identifier), enc(filename))
}

fn thumb_url(identifier: &str) -> String {
    format!("{THUMB_URL}{}", enc(identifier))
}

// ---------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------

/// Parse a search `docs` array into items. Tolerant of missing fields.
fn parse_search_docs(v: &serde_json::Value) -> Result<ArchiveSearchResult, String> {
    let resp = v
        .get("response")
        .ok_or_else(|| "search response missing 'response' object".to_string())?;
    let total = resp.get("numFound").and_then(|x| x.as_i64()).unwrap_or(0);
    let docs = resp
        .get("docs")
        .and_then(|x| x.as_array())
        .cloned()
        .unwrap_or_default();
    let mut items = Vec::new();
    for d in docs {
        let identifier = d
            .get("identifier")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        if identifier.is_empty() {
            continue;
        }
        let title = d
            .get("title")
            .and_then(|x| x.as_str())
            .map(|s| s.to_string())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| identifier.clone());
        let mediatype = d
            .get("mediatype")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        items.push(ArchiveItem {
            thumbnail: thumb_url(&identifier),
            identifier,
            title,
            year: year_of(d.get("year")),
            mediatype,
            playable: None,
            reason: None,
        });
    }
    Ok(ArchiveSearchResult { total, items })
}

/// Read a `year` that may arrive as a JSON number or a string.
fn year_of(v: Option<&serde_json::Value>) -> Option<i64> {
    match v? {
        serde_json::Value::Number(n) => n.as_i64(),
        serde_json::Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// The Lucene query string handed to the advanced-search API. Constrains to
/// the kinds this plugin handles (movies + audio) unless the caller already
/// specified a `mediatype`.
fn build_query(query: &str) -> String {
    let q = query.trim();
    if q.is_empty() {
        return "mediatype:(movies OR audio)".to_string();
    }
    if q.to_ascii_lowercase().contains("mediatype") {
        q.to_string()
    } else {
        format!("({q}) AND mediatype:(movies OR audio)")
    }
}

fn search(query: &str, limit: u32) -> Result<ArchiveSearchResult, String> {
    let rows = limit.clamp(1, MAX_SEARCH_ROWS);
    let url = format!(
        "{SEARCH_URL}?q={}&fl[]=identifier&fl[]=title&fl[]=year&fl[]=mediatype&rows={rows}&page=1&output=json",
        enc(&build_query(query))
    );
    let v = fetch_json(&url)?;
    parse_search_docs(&v)
}

// ---------------------------------------------------------------------------
// Resolve
// ---------------------------------------------------------------------------

/// Parse the metadata endpoint's `files` array into [`ArchiveFile`]s.
fn parse_files(v: &serde_json::Value) -> Vec<ArchiveFile> {
    v.get("files")
        .and_then(|x| x.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|f| {
                    let name = f.get("name").and_then(|x| x.as_str())?.to_string();
                    let format = f
                        .get("format")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string();
                    let size = f.get("size").and_then(|x| {
                        x.as_i64()
                            .or_else(|| x.as_str().and_then(|s| s.parse::<i64>().ok()))
                    });
                    Some(ArchiveFile { name, format, size })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn resolve(identifier: &str) -> Result<ArchiveResolve, String> {
    let id = identifier.trim();
    if id.is_empty() {
        return Err("identifier is empty".into());
    }
    let url = format!("{METADATA_URL}{}", enc(id));
    let v = fetch_json(&url)?;

    // The metadata endpoint answers `{}` for an unknown identifier — treat that
    // as an honest "not found" rather than silently returning an empty item.
    if v.get("metadata").is_none() && v.get("files").is_none() {
        return Err(format!("no archive.org item for identifier '{id}'"));
    }

    let md = v.get("metadata").cloned().unwrap_or_default();
    let title = md
        .get("title")
        .and_then(|x| x.as_str())
        .map(|s| s.to_string())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| id.to_string());
    let mediatype = md
        .get("mediatype")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    let year = year_of(md.get("year"));

    let files = parse_files(&v);
    let picked = pick_playable(&files, &mediatype);

    let mut out = ArchiveResolve {
        identifier: id.to_string(),
        title,
        year,
        mediatype,
        thumbnail: thumb_url(id),
        playable: false,
        reason: None,
        play_url: None,
        filename: None,
        size: None,
        alternatives: Vec::new(),
    };

    match picked {
        Some((chosen, alts)) => {
            out.playable = true;
            out.play_url = Some(download_url(id, &chosen.name));
            out.filename = Some(chosen.name.clone());
            out.size = chosen.size;
            out.alternatives = alts.iter().take(12).map(|f| (*f).clone()).collect();
        }
        None => {
            out.reason = Some(if files.is_empty() {
                "this item lists no files to play".to_string()
            } else {
                format!(
                    "no playable video/audio file among this item's {} file(s) — only \
                     derivative images, metadata sidecars or unsupported formats",
                    files.len()
                )
            });
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Public API (plain functions — Tauri commands removed)
// ---------------------------------------------------------------------------

/// Search archive.org (movies + audio). Keyless. `limit` is clamped to
/// [`MAX_SEARCH_ROWS`]; results are the real API results, never fabricated.
///
/// Blocking network call (60s timeout); run it off the UI thread.
pub fn archiveorg_search(query: &str, limit: Option<u32>) -> Result<ArchiveSearchResult, String> {
    search(query, limit.unwrap_or(DEFAULT_ROWS))
}

/// Resolve one identifier to a playable direct file URL, or an honest
/// `playable: false` with a reason. Does not play anything.
pub fn archiveorg_resolve(identifier: &str) -> Result<ArchiveResolve, String> {
    resolve(identifier)
}

/// Resolve an identifier to the file to play.
///
/// Tauri-free: the reference command (below) resolved the item and then loaded
/// the chosen file into mpv through the `AppHandle`/`AppState` (mpv IPC +
/// `upsert_library_item`). That transport/db wiring is NOT part of this core, so
/// this function stops at resolution and returns the [`ArchiveResolve`] whose
/// `play_url` the caller feeds to the player. It errors (rather than returning
/// an item with no URL) when the item has no playable file, matching the
/// reference's behaviour of returning the honest reason as the error.
///
/// ```text
/// // reference (Tauri) — omitted here:
/// let r = resolve(&identifier)?;
/// let st = app.state::<AppState>();
/// let guard = lock_recover(&st.mpv);
/// let m = guard.as_ref().ok_or("mpv not initialized")?;
/// m.set_property_str("force-media-title", "")?;
/// m.command(&["loadfile", &url])?;
/// st.db.upsert_library_item(&url, &r.title, "archive")?;
/// ```
pub fn archiveorg_play(identifier: &str) -> Result<ArchiveResolve, String> {
    let r = resolve(identifier)?;
    if r.play_url.is_none() {
        return Err(r
            .reason
            .clone()
            .unwrap_or_else(|| format!("no playable file for {}", r.identifier)));
    }
    // No headers are required to fetch the file: the `download` URL 302-redirects
    // to a storage node that answers a plain GET (verified with curl). The caller
    // simply loads `r.play_url`.
    Ok(r)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enc_percent_encodes_reserved() {
        assert_eq!(enc("a b/c(d)"), "a%20b%2Fc%28d%29");
        assert_eq!(enc("plain-_.~"), "plain-_.~");
    }

    #[test]
    fn build_query_adds_mediatype_filter() {
        assert_eq!(
            build_query("charlie chaplin"),
            "(charlie chaplin) AND mediatype:(movies OR audio)"
        );
        assert_eq!(build_query(""), "mediatype:(movies OR audio)");
        // A caller-specified mediatype is respected, not double-wrapped.
        assert_eq!(build_query("mediatype:movies"), "mediatype:movies");
    }

    fn f(name: &str, size: i64) -> ArchiveFile {
        ArchiveFile {
            name: name.to_string(),
            format: String::new(),
            size: Some(size),
        }
    }

    #[test]
    fn pick_playable_skips_sidecars_and_prefers_mp4() {
        let files = vec![
            f("Item_files.xml", 900),
            f("Item_meta.xml", 800),
            f("Item_archive.torrent", 18525),
            f("__ia_thumb.jpg", 7357),
            f("Item.thumbs/frame_000001.jpg", 6953),
            f("Movie (1915).mp4", 332_141_580),
            f("Movie (1915).ogv", 90_616_995),
        ];
        let (chosen, alts) = pick_playable(&files, "movies").unwrap();
        assert_eq!(chosen.name, "Movie (1915).mp4"); // mp4 preferred over ogv
        assert_eq!(alts.len(), 1);
        assert_eq!(alts[0].name, "Movie (1915).ogv");
    }

    #[test]
    fn pick_playable_larger_wins_within_same_ext() {
        let files = vec![f("a.mp4", 10), f("b.mp4", 100), f("c.mp4", 50)];
        let (chosen, alts) = pick_playable(&files, "movies").unwrap();
        assert_eq!(chosen.name, "b.mp4");
        assert_eq!(alts[0].name, "c.mp4");
    }

    #[test]
    fn pick_playable_audio_item_prefers_audio() {
        let files = vec![
            f("p.mp3", 35_709_483),
            f("p_spectrogram.png", 297_696),
            f("p.afpk", 289_280),
        ];
        let (chosen, _alts) = pick_playable(&files, "audio").unwrap();
        assert_eq!(chosen.name, "p.mp3");
    }

    #[test]
    fn pick_playable_none_when_only_derivatives() {
        let files = vec![
            f("Doc_meta.xml", 1),
            f("Doc.pdf", 2),
            f("__ia_thumb.jpg", 3),
        ];
        assert!(pick_playable(&files, "texts").is_none());
    }

    #[test]
    fn parse_search_reads_docs_and_year_types() {
        let v: serde_json::Value = serde_json::from_str(
            r#"{"response":{"numFound":2,"docs":[
                {"identifier":"id1","title":"One","year":1915,"mediatype":"movies"},
                {"identifier":"id2","title":"Two","year":"2009","mediatype":"audio"}
            ]}}"#,
        )
        .unwrap();
        let r = parse_search_docs(&v).unwrap();
        assert_eq!(r.total, 2);
        assert_eq!(r.items[0].title, "One");
        assert_eq!(r.items[0].year, Some(1915));
        assert_eq!(r.items[1].year, Some(2009));
        assert_eq!(r.items[1].thumbnail, "https://archive.org/services/img/id2");
        // Not yet resolved -> playable unknown, never claimed true.
        assert_eq!(r.items[0].playable, None);
    }

    #[test]
    fn download_url_encodes_filename() {
        assert_eq!(
            download_url("Itm", "A Night (1915).mp4"),
            "https://archive.org/download/Itm/A%20Night%20%281915%29.mp4"
        );
    }

    // --- Added parser tests (M4 port) -------------------------------------

    #[test]
    fn parse_search_rejects_missing_response_and_skips_blank_ids() {
        assert!(parse_search_docs(&serde_json::json!({})).is_err());
        let v = serde_json::json!({"response": {"numFound": 2, "docs": [
            {"identifier": "", "title": "skip"},
            {"identifier": "keep", "mediatype": "movies"}
        ]}});
        let r = parse_search_docs(&v).unwrap();
        // Blank-id doc is dropped; title falls back to the identifier.
        assert_eq!(r.items.len(), 1);
        assert_eq!(r.items[0].identifier, "keep");
        assert_eq!(r.items[0].title, "keep");
        assert_eq!(r.items[0].year, None);
        // numFound is reported verbatim even though a doc was skipped.
        assert_eq!(r.total, 2);
    }

    #[test]
    fn year_of_reads_number_and_string_only() {
        assert_eq!(year_of(Some(&serde_json::json!(1994))), Some(1994));
        assert_eq!(year_of(Some(&serde_json::json!("1994"))), Some(1994));
        assert_eq!(year_of(Some(&serde_json::json!("  1994  "))), Some(1994));
        assert_eq!(year_of(Some(&serde_json::json!("n/a"))), None);
        assert_eq!(year_of(Some(&serde_json::json!(true))), None);
        assert_eq!(year_of(None), None);
    }

    #[test]
    fn parse_files_reads_sizes_as_number_or_string() {
        let v = serde_json::json!({"files": [
            {"name": "a.mp4", "format": "h.264", "size": "12345"},
            {"name": "b.mp4", "format": "MPEG4", "size": 678},
            {"format": "no name"}
        ]});
        let files = parse_files(&v);
        assert_eq!(files.len(), 2, "a file without a name is dropped");
        assert_eq!(files[0].name, "a.mp4");
        assert_eq!(files[0].format, "h.264");
        assert_eq!(files[0].size, Some(12345));
        assert_eq!(files[1].size, Some(678));
    }

    #[test]
    fn pick_playable_falls_back_to_audio_for_video_item() {
        let files = vec![f("cover.jpg", 100), f("track.mp3", 5_000)];
        let (chosen, alts) = pick_playable(&files, "movies").unwrap();
        assert_eq!(chosen.name, "track.mp3");
        assert!(alts.is_empty());
    }

    #[test]
    fn candidate_rank_excludes_sidecars_and_images() {
        assert!(candidate_rank(&f("x_meta.xml", 1)).is_none());
        assert!(candidate_rank(&f("__ia_thumb.jpg", 1)).is_none());
        assert!(candidate_rank(&f("dir/inside.mp4", 1)).is_none());
        assert!(candidate_rank(&f("back\\slash.mp4", 1)).is_none());
        assert!(candidate_rank(&f("movie.mkv", 1)) == Some((MediaKind::Video, 3)));
        assert!(candidate_rank(&f("song.flac", 1)) == Some((MediaKind::Audio, 3)));
    }
}
