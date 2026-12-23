//! `titles` — pure display-title helpers shared by the Library / Discover /
//! Home cards and the Home spotlight.
//!
//! Two live-walkthrough problems are fixed here, with no I/O and no rendering:
//!
//! * **L1** — stored titles carry a duplicated trailing quality suffix from
//!   hub.db (`… [4K] — 4K · 4K`, `… — Full HD · Full HD`). [`collapse_quality`]
//!   strips the redundant `— <quality> · <quality>` tail when the title already
//!   carries the tag (or the tail is just the same token repeated).
//! * **L2** — unnamed rows show raw junk (`1e50ec…c313.mp4`, a `master.m3u8?…`
//!   URL, `Big_Buck_Bunny_mp4_4_100-115_1796177382.mkv`). [`display`] derives a
//!   human label (`Untitled file`, `Video stream`, or a prettified stem) and
//!   keeps the raw name only as an optional subtitle (never a fake title).
//!
//! Nothing here invents data: every label is a deterministic transform of the
//! input string, so an unnameable row reads `Untitled file`, not a guess.

/// Label for a raw URL / `*.m3u8` stream that has no usable name.
pub const VIDEO_STREAM: &str = "Video stream";
/// Label for a bare hash-name file with no human stem.
pub const UNTITLED_FILE: &str = "Untitled file";
/// Fallback label for an empty title.
pub const UNTITLED: &str = "Untitled";

/// A resolved display title plus the raw name, kept only when the title is a
/// derived label (subtitle `Some`) rather than the title itself (`None`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Display {
    pub title: String,
    pub raw_subtitle: Option<String>,
}

/// Resolve a raw stored title to a display title (+ optional raw subtitle).
pub fn display(raw: &str) -> Display {
    let t = raw.trim();
    if t.is_empty() {
        return Display { title: UNTITLED.to_string(), raw_subtitle: None };
    }

    // A real URL, or any `*.m3u8` (with or without a scheme/query) is a stream,
    // not a title.
    if looks_like_url(t) || t.to_ascii_lowercase().contains(".m3u8") {
        return Display { title: VIDEO_STREAM.to_string(), raw_subtitle: Some(t.to_string()) };
    }

    // Analyse the last path segment as a filename (strip a `?query` first).
    let name = last_segment(t.split('?').next().unwrap_or(t));
    let stem = stem_of(name);
    if is_hash_stem(stem) {
        return Display { title: UNTITLED_FILE.to_string(), raw_subtitle: Some(t.to_string()) };
    }
    if has_media_ext(name) && stem.contains('_') {
        let pretty = prettify(stem);
        if pretty.is_empty() {
            return Display { title: UNTITLED_FILE.to_string(), raw_subtitle: Some(t.to_string()) };
        }
        // HLS playlist names ("master", "index", "playlist", "chunklist") are
        // stream plumbing, not titles.
        if is_stream_plumbing(&pretty) {
            return Display { title: VIDEO_STREAM.to_string(), raw_subtitle: Some(t.to_string()) };
        }
        return Display { title: pretty, raw_subtitle: Some(t.to_string()) };
    }

    // A bare HLS playlist name ("master", "index", "playlist", "chunklist")
    // stored as a title is stream plumbing, not a title.
    if is_stream_plumbing(stem) && (has_media_ext(name) || stem.eq_ignore_ascii_case("master")) {
        return Display { title: VIDEO_STREAM.to_string(), raw_subtitle: Some(t.to_string()) };
    }

    // An ordinary title: only the duplicated quality tail is cleaned up.
    Display { title: collapse_quality(t), raw_subtitle: None }
}

/// Convenience wrapper: just the display title (drops the raw subtitle).
pub fn display_title(raw: &str) -> String {
    display(raw).title
}

/// L1: strip a duplicated trailing `— <quality> · <quality>` suffix. The tail
/// is removed only when every `·`-separated token is a known quality tag **and**
/// either the tail repeats a token or the head already carries a `[<tag>]`. Any
/// other `— …` tail (a real subtitle) is left untouched.
pub fn collapse_quality(title: &str) -> String {
    let t = title.trim();
    // Find the last em/en dash that separates a possible quality tail.
    let Some((i, dash)) = t
        .char_indices()
        .filter(|(_, c)| *c == '—' || *c == '–')
        .last()
    else {
        return t.to_string();
    };
    let base = t[..i].trim_end();
    let suffix = t[i + dash.len_utf8()..].trim();
    if base.is_empty() || suffix.is_empty() {
        return t.to_string();
    }
    let tokens: Vec<&str> = suffix.split('·').map(str::trim).filter(|s| !s.is_empty()).collect();
    if tokens.is_empty() || !tokens.iter().all(|tok| is_quality_token(tok)) {
        return t.to_string();
    }
    let lower = base.to_ascii_lowercase();
    let mut distinct: Vec<String> = tokens.iter().map(|t| t.to_ascii_lowercase()).collect();
    distinct.sort();
    distinct.dedup();
    let repeated = distinct.len() < tokens.len();
    let already_tagged = tokens
        .iter()
        .any(|tok| lower.contains(&format!("[{}]", tok.to_ascii_lowercase())));
    if repeated || already_tagged {
        base.to_string()
    } else {
        t.to_string()
    }
}

fn is_quality_token(tok: &str) -> bool {
    matches!(
        tok.trim().to_ascii_lowercase().as_str(),
        "4k" | "8k" | "2k"
            | "uhd"
            | "fhd"
            | "full hd"
            | "hd"
            | "sd"
            | "1080p"
            | "720p"
            | "480p"
            | "1440p"
            | "2160p"
    )
}

fn looks_like_url(t: &str) -> bool {
    let l = t.to_ascii_lowercase();
    l.starts_with("http://") || l.starts_with("https://") || t.contains("://")
}

fn last_segment(t: &str) -> &str {
    t.rsplit(|c| c == '/' || c == '\\').next().unwrap_or(t)
}

/// Media extensions we recognise for the filename branch.
const MEDIA_EXTS: [&str; 11] = [
    "mp4", "mkv", "m3u8", "avi", "webm", "mov", "flv", "ts", "mp3", "m4a", "wav",
];

fn has_media_ext(name: &str) -> bool {
    stem_and_ext(name).is_some()
}

/// Split `name` into (stem, ext) when it ends with a known media extension.
fn stem_and_ext(name: &str) -> Option<(&str, &str)> {
    let (stem, ext) = name.rsplit_once('.')?;
    let e = ext.to_ascii_lowercase();
    if MEDIA_EXTS.contains(&e.as_str()) && !stem.is_empty() {
        Some((stem, ext))
    } else {
        None
    }
}

fn stem_of(name: &str) -> &str {
    stem_and_ext(name).map(|(s, _)| s).unwrap_or(name)
}

/// A pure hex stem of 32 chars (an MD5-style name) is a bare hash, not a title.
fn is_hash_stem(stem: &str) -> bool {
    stem.len() == 32 && stem.chars().all(|c| c.is_ascii_hexdigit())
}

/// HLS playlist plumbing names that carry no title information.
fn is_stream_plumbing(s: &str) -> bool {
    matches!(
        s.trim().to_ascii_lowercase().as_str(),
        "master" | "index" | "playlist" | "chunklist" | "stream" | "video" | "mono"
    )
}

/// Turn a snake_case / noisy stem into a spaced human label by dropping tokens
/// that carry no title information (extensions, codec/quality tags, plain
/// numbers and numeric ranges). The remaining words are kept verbatim.
fn prettify(stem: &str) -> String {
    stem.split(['_', ' '])
        .map(str::trim)
        .filter(|tok| !tok.is_empty() && !is_noise_token(tok))
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_noise_token(tok: &str) -> bool {
    // Pure numbers ("4", "1796177382") and numeric ranges ("100-115").
    if !tok.is_empty()
        && tok.chars().any(|c| c.is_ascii_digit())
        && tok.chars().all(|c| c.is_ascii_digit() || c == '-' || c == '.')
    {
        return true;
    }
    matches!(
        tok.to_ascii_lowercase().as_str(),
        "mp4" | "mkv" | "webm" | "avi" | "mov" | "flv" | "ts" | "m3u8" | "mp3" | "m4a" | "wav"
            | "hd" | "4k" | "8k" | "sd" | "fhd"
            | "1080p" | "720p" | "480p" | "2160p" | "1440p"
            | "aac" | "hevc" | "h264" | "x264" | "x265"
            | "web" | "webrip" | "hdrip" | "bluray" | "brrip"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── L1: duplicated quality suffix ───────────────────────────────────────

    #[test]
    fn l1_collapses_repeated_tag_when_base_already_tagged() {
        assert_eq!(
            collapse_quality("The Lord of the Rings: The Return of the King [4K] — 4K · 4K"),
            "The Lord of the Rings: The Return of the King [4K]"
        );
    }

    #[test]
    fn l1_collapses_repeated_suffix_without_bracket_tag() {
        assert_eq!(collapse_quality("X — Full HD · Full HD"), "X");
        assert_eq!(
            collapse_quality("Deadpool and Wolverine — Full HD · Full HD"),
            "Deadpool and Wolverine"
        );
    }

    #[test]
    fn l1_leaves_a_real_subtitle_untouched() {
        assert_eq!(
            collapse_quality("Blade Runner — The Final Cut"),
            "Blade Runner — The Final Cut"
        );
    }

    #[test]
    fn l1_leaves_a_single_untagged_quality_untouched() {
        // No repeat and the head carries no matching tag: keep it.
        assert_eq!(collapse_quality("Dune — 4K"), "Dune — 4K");
    }

    #[test]
    fn l1_keeps_a_mixed_tail() {
        assert_eq!(collapse_quality("Show — Season 2 · 4K"), "Show — Season 2 · 4K");
    }

    #[test]
    fn l1_is_case_insensitive_on_the_tag() {
        assert_eq!(collapse_quality("Film [4k] — 4K · 4K"), "Film [4k]");
    }

    // ── L2: junk titles ─────────────────────────────────────────────────────

    #[test]
    fn l2_bare_hash_file_is_untitled_file() {
        let d = display("1e50ec986bf8a5d72a3107b664f4c313.mp4");
        assert_eq!(d.title, UNTITLED_FILE);
        assert_eq!(d.raw_subtitle.as_deref(), Some("1e50ec986bf8a5d72a3107b664f4c313.mp4"));
    }

    #[test]
    fn l2_m3u8_with_query_is_video_stream() {
        let d = display("master.m3u8?advertisingId=&appName=web&appVersion=5.0.0&architecture=x");
        assert_eq!(d.title, VIDEO_STREAM);
        assert!(d.raw_subtitle.unwrap().starts_with("master.m3u8?"));
    }

    #[test]
    fn l2_http_url_is_video_stream() {
        assert_eq!(display_title("https://cdn.example/x/stream.mp4"), VIDEO_STREAM);
    }

    #[test]
    fn l2_snake_case_with_numeric_noise_is_prettified() {
        let d = display("Big_Buck_Bunny_mp4_4_100-115_1796177382.mkv");
        assert_eq!(d.title, "Big Buck Bunny");
        assert!(d.raw_subtitle.is_some());
    }

    #[test]
    fn l2_master_playlist_filename_is_video_stream() {
        let d = display("master.m3u8_5-12_1796177536.mp4");
        assert_eq!(d.title, VIDEO_STREAM);
        assert!(d.raw_subtitle.is_some());
        assert_eq!(display_title("master.m3u8"), VIDEO_STREAM);
        assert_eq!(display_title("master"), VIDEO_STREAM);
    }

    #[test]
    fn l2_numeric_only_stem_is_untitled_file() {
        assert_eq!(display_title("1080_20240101_123456.mp4"), UNTITLED_FILE);
    }

    // ── display: normal titles & edges ──────────────────────────────────────

    #[test]
    fn normal_title_is_cleaned_and_has_no_subtitle() {
        let d = display("The Lord of the Rings: The Return of the King [4K] — 4K · 4K");
        assert_eq!(d.title, "The Lord of the Rings: The Return of the King [4K]");
        assert_eq!(d.raw_subtitle, None);
    }

    #[test]
    fn empty_and_whitespace_render_untitled() {
        assert_eq!(display("").title, UNTITLED);
        assert_eq!(display("   ").title, UNTITLED);
        assert_eq!(display("   ").raw_subtitle, None);
    }

    #[test]
    fn display_title_matches_display_title_field() {
        assert_eq!(display_title("X — Full HD · Full HD"), display("X — Full HD · Full HD").title);
    }

    #[test]
    fn quality_token_set_is_recognised() {
        assert!(is_quality_token("4K"));
        assert!(is_quality_token("full hd"));
        assert!(is_quality_token("1080p"));
        assert!(!is_quality_token("Season 2"));
    }
}

/// A clean resolver search query from a raw library title: display title with
/// bracketed quality tags (`[4K]`, `[HDR]`) and any ` — quality · tag` tail
/// stripped. Used when a Play click has to fall back to source resolution.
pub fn search_query(raw: &str) -> String {
    if raw.trim().is_empty() {
        return String::new();
    }
    let mut t = display_title(raw);
    loop {
        let trimmed = t.trim_end();
        if let Some(open) = trimmed.rfind(" [") {
            if trimmed.ends_with(']') {
                let inner = &trimmed[open + 2..trimmed.len() - 1];
                if looks_like_quality_tail(inner) {
                    t = trimmed[..open].to_string();
                    continue;
                }
            }
        }
        break;
    }
    // Quality tails sometimes appear without brackets: `Title — 4K`.
    for sep in [" — ", " - "] {
        if let Some((head, tail)) = t.rsplit_once(sep) {
            if looks_like_quality_tail(tail) {
                t = head.trim().to_string();
            }
        }
    }
    t.trim().to_string()
}

fn looks_like_quality_tail(tail: &str) -> bool {
    let lower = tail.to_ascii_lowercase();
    ["4k", "1080p", "720p", "hdr", "full hd", "uhd", "·"]
        .iter()
        .any(|q| lower.contains(q))
}

#[cfg(test)]
mod search_query_tests {
    use super::*;

    #[test]
    fn strips_bracketed_quality_tags() {
        assert_eq!(
            search_query("The Lord of the Rings: The Return of the King [4K]"),
            "The Lord of the Rings: The Return of the King"
        );
        assert_eq!(search_query("Blade Runner 2049 [4K] [HDR]"), "Blade Runner 2049");
        assert_eq!(search_query("Dune [1080p]"), "Dune");
    }

    #[test]
    fn strips_duplicated_quality_tail_then_tag() {
        assert_eq!(
            search_query("The Lord of the Rings: The Return of the King [4K] — 4K · 4K"),
            "The Lord of the Rings: The Return of the King"
        );
        assert_eq!(search_query("Deadpool and Wolverine — Full HD · Full HD"), "Deadpool and Wolverine");
    }

    #[test]
    fn leaves_real_brackets_and_plain_titles_alone() {
        assert_eq!(search_query("Dexter S01E03 · Popping Cherry"), "Dexter S01E03 · Popping Cherry");
        assert_eq!(search_query("Ed Sheeran - Shape of You (Official Music Video)"), "Ed Sheeran - Shape of You (Official Music Video)");
        assert_eq!(search_query("A Quiet Place [Part II]"), "A Quiet Place [Part II]");
        assert_eq!(search_query("  "), "");
    }

    #[test]
    fn junk_titles_yield_empty_or_stream_label_not_a_query() {
        // 32-hex stems become "Untitled file" — never a search query for a hash.
        assert_eq!(search_query("1e50ec986bf8a5d72a3107b664f4c313.mp4"), UNTITLED_FILE);
        assert_eq!(search_query("master.m3u8?advertisingId=&appName=web"), VIDEO_STREAM);
    }
}
