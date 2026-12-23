//! Library organizer — filename parsing slice (ported from
//! `E:/MediaHub/src-tauri/src/organize.rs`).
//!
//! Only the pure episode-filename parser is ported so far: `parse_episode_info`
//! (plus `movie_query` and the helpers it shares with `posters::export_nfo`).
//! The rest of the source module — folder scan, TVMaze/AniList matching,
//! rename proposals, the revertable `organize_journal` — is NOT ported yet
//! (tracked as a follow-up queue item; it needs hub.db writes → U7 first).
//!
//! Pure functions only: no DB handle, no network, no filesystem writes.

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

/// Find the first `SxxExx` / `1x02` marker; returns (start, end_exclusive, season, episode).
fn find_serial(base: &str) -> Option<(usize, usize, i32, i32)> {
    let b: Vec<char> = base.chars().collect();
    let n = b.len();
    let mut i = 0;
    while i < n {
        let c = b[i];
        if c == 'S' || c == 's' {
            let mut j = i + 1;
            let mut s = String::new();
            while j < n && b[j].is_ascii_digit() && s.len() < 2 {
                s.push(b[j]);
                j += 1;
            }
            if !s.is_empty() && j < n && (b[j] == 'E' || b[j] == 'e') {
                let mut k = j + 1;
                let mut e = String::new();
                while k < n && b[k].is_ascii_digit() && e.len() < 3 {
                    e.push(b[k]);
                    k += 1;
                }
                if !e.is_empty() {
                    return Some((i, k, s.parse().unwrap(), e.parse().unwrap()));
                }
            }
        }
        if c.is_ascii_digit() {
            let mut j = i;
            while j < n && b[j].is_ascii_digit() && j - i < 2 {
                j += 1;
            }
            if j < n && (b[j] == 'x' || b[j] == 'X') {
                let season: i32 = b[i..j].iter().collect::<String>().parse().unwrap_or(-1);
                let mut k = j + 1;
                let mut e = String::new();
                while k < n && b[k].is_ascii_digit() && e.len() < 3 {
                    e.push(b[k]);
                    k += 1;
                }
                if season > 0 && season < 100 && !e.is_empty() {
                    return Some((i, k, season, e.parse().unwrap()));
                }
            }
        }
        i += 1;
    }
    None
}

/// Find the LAST ` - NN ` absolute-episode marker (anime naming).
fn find_absolute(base: &str) -> Option<(usize, usize, i32)> {
    let b: Vec<char> = base.chars().collect();
    let n = b.len();
    let mut best: Option<(usize, usize, i32)> = None;
    let mut i = 0;
    while i + 2 < n {
        if b[i] == ' ' && b[i + 1] == '-' && b[i + 2] == ' ' {
            let mut k = i + 3;
            let mut num = String::new();
            while k < n && b[k].is_ascii_digit() && num.len() < 4 {
                num.push(b[k]);
                k += 1;
            }
            if !num.is_empty() {
                let v: i32 = num.parse().unwrap();
                let is_year = num.len() == 4 && (1880..=2100).contains(&v);
                let end_ok = k >= n || !b[k].is_alphanumeric();
                if !is_year && end_ok && (1..=3000).contains(&v) {
                    best = Some((i, k, v));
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
}
