//! Library organizer (ported from `E:/MediaHub/src-tauri/src/organize.rs`).
//!
//! Ported so far — the read-only preview half:
//! - filename parsing: `parse_episode_info`, `movie_query` + helpers;
//! - folder scan: `VIDEO_EXTS`, `is_video_path`, `scan_videos`;
//! - metadata providers: pure body parsers (`parse_tvmaze_show`,
//!   `parse_tvmaze_episode_title`, `parse_anilist_best`, `parse_tmdb_movie`)
//!   behind the `MetaProvider` trait, with `HttpProvider` (TVMaze/AniList
//!   keyless, TMDB with the caller's key) as the production impl;
//! - `RenameProposal` preview: `propose_renames_with(dir, provider, tmdb_key)`
//!   — scans, asks the providers, NEVER moves or writes anything.
//!
//! Also ported — the write half (P3c): `apply_renames`, `organize_journal_list`
//! and `organize_revert`. Every applied rename is journaled in hub.db and
//! repoints its `library_items` row in the same transaction; all hub.db writes
//! go through `crate::writes` (the `WriteGate` refuses before touching anything
//! when closed, `backup_db` snapshots hub.db first).
//!
//! No DB handle, no global state: the caller owns the provider, the db path,
//! the gate and the clock.

use serde::Serialize;

/// An episode as parsed from a filename.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EpisodeInfo {
    pub show: String,
    pub season: i32,
    pub episode: i32,
    pub ep_title: Option<String>,
    /// True when the number came from an absolute " - N " anime pattern.
    pub is_absolute: bool,
}

/// Filename without directory or extension.
fn file_stem(path: &str) -> String {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    match name.rfind('.') {
        Some(i) if i > 0 && name.len() - i <= 6 => name[..i].to_string(),
        _ => name.to_string(),
    }
}

/// Remove the contents of `[...]` and `(...)` groups (release-group tags etc.).
fn remove_brackets(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut depth = 0i32;
    for ch in s.chars() {
        match ch {
            '[' | '(' => depth += 1,
            ']' | ')' => depth = (depth - 1).max(0),
            _ if depth == 0 => out.push(ch),
            _ => {}
        }
    }
    out
}

fn is_release_tag(low: &str) -> bool {
    const EXACT: &[&str] = &[
        "bluray", "blu", "brrip", "bdrip", "bdremux", "remux", "dvdrip", "dvd", "webrip", "web",
        "webdl", "web-dl", "hdtv", "hdrip", "hdcam", "cam", "x264", "x265", "h264", "h265", "hevc",
        "avc", "av1", "xvid", "divx", "aac", "ac3", "eac3", "dts", "flac", "mp3", "opus", "proper",
        "repack", "extended", "unrated", "multi", "dual", "audio", "subs", "sub", "subbed",
        "dubbed", "hdr", "sdr", "dv", "10bit", "8bit", "hdr10", "hlg", "yify", "yts", "rarbg",
        "uhd", "hd", "sd", "3d", "2d", "sbs", "ou", "hsbs", "season", "complete", "batch",
    ];
    if EXACT.contains(&low) {
        return true;
    }
    if low == "4k" || low == "8k" {
        return true;
    }
    // 480p/720p/1080p/2160p
    if low.ends_with('p') {
        let head = &low[..low.len() - 1];
        if !head.is_empty() && head.chars().all(|c| c.is_ascii_digit()) {
            return true;
        }
    }
    false
}

fn is_year_token(tok: &str) -> bool {
    tok.len() == 4
        && tok.chars().all(|c| c.is_ascii_digit())
        && matches!(tok.parse::<u32>(), Ok(y) if (1880..=2099).contains(&y))
}

/// Clean a raw show segment into a display/matching name.
fn clean_show(raw: &str) -> String {
    let stripped = remove_brackets(raw);
    let base = stripped.replace(['.', '_'], " ");
    let mut out: Vec<String> = Vec::new();
    for tok in base.split_whitespace() {
        let trimmed = tok.trim_matches(|c: char| !c.is_alphanumeric() && c != '\'' && c != '&');
        if trimmed.is_empty() {
            continue;
        }
        let low = trimmed.to_ascii_lowercase();
        if is_release_tag(&low) {
            continue;
        }
        out.push(trimmed.to_string());
    }
    out.join(" ").trim().to_string()
}

/// The byte offset just past `chars[k]`, or the end of the string when `k` is
/// one past the final char. Used to build exclusive byte ranges that are always
/// on a UTF-8 char boundary.
fn byte_end_after(chars: &[(usize, char)], k: usize, base: &str) -> usize {
    if k < chars.len() {
        chars[k].0
    } else {
        base.len()
    }
}

/// Find the first `SxxExx` / `1x02` marker; returns (start, end_exclusive,
/// season, episode) as **byte** offsets into `base`.
///
/// Works over `char_indices` so any non-ASCII byte in the filename (e.g. the
/// `é` in `CaféS01E02`) cannot make a byte offset land mid-character — the
/// offsets returned are therefore safe to slice `base` with.
fn find_serial(base: &str) -> Option<(usize, usize, i32, i32)> {
    let chars: Vec<(usize, char)> = base.char_indices().collect();
    let n = chars.len();
    let mut i = 0;
    while i < n {
        let c = chars[i].1;
        if c == 'S' || c == 's' {
            let mut j = i + 1;
            let mut s = String::new();
            while j < n && chars[j].1.is_ascii_digit() && s.len() < 2 {
                s.push(chars[j].1);
                j += 1;
            }
            if !s.is_empty() && j < n && (chars[j].1 == 'E' || chars[j].1 == 'e') {
                let mut k = j + 1;
                let mut e = String::new();
                while k < n && chars[k].1.is_ascii_digit() && e.len() < 3 {
                    e.push(chars[k].1);
                    k += 1;
                }
                if !e.is_empty() {
                    let end = byte_end_after(&chars, k, base);
                    return Some((chars[i].0, end, s.parse().unwrap(), e.parse().unwrap()));
                }
            }
        }
        if c.is_ascii_digit() {
            let mut j = i;
            while j < n && chars[j].1.is_ascii_digit() && j - i < 2 {
                j += 1;
            }
            if j < n && (chars[j].1 == 'x' || chars[j].1 == 'X') {
                let season: i32 = chars[i..j].iter().map(|(_, c)| *c).collect::<String>().parse().unwrap_or(-1);
                let mut k = j + 1;
                let mut e = String::new();
                while k < n && chars[k].1.is_ascii_digit() && e.len() < 3 {
                    e.push(chars[k].1);
                    k += 1;
                }
                if season > 0 && season < 100 && !e.is_empty() {
                    let end = byte_end_after(&chars, k, base);
                    return Some((chars[i].0, end, season, e.parse().unwrap()));
                }
            }
        }
        i += 1;
    }
    None
}

/// Find the LAST ` - NN ` absolute-episode marker (anime naming). Returns
/// **byte** offsets into `base` (see [`find_serial`] for why).
fn find_absolute(base: &str) -> Option<(usize, usize, i32)> {
    let chars: Vec<(usize, char)> = base.char_indices().collect();
    let n = chars.len();
    let mut best: Option<(usize, usize, i32)> = None;
    let mut i = 0;
    while i + 2 < n {
        if chars[i].1 == ' ' && chars[i + 1].1 == '-' && chars[i + 2].1 == ' ' {
            let mut k = i + 3;
            let mut num = String::new();
            while k < n && chars[k].1.is_ascii_digit() && num.len() < 4 {
                num.push(chars[k].1);
                k += 1;
            }
            if !num.is_empty() {
                let v: i32 = num.parse().unwrap();
                let is_year = num.len() == 4 && (1880..=2100).contains(&v);
                let end_ok = k >= n || !chars[k].1.is_alphanumeric();
                if !is_year && end_ok && (1..=3000).contains(&v) {
                    let end = byte_end_after(&chars, k, base);
                    best = Some((chars[i].0, end, v));
                }
            }
            i = k.max(i + 1);
            continue;
        }
        i += 1;
    }
    best
}

/// Parse an episode (show, season, episode) from a filename. `None` for movies.
pub fn parse_episode_info(path: &str) -> Option<EpisodeInfo> {
    let stem = file_stem(path);
    let base = stem.replace(['.', '_'], " ");
    if let Some((start, end, season, episode)) = find_serial(&base) {
        let show_raw = base[..start].to_string();
        let show = clean_show(&show_raw);
        if show.is_empty() {
            return None;
        }
        let rest = base[end..].to_string();
        let ep_title = {
            let t = clean_show(&rest);
            if t.is_empty() {
                None
            } else {
                Some(t)
            }
        };
        return Some(EpisodeInfo {
            show,
            season,
            episode,
            ep_title,
            is_absolute: false,
        });
    }
    if let Some((start, _end, episode)) = find_absolute(&base) {
        let show = clean_show(&base[..start]);
        if show.is_empty() {
            return None;
        }
        return Some(EpisodeInfo {
            show,
            season: 1,
            episode,
            ep_title: None,
            is_absolute: true,
        });
    }
    None
}

/// A movie title guess (used to query TMDB when no episode pattern is found).
pub fn movie_query(path: &str) -> (String, Option<i32>) {
    let stem = file_stem(path);
    let base = stem.replace(['.', '_'], " ");
    let stripped = remove_brackets(&base);
    let mut words: Vec<String> = Vec::new();
    let mut year: Option<i32> = None;
    for tok in stripped.split_whitespace() {
        let trimmed = tok.trim_matches(|c: char| !c.is_alphanumeric() && c != '\'' && c != '&');
        if trimmed.is_empty() {
            continue;
        }
        let low = trimmed.to_ascii_lowercase();
        if is_year_token(&low) {
            if year.is_none() {
                year = low.parse().ok();
            }
            continue;
        }
        if is_release_tag(&low) {
            continue;
        }
        words.push(trimmed.to_string());
    }
    (words.join(" ").trim().to_string(), year)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_serial_and_absolute() {
        let e = parse_episode_info("Severance.S02E01.1080p.WEB-DL.x265.mkv").unwrap();
        assert_eq!(e.show, "Severance");
        assert_eq!((e.season, e.episode), (2, 1));
        assert!(!e.is_absolute);

        let e = parse_episode_info("The.Bear.S01E02.720p.HDTV.x264.mkv").unwrap();
        assert_eq!(e.show, "The Bear");
        assert_eq!((e.season, e.episode), (1, 2));

        let e = parse_episode_info("Show 1x02 Pilot.mkv").unwrap();
        assert_eq!(e.show, "Show");
        assert_eq!((e.season, e.episode), (1, 2));

        let e = parse_episode_info("[SubsPlease] Frieren - Beyond Journey's End - 03 (1080p).mkv").unwrap();
        assert!(e.show.contains("Frieren"));
        assert!(e.is_absolute);
        assert_eq!(e.episode, 3);

        // A year-looking number after a dash is not an episode.
        let e = parse_episode_info("The - 2008 Movie.mkv");
        assert!(e.is_none() || e.unwrap().episode != 2008);
    }

    #[test]
    fn movie_query_strips_tags() {
        let (q, y) = movie_query("Big.Buck.Bunny.2008.1080p.BluRay.x264.mkv");
        assert_eq!(q, "Big Buck Bunny");
        assert_eq!(y, Some(2008));
    }

    #[test]
    fn episode_title_rest_is_cleaned_and_paths_are_handled() {
        let e = parse_episode_info("D:/tv/Severance.S02E01.Hello.Ms.Cobel.1080p.mkv").unwrap();
        assert_eq!(e.show, "Severance");
        assert_eq!(e.ep_title.as_deref(), Some("Hello Ms Cobel"));
        // No marker at all -> movie, not an episode.
        assert!(parse_episode_info("D:/movies/The.Matrix.1999.2160p.mkv").is_none());
    }

    #[test]
    fn empty_show_before_marker_is_rejected() {
        assert!(parse_episode_info("S01E01.mkv").is_none());
        assert!(parse_episode_info("1080p.S01E01.mkv").is_none());
    }

    #[test]
    fn multibyte_filenames_do_not_panic_and_parse(/* A3-01 */) {
        // The original bug: find_serial returned CHAR indices but
        // parse_episode_info sliced the String with them, so a 2-byte 'é'
        // before the season marker sent the slice mid-character -> panic.
        let e = parse_episode_info("CaféS01E02.mkv").unwrap();
        assert_eq!(e.show, "Café");
        assert_eq!((e.season, e.episode), (1, 2));
        assert!(!e.is_absolute);

        // CJK show name.
        let e = parse_episode_info("日本語 S01E02.mkv").unwrap();
        assert_eq!(e.show, "日本語");
        assert_eq!((e.season, e.episode), (1, 2));

        // A 4-byte emoji immediately before the marker (was 1 char but 4 bytes).
        let e = parse_episode_info("Show🎬S01E02.mkv").unwrap();
        assert_eq!(e.show, "Show");
        assert_eq!((e.season, e.episode), (1, 2));

        // Multibyte characters in the episode-title part after the marker.
        let e = parse_episode_info("Severance.S02E01.Café.1080p.mkv").unwrap();
        assert_eq!(e.show, "Severance");
        assert_eq!(e.ep_title.as_deref(), Some("Café"));

        // Multibyte in the 1x02 form.
        let e = parse_episode_info("Café 1x02.mkv").unwrap();
        assert_eq!((e.season, e.episode), (1, 2));

        // Multibyte show before an absolute-anime marker (find_absolute path).
        let e = parse_episode_info("Frieren - 日本語 - 03.mkv").unwrap();
        assert!(e.is_absolute);
        assert_eq!(e.episode, 3);
        assert!(e.show.contains("日本語"), "{}", e.show);
    }

    #[test]
    fn sanitize_neutralises_reserved_device_names(/* A3-05 */) {
        assert_eq!(sanitize("CON"), "_CON");
        assert_eq!(sanitize("con.mkv"), "_con.mkv"); // extension form
        assert_eq!(sanitize("NUL"), "_NUL");
        assert_eq!(sanitize("PRN"), "_PRN");
        assert_eq!(sanitize("AUX"), "_AUX");
        assert_eq!(sanitize("COM1"), "_COM1");
        assert_eq!(sanitize("LPT9.txt"), "_LPT9.txt");
        // COM0/LPT0 are NOT reserved, and longer names are fine.
        assert_eq!(sanitize("COM0"), "COM0");
        assert_eq!(sanitize("LPT0"), "LPT0");
        assert_eq!(sanitize("Console"), "Console");
        assert_eq!(sanitize("NULology"), "NULology");
    }

    #[test]
    fn sanitize_strips_trailing_dots_and_spaces() {
        assert_eq!(sanitize("Name. "), "Name");
        assert_eq!(sanitize("Trailing..."), "Trailing");
        assert_eq!(sanitize("  spaced  "), "spaced");
        // A reserved name reached only after trimming is still neutralised.
        assert_eq!(sanitize("NUL. "), "_NUL");
    }

    #[test]
    fn episode_target_neutralises_reserved_show_and_trailing_space_title() {
        // Reserved show name -> a safe directory + file name, not the device.
        let t = build_episode_target(Path::new("D:/tv"), "NUL", 1, 1, None, "mkv");
        assert_eq!(
            t.to_string_lossy().replace('\\', "/"),
            "D:/tv/_NUL/Season 01/_NUL S01E01.mkv"
        );
        // A title with a trailing space is trimmed so the dot never leaves it dangling.
        let t = build_episode_target(Path::new("D:/tv"), "Show", 1, 3, Some("Title "), "mkv");
        assert_eq!(
            t.to_string_lossy().replace('\\', "/"),
            "D:/tv/Show/Season 01/Show S01E03 - Title.mkv"
        );
    }
}

// ===========================================================================
// Rename proposals (preview half — ported from the reference's
// `propose_renames_impl`). Read-only: scans a folder and asks the metadata
// providers what the file should be called. It NEVER moves, renames or writes
// anything. `apply_renames` + the revertable `organize_journal` need hub.db
// writes and wait for U7 (tracked in the queue).
// ===========================================================================

use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;

use crate::posters::urlencode;

/// Video container extensions we will consider organizing.
pub const VIDEO_EXTS: &[&str] = &[
    "mkv", "mp4", "avi", "webm", "mov", "m4v", "wmv", "ts", "flv", "mpg", "mpeg", "m2ts",
];

const TVMAZE: &str = "https://api.tvmaze.com";
const ANILIST: &str = "https://graphql.anilist.co";

/// One proposed rename. `from` is the absolute source path; `to` is the proposed
/// destination (equal to `from` when the file could not be matched).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RenameProposal {
    pub from: String,
    pub to: String,
    pub show: String,
    pub season: Option<i32>,
    pub episode: Option<i32>,
    /// Metadata source: "tvmaze" | "anilist" | "tmdb" | "none".
    pub source: String,
    /// "high" | "medium" | "low" | "none".
    pub confidence: String,
    /// "episode" | "movie".
    pub kind: String,
    /// True only when a metadata provider actually identified the file.
    pub matched: bool,
    /// Display title (episode title for episodes, movie title for movies).
    pub title: String,
    /// Honest human-readable note about the decision.
    pub note: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RenameEntry {
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ApplyReport {
    pub batch_id: String,
    pub renamed: Vec<RenameEntry>,
    pub skipped: usize,
    pub errors: Vec<String>,
    /// Per-proposal outcome, in input order, so the UI can report honestly
    /// which entries applied, which were skipped and which failed (and why).
    pub results: Vec<ApplyEntryResult>,
}

/// What happened to one proposal during [`apply_renames`] / [`organize_revert`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ApplyStatus {
    Applied,
    Skipped,
    Failed,
}

/// One proposal's honest outcome.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ApplyEntryResult {
    pub from: String,
    pub to: String,
    pub status: ApplyStatus,
    /// Present for `Skipped`/`Failed`: the reason (never a silent bool).
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct JournalEntry {
    pub id: i64,
    pub batch_id: String,
    pub from_path: String,
    pub to_path: String,
    pub ts: i64,
    pub reverted: bool,
}

fn lowercase_ext(path: &str) -> Option<String> {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let i = name.rfind('.')?;
    if i == 0 || name.len() - i > 6 {
        return None;
    }
    Some(name[i + 1..].to_ascii_lowercase())
}

/// True when the path's extension is a known video container.
pub fn is_video_path(path: &str) -> bool {
    lowercase_ext(path)
        .map(|e| VIDEO_EXTS.contains(&e.as_str()))
        .unwrap_or(false)
}

fn dir_ext(path: &str) -> String {
    lowercase_ext(path).unwrap_or_default()
}

/// Windows reserved device names: a file/dir whose stem is one of these (with
/// or without an extension, case-insensitive) is redirected to a device and
/// cannot be created. `COM0`/`LPT0` are NOT reserved; `COM1-9`/`LPT1-9` are.
fn is_reserved_device_name(stem: &str) -> bool {
    let up = stem.trim_end().to_ascii_uppercase();
    if up.is_empty() {
        return false;
    }
    if matches!(up.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    if up.len() == 4 {
        let (prefix, digit) = up.split_at(3);
        if (prefix == "COM" || prefix == "LPT")
            && matches!(digit.as_bytes()[0], b'1'..=b'9')
        {
            return true;
        }
    }
    false
}

/// Replace Windows-illegal filename characters with `_`, trim spaces and dots,
/// and neutralise Windows-reserved device names / trailing dot-space.
///
/// `s` is a single path component (any `/`/`\` in it is itself illegal and is
/// replaced), so:
/// - trailing spaces and dots are stripped (Windows refuses a component that
///   ends in either — e.g. a title leaving "Title " before the "." of the
///   extension);
/// - a stem equal to a reserved device name (`CON`, `NUL`, `COM1`, …), even
///   when given with an extension like `CON.mkv`, is prefixed with `_` so the
///   destination is a normal file rather than the device.
fn sanitize(s: &str) -> String {
    let replaced: String = s
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            _ => c,
        })
        .collect();
    // Strip leading/trailing spaces and trailing dots. (Windows trims trailing
    // dots/spaces per component; we do it explicitly so a title ending in a
    // space never becomes "Title .mkv".)
    let mut out = replaced
        .trim()
        .trim_end_matches(['.', ' '])
        .trim_start_matches('.')
        .to_string();
    // Neutralise a reserved device name (checked on the part before the first
    // dot, so "CON" and "CON.mkv" are both caught).
    let stem_end = out.find('.').unwrap_or(out.len());
    if is_reserved_device_name(&out[..stem_end]) {
        out.insert(0, '_');
    }
    out
}

fn strip_html(s: &str) -> String {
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

fn norm_tokens(s: &str) -> Vec<String> {
    const STOP: &[&str] = &["the", "a", "an", "no", "of", "to", "and", "part", "season", "tv"];
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty() && !STOP.contains(t))
        .map(|t| t.to_string())
        .collect()
}

// ---------------------------------------------------------------------------
// Metadata providers (parsing is pure; HTTP lives in `HttpProvider`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct TvMatch {
    pub id: i64,
    pub name: String,
    pub year: Option<i32>,
    pub summary: String,
    pub tvdb: Option<i64>,
    pub imdb: Option<String>,
    pub episode_title: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AnimeMatch {
    pub id: i64,
    pub title: String,
    pub year: Option<i32>,
    pub episodes: Option<i32>,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TmdbMovie {
    pub id: i64,
    pub title: String,
    pub year: Option<i32>,
    pub overview: String,
}

/// Parse a TVMaze `singlesearch/shows` body. `None` when there is no usable
/// id/name (404 bodies included).
pub fn parse_tvmaze_show(v: &Value) -> Option<TvMatch> {
    let id = v.get("id").and_then(|x| x.as_i64())?;
    let name = v.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string();
    if name.is_empty() {
        return None;
    }
    let year = v
        .get("premiered")
        .and_then(|x| x.as_str())
        .and_then(|d| d.get(0..4))
        .and_then(|y| y.parse::<i32>().ok());
    let summary = strip_html(v.get("summary").and_then(|x| x.as_str()).unwrap_or(""));
    let ex = v.get("externals");
    let tvdb = ex.and_then(|e| e.get("thetvdb")).and_then(|x| x.as_i64());
    let imdb = ex
        .and_then(|e| e.get("imdb"))
        .and_then(|x| x.as_str())
        .map(|s| s.to_string());
    Some(TvMatch { id, name, year, summary, tvdb, imdb, episode_title: None })
}

/// Episode name from a TVMaze `episodebynumber` body (blank = unknown).
pub fn parse_tvmaze_episode_title(v: &Value) -> Option<String> {
    v.get("name")
        .and_then(|x| x.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Pick the AniList candidate with the best title-token overlap against the
/// filename's show name (same scoring as the reference; ties keep the first).
pub fn parse_anilist_best(v: &Value, query: &str) -> Option<AnimeMatch> {
    let media = v.pointer("/data/Page/media").and_then(|m| m.as_array())?;
    if media.is_empty() {
        return None;
    }
    let q = norm_tokens(query);
    let mut best: Option<(f64, &Value)> = None;
    for m in media {
        let romaji = m.pointer("/title/romaji").and_then(|x| x.as_str()).unwrap_or("");
        let english = m.pointer("/title/english").and_then(|x| x.as_str()).unwrap_or("");
        let mut score: f64 = 0.0;
        for t in [romaji, english] {
            let toks = norm_tokens(t);
            if toks.is_empty() {
                continue;
            }
            let inter = q.iter().filter(|w| toks.contains(w)).count() as f64;
            let s = inter / (q.len().max(1) as f64);
            if s > score {
                score = s;
            }
        }
        if best.map(|(bs, _)| score > bs).unwrap_or(true) {
            best = Some((score, m));
        }
    }
    let m = best?.1;
    let id = m.get("id").and_then(|x| x.as_i64())?;
    let title = m
        .pointer("/title/english")
        .and_then(|x| x.as_str())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| m.pointer("/title/romaji").and_then(|x| x.as_str()))
        .unwrap_or("")
        .to_string();
    if title.is_empty() {
        return None;
    }
    let year = m.pointer("/startDate/year").and_then(|x| x.as_i64()).map(|y| y as i32);
    let episodes = m.get("episodes").and_then(|x| x.as_i64()).map(|e| e as i32);
    let description = strip_html(m.get("description").and_then(|x| x.as_str()).unwrap_or(""));
    Some(AnimeMatch { id, title, year, episodes, description })
}

/// First TMDB movie result that has an id and a non-empty title.
pub fn parse_tmdb_movie(v: &Value) -> Option<TmdbMovie> {
    let arr = v.get("results").and_then(|r| r.as_array())?;
    for r in arr {
        let id = r.get("id").and_then(|x| x.as_i64());
        let title = r.get("title").and_then(|x| x.as_str()).unwrap_or("");
        if let Some(id) = id {
            if !title.is_empty() {
                let year = r
                    .get("release_date")
                    .and_then(|x| x.as_str())
                    .and_then(|d| d.get(0..4))
                    .and_then(|y| y.parse::<i32>().ok());
                return Some(TmdbMovie {
                    id,
                    title: title.to_string(),
                    year,
                    overview: r.get("overview").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                });
            }
        }
    }
    None
}

/// Metadata lookup seam — tests inject a fake, production uses [`HttpProvider`].
pub trait MetaProvider {
    fn tvmaze(&self, show: &str, season: i32, episode: i32) -> Result<Option<TvMatch>, String>;
    fn anilist(&self, name: &str) -> Result<Option<AnimeMatch>, String>;
    fn tmdb_movie(&self, title: &str, year: Option<i32>, key: &str) -> Result<Option<TmdbMovie>, String>;
}

/// Blocking HTTP provider for TVMaze (keyless), AniList (keyless) and TMDB
/// (caller passes the `tmdb_api_key`).
pub struct HttpProvider {
    client: reqwest::blocking::Client,
}

impl Default for HttpProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl HttpProvider {
    pub fn new() -> Self {
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(20))
            .user_agent("GalaHub/0.1 (organizer)")
            .build()
            .unwrap_or_else(|_| reqwest::blocking::Client::new());
        Self { client }
    }
}

impl MetaProvider for HttpProvider {
    fn tvmaze(&self, show: &str, season: i32, episode: i32) -> Result<Option<TvMatch>, String> {
        // NOTE: `singlesearch/shows` does NOT accept `embed=episodebynumber` (400);
        // fetch the show, then the episode by number in a second call.
        let url = format!("{TVMAZE}/singlesearch/shows?q={}", urlencode(show));
        let resp = self.client.get(&url).send().map_err(|e| format!("TVMaze request: {e}"))?;
        if resp.status().as_u16() == 404 {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(format!("TVMaze HTTP {}", resp.status().as_u16()));
        }
        let v: Value = resp.json().map_err(|e| format!("TVMaze json: {e}"))?;
        let mut t = match parse_tvmaze_show(&v) {
            Some(t) => t,
            None => return Ok(None),
        };
        let ep_url = format!("{TVMAZE}/shows/{}/episodebynumber?season={season}&number={episode}", t.id);
        t.episode_title = self
            .client
            .get(&ep_url)
            .send()
            .ok()
            .filter(|r| r.status().is_success())
            .and_then(|r| r.json::<Value>().ok())
            .and_then(|ev| parse_tvmaze_episode_title(&ev));
        Ok(Some(t))
    }

    fn anilist(&self, name: &str) -> Result<Option<AnimeMatch>, String> {
        // Page (not Media) so we get several candidates and can pick the best match
        // by title-token overlap — a bare `Media(search:)` can return a spinoff/ONA.
        let query = r#"
      query ($search: String) {
        Page(perPage: 6) {
          media(search: $search, type: ANIME) {
            id
            title { romaji english }
            startDate { year }
            episodes
            description(asHtml: false)
          }
        }
      }"#;
        let body = serde_json::json!({ "query": query, "variables": { "search": name } });
        let resp = self
            .client
            .post(ANILIST)
            .header("Accept", "application/json")
            .json(&body)
            .send()
            .map_err(|e| format!("AniList request: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("AniList HTTP {}", resp.status().as_u16()));
        }
        let v: Value = resp.json().map_err(|e| format!("AniList json: {e}"))?;
        Ok(parse_anilist_best(&v, name))
    }

    fn tmdb_movie(&self, title: &str, year: Option<i32>, key: &str) -> Result<Option<TmdbMovie>, String> {
        if title.is_empty() {
            return Ok(None);
        }
        let mut url = format!(
            "https://api.themoviedb.org/3/search/movie?api_key={}&language=en-US&query={}&page=1&include_adult=false",
            urlencode(key),
            urlencode(title)
        );
        if let Some(y) = year {
            url.push_str(&format!("&year={y}"));
        }
        let resp = self.client.get(&url).send().map_err(|e| format!("TMDB request: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("TMDB HTTP {}", resp.status().as_u16()));
        }
        let v: Value = resp.json().map_err(|e| format!("TMDB json: {e}"))?;
        Ok(parse_tmdb_movie(&v))
    }
}

// ---------------------------------------------------------------------------
// Target paths + proposals
// ---------------------------------------------------------------------------

fn build_episode_target(
    dir: &Path,
    show: &str,
    season: i32,
    episode: i32,
    ep_title: Option<&str>,
    ext: &str,
) -> PathBuf {
    let safe_show = sanitize(show);
    let mut file = format!("{safe_show} S{season:02}E{episode:02}");
    if let Some(t) = ep_title {
        let t = sanitize(t);
        if !t.is_empty() {
            file.push_str(" - ");
            file.push_str(&t);
        }
    }
    file.push('.');
    file.push_str(ext);
    dir.join(&safe_show).join(format!("Season {season:02}")).join(file)
}

fn unmatched(from: &str, show: &str, season: i32, episode: i32, why: &str) -> RenameProposal {
    RenameProposal {
        from: from.to_string(),
        to: from.to_string(),
        show: show.to_string(),
        season: Some(season),
        episode: Some(episode),
        source: "none".into(),
        confidence: "none".into(),
        kind: "episode".into(),
        matched: false,
        title: format!("{show} S{season:02}E{episode:02}"),
        note: format!("Unmatched: {why}. Left untouched."),
    }
}

fn unmatched_movie(from: &str, guess: &str, why: &str) -> RenameProposal {
    RenameProposal {
        from: from.to_string(),
        to: from.to_string(),
        show: guess.to_string(),
        season: None,
        episode: None,
        source: "none".into(),
        confidence: "none".into(),
        kind: "movie".into(),
        matched: false,
        title: if guess.is_empty() { file_stem(from) } else { guess.to_string() },
        note: format!("Unmatched: {why}. Left untouched."),
    }
}

/// Video files directly inside `dir`, sorted by path (non-recursive, same as
/// the reference). Directories are skipped by `is_file`.
pub fn scan_videos(dir: &str) -> Result<Vec<PathBuf>, String> {
    let root = Path::new(dir);
    if !root.is_dir() {
        return Err(format!("not a directory: {dir}"));
    }
    let rd = std::fs::read_dir(root).map_err(|e| format!("read_dir {dir}: {e}"))?;
    let mut entries: Vec<PathBuf> = Vec::new();
    for e in rd.flatten() {
        let p = e.path();
        if p.is_file() && is_video_path(&p.to_string_lossy()) {
            entries.push(p);
        }
    }
    entries.sort();
    Ok(entries)
}

/// Scan `dir` and return a rename proposal for every video file. Read-only:
/// nothing is moved or written. `tmdb_key` = the `settings.tmdb_api_key` value
/// (None -> movies come back honestly unmatched).
pub fn propose_renames_with(
    dir: &str,
    provider: &dyn MetaProvider,
    tmdb_key: Option<&str>,
) -> Result<Vec<RenameProposal>, String> {
    let root = Path::new(dir);
    let entries = scan_videos(dir)?;
    let key = tmdb_key.map(|k| k.trim()).filter(|k| !k.is_empty());

    let mut out = Vec::new();
    for p in entries {
        let from = p.to_string_lossy().into_owned();
        let ext = dir_ext(&from);
        if let Some(ep) = parse_episode_info(&from) {
            let show = ep.show.clone();
            // anime absolute numbers go to AniList; season/episode markers to TVMaze
            if ep.is_absolute {
                match provider.anilist(&show) {
                    Ok(Some(a)) => {
                        let show_name = a.title.clone();
                        let conf = match a.episodes {
                            Some(n) if ep.episode <= n => "high",
                            Some(_) => "medium",
                            None => "medium",
                        };
                        let to = build_episode_target(root, &show_name, ep.season, ep.episode, ep.ep_title.as_deref(), &ext);
                        out.push(RenameProposal {
                            from: from.clone(),
                            to: to.to_string_lossy().into_owned(),
                            show: show_name,
                            season: Some(ep.season),
                            episode: Some(ep.episode),
                            source: "anilist".into(),
                            confidence: conf.into(),
                            kind: "episode".into(),
                            matched: true,
                            title: ep.ep_title.clone().unwrap_or_else(|| format!("Episode {}", ep.episode)),
                            note: format!(
                                "AniList anime (id {}, year {})",
                                a.id,
                                a.year.map(|y| y.to_string()).unwrap_or_else(|| "?".into())
                            ),
                        });
                        continue;
                    }
                    Ok(None) => {}
                    Err(e) => {
                        out.push(unmatched(&from, &show, ep.season, ep.episode, &format!("AniList lookup failed: {e}")));
                        continue;
                    }
                }
                // fall back to TVMaze for the absolute-number file
                match provider.tvmaze(&show, 1, ep.episode) {
                    Ok(Some(t)) => {
                        let ep_title = t.episode_title.clone().or(ep.ep_title.clone());
                        let to = build_episode_target(root, &t.name, ep.season, ep.episode, ep_title.as_deref(), &ext);
                        out.push(RenameProposal {
                            from: from.clone(),
                            to: to.to_string_lossy().into_owned(),
                            show: t.name.clone(),
                            season: Some(ep.season),
                            episode: Some(ep.episode),
                            source: "tvmaze".into(),
                            confidence: "medium".into(),
                            kind: "episode".into(),
                            matched: true,
                            title: ep_title.unwrap_or_else(|| format!("Episode {}", ep.episode)),
                            note: format!("TVMaze fallback (id {})", t.id),
                        });
                    }
                    _ => out.push(unmatched(&from, &show, ep.season, ep.episode, "no AniList or TVMaze match")),
                }
                continue;
            }
            // SxxExx -> TVMaze
            match provider.tvmaze(&show, ep.season, ep.episode) {
                Ok(Some(t)) => {
                    let ep_title = t.episode_title.clone().or(ep.ep_title.clone());
                    let to = build_episode_target(root, &t.name, ep.season, ep.episode, ep_title.as_deref(), &ext);
                    let conf = if t.episode_title.is_some() { "high" } else { "medium" };
                    out.push(RenameProposal {
                        from: from.clone(),
                        to: to.to_string_lossy().into_owned(),
                        show: t.name.clone(),
                        season: Some(ep.season),
                        episode: Some(ep.episode),
                        source: "tvmaze".into(),
                        confidence: conf.into(),
                        kind: "episode".into(),
                        matched: true,
                        title: ep_title.unwrap_or_else(|| format!("Episode {}", ep.episode)),
                        note: format!(
                            "TVMaze (id {}, year {})",
                            t.id,
                            t.year.map(|y| y.to_string()).unwrap_or_else(|| "?".into())
                        ),
                    });
                }
                Ok(None) => out.push(unmatched(&from, &show, ep.season, ep.episode, "no TVMaze match")),
                Err(e) => out.push(unmatched(&from, &show, ep.season, ep.episode, &format!("TVMaze lookup failed: {e}"))),
            }
            continue;
        }

        // Movie candidate -> TMDB when a key is configured.
        let (q, year) = movie_query(&from);
        if let Some(key) = key {
            match provider.tmdb_movie(&q, year, key) {
                Ok(Some(m)) => {
                    let name = match m.year {
                        Some(y) => format!("{} ({})", m.title, y),
                        None => m.title.clone(),
                    };
                    let to = root.join(format!("{}.{}", sanitize(&name), ext));
                    out.push(RenameProposal {
                        from: from.clone(),
                        to: to.to_string_lossy().into_owned(),
                        show: m.title.clone(),
                        season: None,
                        episode: None,
                        source: "tmdb".into(),
                        confidence: "high".into(),
                        kind: "movie".into(),
                        matched: true,
                        title: m.title.clone(),
                        note: format!("TMDB movie (id {})", m.id),
                    });
                }
                Ok(None) => out.push(unmatched_movie(&from, &q, "no TMDB match")),
                Err(e) => out.push(unmatched_movie(&from, &q, &format!("TMDB lookup failed: {e}"))),
            }
        } else {
            out.push(unmatched_movie(&from, &q, "no TMDB key configured — cannot match movies"));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod propose_tests {
    use super::*;
    use serde_json::json;

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("galahub_org_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn touch(dir: &Path, name: &str) {
        std::fs::write(dir.join(name), b"x").unwrap();
    }

    #[derive(Default)]
    struct Fake {
        tvmaze: Option<TvMatch>,
        anilist: Option<AnimeMatch>,
        movie: Option<TmdbMovie>,
        tvmaze_err: Option<String>,
        anilist_err: Option<String>,
        tmdb_err: Option<String>,
    }

    impl MetaProvider for Fake {
        fn tvmaze(&self, _show: &str, _s: i32, _e: i32) -> Result<Option<TvMatch>, String> {
            if let Some(e) = &self.tvmaze_err {
                return Err(e.clone());
            }
            Ok(self.tvmaze.clone())
        }
        fn anilist(&self, _name: &str) -> Result<Option<AnimeMatch>, String> {
            if let Some(e) = &self.anilist_err {
                return Err(e.clone());
            }
            Ok(self.anilist.clone())
        }
        fn tmdb_movie(&self, _t: &str, _y: Option<i32>, _k: &str) -> Result<Option<TmdbMovie>, String> {
            if let Some(e) = &self.tmdb_err {
                return Err(e.clone());
            }
            Ok(self.movie.clone())
        }
    }

    fn tv(name: &str, ep_title: Option<&str>) -> TvMatch {
        TvMatch {
            id: 42,
            name: name.into(),
            year: Some(2022),
            summary: String::new(),
            tvdb: None,
            imdb: None,
            episode_title: ep_title.map(|s| s.to_string()),
        }
    }

    #[test]
    fn video_extensions_are_recognised() {
        assert!(is_video_path("D:/x/Show.S01E01.mkv"));
        assert!(is_video_path("D:/x/Movie.MP4"));
        assert!(is_video_path("clip.ts"));
        assert!(!is_video_path("D:/x/poster.jpg"));
        assert!(!is_video_path("D:/x/noext"));
        assert!(!is_video_path("D:/x/.mkv"));
        assert!(!is_video_path("D:/x/archive.mkv.bak"));
        assert!(!is_video_path(""));
    }

    #[test]
    fn sanitize_and_episode_target() {
        assert_eq!(sanitize(" A:B/C*D?E \"F\" <G>|H. "), "A_B_C_D_E _F_ _G__H");
        let t = build_episode_target(Path::new("D:/tv"), "Severance", 2, 1, Some("Hello: Ms. Cobel"), "mkv");
        assert_eq!(
            t.to_string_lossy().replace('\\', "/"),
            "D:/tv/Severance/Season 02/Severance S02E01 - Hello_ Ms. Cobel.mkv"
        );
        let t = build_episode_target(Path::new("D:/tv"), "The Bear", 1, 2, None, "mp4");
        assert_eq!(
            t.to_string_lossy().replace('\\', "/"),
            "D:/tv/The Bear/Season 01/The Bear S01E02.mp4"
        );
        // empty/illegal-only title is dropped, not left as a dangling " - "
        let t = build_episode_target(Path::new("D:/tv"), "Show", 1, 3, Some("  "), "mkv");
        assert_eq!(t.to_string_lossy().replace('\\', "/"), "D:/tv/Show/Season 01/Show S01E03.mkv");
    }

    #[test]
    fn norm_tokens_drops_stopwords_and_punctuation() {
        assert_eq!(norm_tokens("The Season of Frieren: Beyond TV"), vec!["frieren", "beyond"]);
        assert!(norm_tokens("").is_empty());
    }

    #[test]
    fn tvmaze_show_and_episode_parsing() {
        let body = json!({
            "id": 7,
            "name": "Severance",
            "premiered": "2022-02-18",
            "summary": "<p>Mark <b>leads</b> a team.</p>",
            "externals": { "thetvdb": 371980, "imdb": "tt11280740" }
        });
        let t = parse_tvmaze_show(&body).unwrap();
        assert_eq!(t.id, 7);
        assert_eq!(t.name, "Severance");
        assert_eq!(t.year, Some(2022));
        assert_eq!(t.summary, "Mark leads a team.");
        assert_eq!(t.tvdb, Some(371980));
        assert_eq!(t.imdb.as_deref(), Some("tt11280740"));
        assert!(t.episode_title.is_none());
        // A 404 body (no id / empty name) is an honest no-match.
        assert!(parse_tvmaze_show(&json!({ "status": 404 })).is_none());
        assert!(parse_tvmaze_show(&json!({ "id": 1, "name": "" })).is_none());
        assert_eq!(parse_tvmaze_episode_title(&json!({ "name": " Hello, Ms. Cobel " })).as_deref(), Some("Hello, Ms. Cobel"));
        assert!(parse_tvmaze_episode_title(&json!({ "name": "   " })).is_none());
        assert!(parse_tvmaze_episode_title(&json!({})).is_none());
    }

    #[test]
    fn anilist_picks_best_title_overlap() {
        let body = json!({ "data": { "Page": { "media": [
            { "id": 1, "title": { "romaji": "Sousou no Frieren", "english": null },
              "startDate": { "year": 2023 }, "episodes": 28, "description": "<i>A</i> mage." },
            { "id": 2, "title": { "romaji": "Frieren: Beyond Journey's End", "english": "Frieren: Beyond Journey's End" },
              "startDate": { "year": 2023 }, "episodes": null, "description": null }
        ] } } });
        let a = parse_anilist_best(&body, "Frieren - Beyond Journey's End").unwrap();
        assert_eq!(a.id, 2);
        assert_eq!(a.title, "Frieren: Beyond Journey's End");
        assert_eq!(a.year, Some(2023));
        assert_eq!(a.episodes, None);
        // English preferred when present; romaji fallback otherwise.
        let body2 = json!({ "data": { "Page": { "media": [
            { "id": 1, "title": { "romaji": "Sousou no Frieren", "english": null }, "episodes": 28, "description": "<i>A</i> mage." }
        ] } } });
        let a = parse_anilist_best(&body2, "Sousou no Frieren").unwrap();
        assert_eq!(a.title, "Sousou no Frieren");
        assert_eq!(a.episodes, Some(28));
        assert_eq!(a.description, "A mage.");
        assert!(parse_anilist_best(&json!({ "data": { "Page": { "media": [] } } }), "x").is_none());
        assert!(parse_anilist_best(&json!({ "errors": [] }), "x").is_none());
    }

    #[test]
    fn tmdb_movie_skips_untitled_and_parses_year() {
        let body = json!({ "results": [
            { "id": 9, "title": "", "release_date": "2008-05-10" },
            { "id": 10, "title": "Big Buck Bunny", "release_date": "2008-05-10", "overview": "A bunny." }
        ] });
        let m = parse_tmdb_movie(&body).unwrap();
        assert_eq!(m.id, 10);
        assert_eq!(m.title, "Big Buck Bunny");
        assert_eq!(m.year, Some(2008));
        assert_eq!(m.overview, "A bunny.");
        assert!(parse_tmdb_movie(&json!({ "results": [] })).is_none());
        assert!(parse_tmdb_movie(&json!({})).is_none());
    }

    #[test]
    fn missing_directory_is_an_honest_error() {
        let fake = Fake::default();
        let err = propose_renames_with("D:/definitely/not/here/xyz", &fake, None).unwrap_err();
        assert!(err.contains("not a directory"), "{err}");
        assert!(scan_videos("D:/definitely/not/here/xyz").is_err());
    }

    #[test]
    fn propose_episode_movie_and_ignores_non_video() {
        let dir = temp_dir("mixed");
        touch(&dir, "Severance.S02E01.1080p.WEB-DL.x265.mkv");
        touch(&dir, "Big.Buck.Bunny.2008.1080p.BluRay.x264.mp4");
        touch(&dir, "notes.txt");
        touch(&dir, "poster.jpg");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub").join("Nested.S01E01.mkv"), b"x").unwrap();
        assert_eq!(scan_videos(dir.to_str().unwrap()).unwrap().len(), 2);

        let fake = Fake {
            tvmaze: Some(tv("Severance", Some("Hello, Ms. Cobel"))),
            movie: Some(TmdbMovie { id: 10, title: "Big Buck Bunny".into(), year: Some(2008), overview: String::new() }),
            ..Default::default()
        };
        let out = propose_renames_with(dir.to_str().unwrap(), &fake, Some("  key  ")).unwrap();
        assert_eq!(out.len(), 2, "only the two videos, sorted by path");
        // Sorted: "Big.Buck..." before "Severance..."
        let movie = &out[0];
        assert_eq!(movie.kind, "movie");
        assert!(movie.matched);
        assert_eq!(movie.source, "tmdb");
        assert_eq!(movie.confidence, "high");
        assert_eq!(movie.title, "Big Buck Bunny");
        assert_eq!(movie.season, None);
        assert!(movie.to.replace('\\', "/").ends_with("/Big Buck Bunny (2008).mp4"));
        assert!(movie.from.replace('\\', "/").ends_with("/Big.Buck.Bunny.2008.1080p.BluRay.x264.mp4"));

        let ep = &out[1];
        assert_eq!(ep.kind, "episode");
        assert!(ep.matched);
        assert_eq!(ep.source, "tvmaze");
        assert_eq!(ep.confidence, "high");
        assert_eq!((ep.season, ep.episode), (Some(2), Some(1)));
        assert_eq!(ep.show, "Severance");
        assert_eq!(ep.title, "Hello, Ms. Cobel");
        assert!(ep.to.replace('\\', "/").ends_with("/Severance/Season 02/Severance S02E01 - Hello, Ms. Cobel.mkv"));
        // Preview only: source files are untouched.
        assert!(dir.join("Severance.S02E01.1080p.WEB-DL.x265.mkv").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn propose_absolute_anime_uses_anilist_then_tvmaze_fallback() {
        let dir = temp_dir("anime");
        touch(&dir, "[SubsPlease] Frieren - Beyond Journey's End - 03 (1080p).mkv");

        let fake = Fake {
            anilist: Some(AnimeMatch {
                id: 154587,
                title: "Frieren: Beyond Journey's End".into(),
                year: Some(2023),
                episodes: Some(28),
                description: String::new(),
            }),
            ..Default::default()
        };
        let out = propose_renames_with(dir.to_str().unwrap(), &fake, None).unwrap();
        assert_eq!(out.len(), 1);
        let p = &out[0];
        assert!(p.matched);
        assert_eq!(p.source, "anilist");
        assert_eq!(p.confidence, "high");
        assert_eq!((p.season, p.episode), (Some(1), Some(3)));
        assert_eq!(p.title, "Episode 3");
        assert!(p.note.contains("id 154587") && p.note.contains("2023"), "{}", p.note);
        let to_norm = p.to.replace('\\', "/");
        assert!(to_norm.ends_with("/Frieren_ Beyond Journey's End/Season 01/Frieren_ Beyond Journey's End S01E03.mkv"), "GOT: {to_norm}");

        // AniList has no match -> TVMaze fallback (medium), title from TVMaze.
        let fake = Fake { tvmaze: Some(tv("Frieren", None)), ..Default::default() };
        let out = propose_renames_with(dir.to_str().unwrap(), &fake, None).unwrap();
        assert_eq!(out[0].source, "tvmaze");
        assert_eq!(out[0].confidence, "medium");
        assert!(out[0].note.contains("TVMaze fallback"));
        assert!(out[0].to.replace('\\', "/").ends_with("/Frieren/Season 01/Frieren S01E03.mkv"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unmatched_files_stay_untouched_with_honest_notes() {
        let dir = temp_dir("unmatched");
        touch(&dir, "Severance.S02E01.mkv");
        touch(&dir, "Mystery.Movie.2001.mkv");
        let d = dir.to_str().unwrap();

        // No TMDB key -> the movie is honestly unmatched, never guessed.
        let fake = Fake::default();
        let out = propose_renames_with(d, &fake, None).unwrap();
        assert_eq!(out.len(), 2);
        let ep = out.iter().find(|p| p.kind == "episode").unwrap();
        assert!(!ep.matched);
        assert_eq!(ep.source, "none");
        assert_eq!(ep.confidence, "none");
        assert_eq!(ep.to, ep.from);
        assert!(ep.note.contains("no TVMaze match"), "{}", ep.note);
        let mv = out.iter().find(|p| p.kind == "movie").unwrap();
        assert!(!mv.matched);
        assert_eq!(mv.to, mv.from);
        assert_eq!(mv.show, "Mystery Movie");
        assert!(mv.note.contains("no TMDB key configured"), "{}", mv.note);
        // A blank key is the same as no key.
        let out = propose_renames_with(d, &fake, Some("   ")).unwrap();
        assert!(out.iter().all(|p| !p.matched));

        // Provider errors are reported, never turned into a fake match.
        let fake = Fake {
            tvmaze_err: Some("TVMaze HTTP 503".into()),
            tmdb_err: Some("TMDB HTTP 401".into()),
            ..Default::default()
        };
        let out = propose_renames_with(d, &fake, Some("key")).unwrap();
        let ep = out.iter().find(|p| p.kind == "episode").unwrap();
        assert!(!ep.matched);
        assert_eq!(ep.to, ep.from);
        assert!(ep.note.contains("TVMaze lookup failed: TVMaze HTTP 503"), "{}", ep.note);
        let mv = out.iter().find(|p| p.kind == "movie").unwrap();
        assert!(!mv.matched);
        assert_eq!(mv.to, mv.from);
        assert!(mv.note.contains("TMDB lookup failed: TMDB HTTP 401"), "{}", mv.note);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn absolute_anime_anilist_error_is_unmatched_without_tvmaze_guess() {
        let dir = temp_dir("animeerr");
        touch(&dir, "[SubsPlease] Frieren - Beyond Journey's End - 03 (1080p).mkv");
        let fake = Fake { anilist_err: Some("AniList HTTP 429".into()), ..Default::default() };
        let out = propose_renames_with(dir.to_str().unwrap(), &fake, None).unwrap();
        assert_eq!(out.len(), 1);
        assert!(!out[0].matched);
        assert_eq!(out[0].to, out[0].from);
        assert!(out[0].note.contains("AniList lookup failed: AniList HTTP 429"), "{}", out[0].note);
        // Anime matching never silently falls back to TMDB for movies.
        let mv = unmatched_movie("D:/m/Unknown.2020.mkv", "", "no match");
        assert_eq!(mv.title, "Unknown.2020");
        assert_eq!(mv.to, mv.from);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// ===========================================================================
// Apply + revert — the P3c write half. Ported from the reference
// `apply_renames_impl` / `organize_journal_list` / `revert_impl`, but with the
// Tauri globals removed: the caller passes the hub.db path, a [`WriteGate`] and
// the current unix time. Every hub.db mutation reuses writes.rs conventions —
// the gate refuses (before any file is touched) when closed, and `backup_db`
// snapshots hub.db first. Each applied move is journaled and repoints the
// matching `library_items.path` row in the SAME transaction.
//
// Differences from the reference, per the port brief:
// - a taken destination is resolved to a NON-OVERWRITE numbered target
//   (`name (1).mkv`) instead of refusing the whole entry;
// - every entry is reported honestly (Applied / Skipped / Failed + reason) in
//   `ApplyReport::results`, not collapsed to a bool.
// ===========================================================================

use rusqlite::{params, Connection};

use crate::writes::{self, has_table, WriteError, WriteGate};

/// Revertable journal schema (reference `organize_journal`).
const JOURNAL_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS organize_journal (
        id        INTEGER PRIMARY KEY AUTOINCREMENT,
        batch_id  TEXT    NOT NULL,
        from_path TEXT    NOT NULL,
        to_path   TEXT    NOT NULL,
        ts        INTEGER NOT NULL,
        reverted  INTEGER NOT NULL DEFAULT 0
    );
    CREATE INDEX IF NOT EXISTS idx_organize_batch ON organize_journal(batch_id);";

/// True when a filesystem error means source and destination are on different
/// volumes, which a plain `rename` cannot span: `EXDEV` on Unix (18) and
/// `ERROR_NOT_SAME_DEVICE` on Windows (17); message checks are a fallback.
fn is_cross_device(e: &std::io::Error) -> bool {
    if matches!(e.raw_os_error(), Some(18) | Some(17)) {
        return true;
    }
    let m = e.to_string().to_ascii_lowercase();
    m.contains("cross-device")
        || m.contains("cross device")
        || m.contains("not the same device")
        || m.contains("different disk")
        || m.contains("different volume")
}

/// Move `from` to `to`. A same-volume `rename` is used when possible; a
/// cross-volume move falls back to `copy` + `remove_file` (never a half-state:
/// a failed copy leaves the source untouched). The caller guarantees `to` does
/// not already exist.
fn move_file(from: &Path, to: &Path) -> Result<(), String> {
    match std::fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(e) if is_cross_device(&e) => {
            std::fs::copy(from, to)
                .map_err(|ce| format!("cross-volume copy {} -> {}: {ce}", from.display(), to.display()))?;
            std::fs::remove_file(from).map_err(|re| {
                format!(
                    "cross-volume move: copied {} -> {} but could not remove the source ({re})",
                    from.display(),
                    to.display()
                )
            })?;
            Ok(())
        }
        Err(e) => Err(format!("{e}")),
    }
}

/// `to` itself when free, otherwise `to (N)` inserted before the extension
/// until a free name is found — the guard against ever overwriting a file.
fn unique_target(to: &Path) -> PathBuf {
    if !to.exists() {
        return to.to_path_buf();
    }
    let parent = to.parent().map(Path::to_path_buf).unwrap_or_default();
    let stem = to.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = to.extension().map(|e| e.to_string_lossy().into_owned());
    let mut n = 1u32;
    loop {
        let name = match &ext {
            Some(e) if !e.is_empty() => format!("{stem} ({n}).{e}"),
            _ => format!("{stem} ({n})"),
        };
        let cand = parent.join(name);
        if !cand.exists() {
            return cand;
        }
        n += 1;
    }
}

/// Open hub.db read-only (never creates it). Used to read journal rows before
/// deciding whether an apply/revert actually has write work.
fn open_ro(db: &Path) -> Result<Connection, WriteError> {
    if !db.is_file() {
        return Err(WriteError::DbMissing(db.display().to_string()));
    }
    Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| WriteError::Db(format!("{}: {e}", db.display())))
}

/// Journal one applied rename and repoint its `library_items` row in one
/// transaction (treat failure as fatal — never `let _ =`).
fn journal_and_repoint(
    conn: &Connection,
    batch_id: &str,
    from: &str,
    to: &str,
    has_library: bool,
    now_unix: i64,
) -> Result<(), String> {
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| format!("organize journal tx: {e}"))?;
    tx.execute(
        "INSERT INTO organize_journal (batch_id, from_path, to_path, ts, reverted)
         VALUES (?1, ?2, ?3, ?4, 0)",
        params![batch_id, from, to, now_unix],
    )
    .map_err(|e| format!("organize journal insert: {e}"))?;
    if has_library {
        tx.execute(
            "UPDATE library_items SET path = ?1 WHERE path = ?2",
            params![to, from],
        )
        .map_err(|e| format!("organize library path update: {e}"))?;
    }
    tx.commit().map_err(|e| format!("organize journal commit: {e}"))
}

fn entry_result(
    from: &str,
    to: &str,
    status: ApplyStatus,
    reason: Option<String>,
) -> ApplyEntryResult {
    ApplyEntryResult {
        from: from.to_string(),
        to: to.to_string(),
        status,
        reason,
    }
}

fn empty_report(batch_id: String) -> ApplyReport {
    ApplyReport {
        batch_id,
        renamed: Vec::new(),
        skipped: 0,
        errors: Vec::new(),
        results: Vec::new(),
    }
}

/// Apply accepted proposals: create the `Show/Season NN/` tree and move each
/// file. NEVER deletes or overwrites — a taken destination is numbered. Each
/// applied rename is journaled and its library row repointed in one
/// transaction. Gate closed -> [`WriteError::Disabled`] before anything is
/// touched; hub.db is backed up once before the batch.
pub fn apply_renames(
    db: &Path,
    gate: WriteGate,
    proposals: &[RenameProposal],
    now_unix: i64,
) -> Result<ApplyReport, WriteError> {
    if !gate.is_allowed() {
        return Err(WriteError::Disabled);
    }
    let batch_id = format!("{}-{}", now_unix, std::process::id());
    let mut report = empty_report(batch_id.clone());

    // Nothing to move (every entry is a self-rename): report and touch nothing.
    if !proposals.iter().any(|p| p.from != p.to) {
        for p in proposals {
            report.skipped += 1;
            report.results.push(entry_result(
                &p.from,
                &p.to,
                ApplyStatus::Skipped,
                Some("source and destination are the same".into()),
            ));
        }
        return Ok(report);
    }

    // Gate is open and there is real work: open once and back up hub.db before
    // any move, so the batch shares a single pre-write backup.
    let (conn, _backup) = writes::open_write_session(db, gate, now_unix)?;
    conn.execute_batch(JOURNAL_SCHEMA)
        .map_err(|e| WriteError::Db(format!("create organize_journal: {e}")))?;
    let has_library = has_table(&conn, "library_items")?;

    for p in proposals {
        if p.from == p.to {
            report.skipped += 1;
            report.results.push(entry_result(
                &p.from,
                &p.to,
                ApplyStatus::Skipped,
                Some("source and destination are the same".into()),
            ));
            continue;
        }
        let from = PathBuf::from(&p.from);
        let to = PathBuf::from(&p.to);
        if !from.exists() {
            let reason = format!("source missing: {}", p.from);
            report.errors.push(reason.clone());
            report.results.push(entry_result(&p.from, &p.to, ApplyStatus::Failed, Some(reason)));
            continue;
        }
        let target = unique_target(&to);
        if let Some(parent) = target.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                let reason = format!("mkdir {}: {e}", parent.display());
                report.errors.push(reason.clone());
                report.results.push(entry_result(&p.from, &p.to, ApplyStatus::Failed, Some(reason)));
                continue;
            }
        }
        let dest = target.to_string_lossy().into_owned();
        match move_file(&from, &target) {
            Ok(()) => match journal_and_repoint(&conn, &batch_id, &p.from, &dest, has_library, now_unix) {
                Ok(()) => {
                    report.renamed.push(RenameEntry { from: p.from.clone(), to: dest.clone() });
                    report.results.push(entry_result(&p.from, &dest, ApplyStatus::Applied, None));
                }
                Err(e) => match move_file(&target, &from) {
                    Ok(()) => {
                        let reason = format!(
                            "moved {} -> {} but the journal/library update failed ({e}); \
                             the file was moved BACK and left unchanged",
                            p.from, dest
                        );
                        report.errors.push(reason.clone());
                        report.results.push(entry_result(&p.from, &dest, ApplyStatus::Failed, Some(reason)));
                    }
                    Err(rb) => {
                        let reason = format!(
                            "moved {} -> {} but the journal/library update failed ({e}); \
                             the file is now at {} and could NOT be moved back ({rb}) — \
                             it is NOT journaled for undo",
                            p.from, dest, dest
                        );
                        report.errors.push(reason.clone());
                        report.results.push(entry_result(&p.from, &dest, ApplyStatus::Failed, Some(reason)));
                    }
                },
            }
            Err(e) => {
                let reason = format!("rename {} -> {}: {e}", p.from, p.to);
                report.errors.push(reason.clone());
                report.results.push(entry_result(&p.from, &p.to, ApplyStatus::Failed, Some(reason)));
            }
        }
    }
    Ok(report)
}

/// List the journal, newest first. A hub.db without the table yet (nothing
/// applied) is an empty list, not an error.
pub fn organize_journal_list(conn: &Connection) -> Result<Vec<JournalEntry>, String> {
    let mut stmt = match conn.prepare(
        "SELECT id, batch_id, from_path, to_path, ts, reverted
           FROM organize_journal ORDER BY id DESC",
    ) {
        Ok(s) => s,
        Err(e) if e.to_string().contains("no such table") => return Ok(Vec::new()),
        Err(e) => return Err(format!("journal prepare: {e}")),
    };
    let rows = stmt
        .query_map([], |r| {
            Ok(JournalEntry {
                id: r.get(0)?,
                batch_id: r.get(1)?,
                from_path: r.get(2)?,
                to_path: r.get(3)?,
                ts: r.get(4)?,
                reverted: r.get::<_, i64>(5)? != 0,
            })
        })
        .map_err(|e| format!("journal query: {e}"))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("journal rows: {e}"))
}

/// Pending (not-yet-reverted) journal rows for `batch_id`, newest first.
fn revert_entries(db: &Path, batch_id: &str) -> Result<Vec<(i64, String, String)>, WriteError> {
    let conn = open_ro(db)?;
    let mut stmt = match conn.prepare(
        "SELECT id, from_path, to_path FROM organize_journal
          WHERE batch_id = ?1 AND reverted = 0 ORDER BY id DESC",
    ) {
        Ok(s) => s,
        Err(e) if e.to_string().contains("no such table") => return Ok(Vec::new()),
        Err(e) => return Err(WriteError::Db(format!("revert prepare: {e}"))),
    };
    let rows = stmt
        .query_map(params![batch_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .map_err(|e| WriteError::Db(format!("revert query: {e}")))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| WriteError::Db(format!("revert rows: {e}")))
}

/// Undo everything applied in `batch_id`: move each journaled file back to its
/// original path (numbered if that path is now taken — never overwriting),
/// mark the row reverted and repoint its library row in one transaction. Gated
/// + backed up like any other write; a batch with nothing pending returns
/// without opening for write.
pub fn organize_revert(
    db: &Path,
    gate: WriteGate,
    batch_id: &str,
    now_unix: i64,
) -> Result<ApplyReport, WriteError> {
    if !gate.is_allowed() {
        return Err(WriteError::Disabled);
    }
    let entries = revert_entries(db, batch_id)?;
    if entries.is_empty() {
        return Ok(empty_report(batch_id.to_string()));
    }
    let (conn, _backup) = writes::open_write_session(db, gate, now_unix)?;
    let has_library = has_table(&conn, "library_items")?;
    let mut report = empty_report(batch_id.to_string());

    for (id, from_orig, to_moved) in entries {
        let to_p = PathBuf::from(&to_moved);
        let from_p = PathBuf::from(&from_orig);
        if !to_p.exists() {
            let reason = format!("cannot revert, moved file missing: {to_moved}");
            report.errors.push(reason.clone());
            report.results.push(entry_result(&to_moved, &from_orig, ApplyStatus::Failed, Some(reason)));
            continue;
        }
        let target = unique_target(&from_p);
        let restored = target.to_string_lossy().into_owned();
        if let Some(parent) = target.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                let reason = format!("mkdir {}: {e}", parent.display());
                report.errors.push(reason.clone());
                report.results.push(entry_result(&to_moved, &from_orig, ApplyStatus::Failed, Some(reason)));
                continue;
            }
        }
        match move_file(&to_p, &target) {
            Ok(()) => {
                let persisted = (|| -> Result<(), String> {
                    let tx = conn.unchecked_transaction().map_err(|e| format!("revert tx: {e}"))?;
                    tx.execute("UPDATE organize_journal SET reverted = 1 WHERE id = ?1", params![id])
                        .map_err(|e| format!("revert journal update: {e}"))?;
                    if has_library {
                        tx.execute(
                            "UPDATE library_items SET path = ?1 WHERE path = ?2",
                            params![restored, to_moved],
                        )
                        .map_err(|e| format!("revert library path update: {e}"))?;
                    }
                    tx.commit().map_err(|e| format!("revert commit: {e}"))
                })();
                match persisted {
                    Ok(()) => {
                        report.renamed.push(RenameEntry { from: to_moved.clone(), to: restored.clone() });
                        report.results.push(entry_result(&to_moved, &restored, ApplyStatus::Applied, None));
                    }
                    Err(e) => match move_file(&target, &to_p) {
                        Ok(()) => {
                            let reason = format!(
                                "reverted {to_moved} -> {restored} but the journal/library update failed ({e}); \
                                 the file was moved back to {to_moved}"
                            );
                            report.errors.push(reason.clone());
                            report.results.push(entry_result(&to_moved, &restored, ApplyStatus::Failed, Some(reason)));
                        }
                        Err(rb) => {
                            let reason = format!(
                                "reverted {to_moved} -> {restored} but the journal/library update failed ({e}); \
                                 the file is now at {restored} and could NOT be moved back ({rb})"
                            );
                            report.errors.push(reason.clone());
                            report.results.push(entry_result(&to_moved, &restored, ApplyStatus::Failed, Some(reason)));
                        }
                    },
                }
            }
            Err(e) => {
                let reason = format!("revert {to_moved} -> {from_orig}: {e}");
                report.errors.push(reason.clone());
                report.results.push(entry_result(&to_moved, &from_orig, ApplyStatus::Failed, Some(reason)));
            }
        }
    }
    Ok(report)
}

// ===========================================================================
// Apply + revert tests (temp dirs, temp SQLite hub.db — never the real one).
// ===========================================================================

#[cfg(test)]
mod apply_tests {
    use super::*;

    const NOW: i64 = 1_798_000_000;

    fn temp_root(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "galahub_apply_{tag}_{}_{}",
            std::process::id(),
            now_unix_test()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn now_unix_test() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }

    /// A minimal hub.db holding the reference `library_items` shape.
    fn seed_db_with_library(db: &Path, paths: &[&str]) {
        let conn = Connection::open(db).unwrap();
        conn.execute_batch(
            "CREATE TABLE library_items (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 path TEXT NOT NULL UNIQUE,
                 title TEXT NOT NULL,
                 kind TEXT NOT NULL DEFAULT 'video',
                 added_at INTEGER NOT NULL);",
        )
        .unwrap();
        for (i, p) in paths.iter().enumerate() {
            conn.execute(
                "INSERT INTO library_items (path, title, kind, added_at) VALUES (?1, ?2, 'video', ?3)",
                params![p, format!("Item {i}"), 100i64],
            )
            .unwrap();
        }
    }

    fn library_paths(db: &Path) -> Vec<String> {
        Connection::open(db)
            .unwrap()
            .prepare("SELECT path FROM library_items ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    fn prop(from: &str, to: &str) -> RenameProposal {
        RenameProposal {
            from: from.into(),
            to: to.into(),
            show: "Severance".into(),
            season: Some(1),
            episode: Some(1),
            source: "tvmaze".into(),
            confidence: "high".into(),
            kind: "episode".into(),
            matched: true,
            title: "Episode 1".into(),
            note: "test".into(),
        }
    }

    #[test]
    fn apply_happy_path_moves_file_updates_library_backs_up_and_journals() {
        let root = temp_root("happy");
        let db = root.join("hub.db");
        let src = root.join("Severance.S01E01.mkv");
        std::fs::write(&src, b"video").unwrap();
        let src_s = src.to_string_lossy().into_owned();
        let dst = root.join("Severance").join("Season 01").join("Severance S01E01.mkv");
        let dst_s = dst.to_string_lossy().into_owned();
        seed_db_with_library(&db, &[&src_s]);

        let report = apply_renames(&db, WriteGate::Allowed, &[prop(&src_s, &dst_s)], NOW).unwrap();
        assert_eq!(report.renamed.len(), 1, "errors: {:?}", report.errors);
        assert!(report.errors.is_empty());
        assert_eq!(report.results[0].status, ApplyStatus::Applied);
        assert_eq!(report.renamed[0].to, dst_s);
        assert!(dst.exists());
        assert!(!src.exists());
        assert_eq!(std::fs::read(&dst).unwrap(), b"video");
        // library row follows the file.
        assert_eq!(library_paths(&db), vec![dst_s.clone()]);
        // journaled, newest first.
        let conn = Connection::open(&db).unwrap();
        let journal = organize_journal_list(&conn).unwrap();
        assert_eq!(journal.len(), 1);
        assert_eq!(journal[0].from_path, src_s);
        assert_eq!(journal[0].to_path, dst_s);
        assert!(!journal[0].reverted);
        // a backup exists next to the db.
        assert_eq!(crate::writes::list_backups(&db).len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn backup_is_taken_before_apply() {
        let root = temp_root("backup");
        let db = root.join("hub.db");
        let src = root.join("a.mkv");
        std::fs::write(&src, b"x").unwrap();
        let src_s = src.to_string_lossy().into_owned();
        let dst_s = root.join("sub").join("a.mkv").to_string_lossy().into_owned();
        seed_db_with_library(&db, &[&src_s]);

        apply_renames(&db, WriteGate::Allowed, &[prop(&src_s, &dst_s)], NOW).unwrap();
        let backups = crate::writes::list_backups(&db);
        assert_eq!(backups.len(), 1);
        assert_eq!(
            backups[0].file_name().unwrap().to_string_lossy(),
            crate::writes::backup_name(NOW)
        );
        // The backup holds the PRE-write state: library still points at the old
        // path and no journal row exists yet.
        assert_eq!(library_paths(&backups[0]), vec![src_s]);
        assert!(!crate::writes::has_table(&Connection::open(&backups[0]).unwrap(), "organize_journal").unwrap());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn destination_collision_is_numbered_not_overwritten() {
        let root = temp_root("collision");
        let db = root.join("hub.db");
        let src = root.join("Severance.S01E01.mkv");
        std::fs::write(&src, b"new").unwrap();
        let src_s = src.to_string_lossy().into_owned();
        let dst = root.join("Severance").join("Season 01").join("Severance S01E01.mkv");
        std::fs::create_dir_all(dst.parent().unwrap()).unwrap();
        std::fs::write(&dst, b"existing").unwrap();
        let dst_s = dst.to_string_lossy().into_owned();
        seed_db_with_library(&db, &[&src_s]);

        let report = apply_renames(&db, WriteGate::Allowed, &[prop(&src_s, &dst_s)], NOW).unwrap();
        assert_eq!(report.renamed.len(), 1, "errors: {:?}", report.errors);
        let numbered = report.renamed[0].to.clone();
        assert!(numbered.ends_with("Severance S01E01 (1).mkv"), "GOT {numbered}");
        // The pre-existing destination is untouched; the source moved to the number.
        assert_eq!(std::fs::read(&dst).unwrap(), b"existing");
        assert_eq!(std::fs::read(&numbered).unwrap(), b"new");
        assert!(!src.exists());
        assert_eq!(library_paths(&db), vec![numbered]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn revert_restores_paths_and_library_rows() {
        let root = temp_root("revert");
        let db = root.join("hub.db");
        let src = root.join("Severance.S01E01.mkv");
        std::fs::write(&src, b"v").unwrap();
        let src_s = src.to_string_lossy().into_owned();
        let dst_s = root.join("Severance").join("Season 01").join("Severance S01E01.mkv")
            .to_string_lossy().into_owned();
        seed_db_with_library(&db, &[&src_s]);

        let applied = apply_renames(&db, WriteGate::Allowed, &[prop(&src_s, &dst_s)], NOW).unwrap();
        assert_eq!(applied.renamed.len(), 1);

        let rev = organize_revert(&db, WriteGate::Allowed, &applied.batch_id, NOW + 10).unwrap();
        assert_eq!(rev.renamed.len(), 1, "errors: {:?}", rev.errors);
        assert!(rev.errors.is_empty());
        assert!(src.exists());
        assert!(!Path::new(&dst_s).exists());
        assert_eq!(std::fs::read(&src).unwrap(), b"v");
        assert_eq!(library_paths(&db), vec![src_s.clone()]);
        let conn = Connection::open(&db).unwrap();
        assert!(organize_journal_list(&conn).unwrap()[0].reverted);
        // Reverting again is a no-op (row already reverted).
        let again = organize_revert(&db, WriteGate::Allowed, &applied.batch_id, NOW + 20).unwrap();
        assert!(again.renamed.is_empty() && again.results.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gate_closed_writes_nothing_and_changes_no_file() {
        let root = temp_root("gate");
        let db = root.join("hub.db");
        let src = root.join("a.mkv");
        std::fs::write(&src, b"x").unwrap();
        let src_s = src.to_string_lossy().into_owned();
        let dst_s = root.join("sub").join("a.mkv").to_string_lossy().into_owned();
        seed_db_with_library(&db, &[&src_s]);
        let before = std::fs::read(&db).unwrap();

        let e = apply_renames(&db, WriteGate::Disabled, &[prop(&src_s, &dst_s)], NOW).unwrap_err();
        assert!(matches!(e, WriteError::Disabled));
        assert_eq!(std::fs::read(&db).unwrap(), before);
        assert!(crate::writes::list_backups(&db).is_empty());
        assert!(src.exists());
        assert!(!Path::new(&dst_s).exists());

        let e = organize_revert(&db, WriteGate::Disabled, "batch", NOW).unwrap_err();
        assert!(matches!(e, WriteError::Disabled));
        assert_eq!(std::fs::read(&db).unwrap(), before);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_source_is_reported_as_failure_not_panic() {
        let root = temp_root("missing");
        let db = root.join("hub.db");
        seed_db_with_library(&db, &[]);
        let gone = root.join("not-there.mkv").to_string_lossy().into_owned();
        let dst_s = root.join("sub").join("x.mkv").to_string_lossy().into_owned();

        let report = apply_renames(&db, WriteGate::Allowed, &[prop(&gone, &dst_s)], NOW).unwrap();
        assert!(report.renamed.is_empty());
        assert_eq!(report.errors.len(), 1);
        assert!(report.errors[0].contains("source missing"), "{}", report.errors[0]);
        assert_eq!(report.results[0].status, ApplyStatus::Failed);
        assert!(report.results[0].reason.as_deref().unwrap().contains("source missing"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn self_renames_are_skipped_without_touching_the_db() {
        let root = temp_root("skip");
        let db = root.join("hub.db");
        let src = root.join("a.mkv");
        std::fs::write(&src, b"x").unwrap();
        let src_s = src.to_string_lossy().into_owned();
        seed_db_with_library(&db, &[&src_s]);
        let before = std::fs::read(&db).unwrap();

        let report = apply_renames(&db, WriteGate::Allowed, &[prop(&src_s, &src_s)], NOW).unwrap();
        assert_eq!(report.skipped, 1);
        assert_eq!(report.results[0].status, ApplyStatus::Skipped);
        assert!(report.renamed.is_empty());
        // No work -> no backup, no db change.
        assert_eq!(std::fs::read(&db).unwrap(), before);
        assert!(crate::writes::list_backups(&db).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn journal_list_is_empty_without_the_table_and_cross_device_is_recognised() {
        let root = temp_root("jempty");
        let db = root.join("hub.db");
        seed_db_with_library(&db, &[]);
        let conn = Connection::open(&db).unwrap();
        assert!(organize_journal_list(&conn).unwrap().is_empty());

        use std::io::{Error, ErrorKind};
        assert!(is_cross_device(&Error::from_raw_os_error(17)));
        assert!(is_cross_device(&Error::from_raw_os_error(18)));
        assert!(!is_cross_device(&Error::from_raw_os_error(2)));
        assert!(!is_cross_device(&Error::new(ErrorKind::NotFound, "nope")));
        let _ = std::fs::remove_dir_all(&root);
    }
}
