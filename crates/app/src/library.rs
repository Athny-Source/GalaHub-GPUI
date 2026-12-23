//! Library page model (U2): filter chips, honest heuristics, showcase rotation.
//!
//! The Tauri Library classifies rows with title/path heuristics (no metadata
//! store exists for `library_items`), so this port does the same and says so:
//! every chip is derived from the real `library_items` / `watch_history` rows —
//! nothing is invented. A row that cannot be classified falls into `Movies`
//! (not tv/anime/url), exactly like the reference `categorize`.

use galahub_core::db::{LibraryItem, WatchProgress};
use galahub_core::organize;

/// Poster wall columns (H3 concept: 5-col wall).
pub const POSTER_COLS: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Chip {
    All,
    Movies,
    Tv,
    Anime,
    Nepu,
    Local,
    FourK,
    Hdr,
    Unwatched,
}

/// Chip row in locked order (H3 prompt): All, Movies, TV, Anime, NEPU,
/// Local files, 4K, HDR, Unwatched.
pub const CHIPS: [Chip; 9] = [
    Chip::All,
    Chip::Movies,
    Chip::Tv,
    Chip::Anime,
    Chip::Nepu,
    Chip::Local,
    Chip::FourK,
    Chip::Hdr,
    Chip::Unwatched,
];

impl Chip {
    pub fn label(self) -> &'static str {
        match self {
            Chip::All => "All",
            Chip::Movies => "Movies",
            Chip::Tv => "TV",
            Chip::Anime => "Anime",
            Chip::Nepu => "NEPU",
            Chip::Local => "Local files",
            Chip::FourK => "4K",
            Chip::Hdr => "HDR",
            Chip::Unwatched => "Unwatched",
        }
    }

    pub fn matches(self, item: &LibraryItem, prog: Option<&WatchProgress>) -> bool {
        match self {
            Chip::All => true,
            Chip::Movies => is_movie(item),
            Chip::Tv => is_tv(item),
            Chip::Anime => is_anime(item),
            Chip::Nepu => is_nepu(item),
            Chip::Local => is_local(item),
            Chip::FourK => has_4k(item),
            Chip::Hdr => has_hdr(item),
            Chip::Unwatched => is_unwatched(prog),
        }
    }
}

/// Corner badge: NEPU stream rows, URL/stream rows, or a local file.
pub fn badge(item: &LibraryItem) -> &'static str {
    if is_nepu(item) {
        "NEPU"
    } else if is_url(item) {
        "URL"
    } else {
        "FILE"
    }
}

pub fn is_url(item: &LibraryItem) -> bool {
    item.kind.eq_ignore_ascii_case("url") || item.path.contains("://")
}

pub fn is_nepu(item: &LibraryItem) -> bool {
    item.kind.eq_ignore_ascii_case("nepu")
}

/// A real file on disk (neither a URL nor a NEPU stream reference).
pub fn is_local(item: &LibraryItem) -> bool {
    !is_url(item) && !is_nepu(item)
}

/// Season/episode markers or a tv-ish folder in the path (reference
/// `looksLikeTV`, same three rules).
pub fn looks_like_tv(title: &str, path: &str) -> bool {
    let t = title.to_ascii_lowercase();
    if has_sxxexx(&t) {
        return true;
    }
    if t.contains("season") || t.contains("episode") {
        return true;
    }
    let p = path.replace('\\', "/").to_ascii_lowercase();
    p.split('/').any(|seg| matches!(seg, "tv" | "series" | "shows" | "television"))
}

/// `s01e02` style marker (digits required on both sides).
fn has_sxxexx(lower: &str) -> bool {
    let b = lower.as_bytes();
    for i in 0..b.len() {
        if b[i] != b's' {
            continue;
        }
        let mut j = i + 1;
        let d1 = j;
        while j < b.len() && b[j].is_ascii_digit() && j - d1 < 2 {
            j += 1;
        }
        if j == d1 || j >= b.len() || b[j] != b'e' {
            continue;
        }
        j += 1;
        let d2 = j;
        while j < b.len() && b[j].is_ascii_digit() && j - d2 < 2 {
            j += 1;
        }
        if j > d2 {
            return true;
        }
    }
    false
}

/// Anime heuristic: an `anime` folder/title marker, or an absolute-numbered
/// episode (`Show - 05`) with no season marker (reuses the organizer parser).
pub fn looks_like_anime(title: &str, path: &str) -> bool {
    let t = title.to_ascii_lowercase();
    let p = path.replace('\\', "/").to_ascii_lowercase();
    if t.contains("anime") || p.split('/').any(|seg| seg == "anime") {
        return true;
    }
    if !path.contains("://") {
        if let Some(info) = organize::parse_episode_info(path) {
            return info.is_absolute;
        }
    }
    false
}

pub fn is_anime(item: &LibraryItem) -> bool {
    !is_url(item) && looks_like_anime(&item.title, &item.path)
}

pub fn is_tv(item: &LibraryItem) -> bool {
    !is_url(item) && !is_anime(item) && looks_like_tv(&item.title, &item.path)
}

/// Movie-ish: a non-URL row that is neither tv nor anime (includes NEPU movie
/// rows, like the reference `categorize`).
pub fn is_movie(item: &LibraryItem) -> bool {
    !is_url(item) && !is_anime(item) && !looks_like_tv(&item.title, &item.path)
}

fn searchable(item: &LibraryItem) -> String {
    format!("{} {}", item.title, item.path).to_ascii_lowercase()
}

pub fn has_4k(item: &LibraryItem) -> bool {
    let s = searchable(item);
    ["2160p", "4k", "uhd"].iter().any(|m| s.contains(m))
}

pub fn has_hdr(item: &LibraryItem) -> bool {
    let s = searchable(item);
    ["hdr", "dolby vision", "dovi"].iter().any(|m| s.contains(m))
}

/// Unwatched = never started: no history row, or a row with no progress that
/// is not marked completed.
pub fn is_unwatched(prog: Option<&WatchProgress>) -> bool {
    match prog {
        None => true,
        Some(p) => !p.completed && !p.in_progress(),
    }
}

/// Rows eligible for the showcase banner: the library's movies, newest first
/// (the caller shuffles them).
pub fn showcase_candidates(items: &[LibraryItem]) -> Vec<&LibraryItem> {
    items.iter().filter(|i| is_movie(i)).collect()
}

/// Fisher-Yates over `0..n` driven by xorshift64* (no `rand` dependency).
pub fn shuffle_order(n: usize, seed: u64) -> Vec<usize> {
    let mut v: Vec<usize> = (0..n).collect();
    let mut st = if seed == 0 { 0x9E37_79B9_7F4A_7C15 } else { seed };
    for i in (1..n).rev() {
        let j = (next_u64(&mut st) % (i as u64 + 1)) as usize;
        v.swap(i, j);
    }
    v
}

fn next_u64(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    *state = x;
    x.wrapping_mul(0x2545_F491_4F6C_DD1D)
}

/// Seed from a nanosecond timestamp (the only entropy the loop needs).
pub fn seed_from_nanos(nanos: u128) -> u64 {
    (nanos as u64) ^ ((nanos >> 64) as u64).rotate_left(17)
}

/// Showcase carousel state: a shuffled order of candidate indices + a cursor.
#[derive(Debug, Clone, Default)]
pub struct Showcase {
    order: Vec<usize>,
    pos: usize,
}

impl Showcase {
    pub fn new(n: usize, seed: u64) -> Self {
        Self { order: shuffle_order(n, seed), pos: 0 }
    }

    /// Re-fit to `n` candidates, fresh shuffle, cursor at 0 (library reloaded).
    pub fn reshape(&mut self, n: usize, seed: u64) {
        *self = Self::new(n, seed);
    }

    pub fn len(&self) -> usize {
        self.order.len()
    }

    pub fn pos(&self) -> usize {
        self.pos
    }

    /// Index (into the candidate list) of the current slide.
    pub fn current(&self) -> Option<usize> {
        self.order.get(self.pos).copied()
    }

    pub fn next(&mut self) {
        if !self.order.is_empty() {
            self.pos = (self.pos + 1) % self.order.len();
        }
    }

    pub fn prev(&mut self) {
        if !self.order.is_empty() {
            self.pos = (self.pos + self.order.len() - 1) % self.order.len();
        }
    }

    pub fn jump(&mut self, i: usize) {
        if i < self.order.len() {
            self.pos = i;
        }
    }

    pub fn reshuffle(&mut self, seed: u64) {
        self.order = shuffle_order(self.order.len(), seed);
        self.pos = 0;
    }
}

/// Chunk `items` into poster-wall rows of `cols` (last row may be short).
pub fn card_rows<T>(items: Vec<T>, cols: usize) -> Vec<Vec<T>> {
    let cols = cols.max(1);
    let mut out = Vec::new();
    let mut it = items.into_iter();
    loop {
        let row: Vec<T> = it.by_ref().take(cols).collect();
        if row.is_empty() {
            break;
        }
        out.push(row);
    }
    out
}


/// `YYYY-MM-DD` (UTC) for a unix timestamp; empty string for 0/negative (no
/// fabricated dates). Pure civil-from-days, no chrono dependency.
pub fn fmt_date(unix_secs: i64) -> String {
    if unix_secs <= 0 {
        return String::new();
    }
    let z = unix_secs.div_euclid(86_400) + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: i64, path: &str, title: &str, kind: &str) -> LibraryItem {
        LibraryItem {
            id,
            path: path.into(),
            title: title.into(),
            kind: kind.into(),
            added_at: 100 + id,
            last_played_at: None,
            favourite: false,
        }
    }

    fn prog(pos: f64, dur: f64, completed: bool) -> WatchProgress {
        WatchProgress { position_sec: pos, duration_sec: dur, completed }
    }

    #[test]
    fn chip_row_matches_locked_concept_order() {
        let labels: Vec<&str> = CHIPS.iter().map(|c| c.label()).collect();
        assert_eq!(
            labels,
            ["All", "Movies", "TV", "Anime", "NEPU", "Local files", "4K", "HDR", "Unwatched"]
        );
    }

    #[test]
    fn badge_and_kind_predicates() {
        let file = item(1, "D:/Movies/Film.mkv", "Film", "local");
        let nepu = item(2, "nepu:1234", "NEPU Film", "nepu");
        let url = item(3, "https://example.test/x.m3u8", "Stream", "url");
        let url_kind_video = item(4, "https://example.test/y.mp4", "Stream 2", "video");
        assert_eq!(badge(&file), "FILE");
        assert_eq!(badge(&nepu), "NEPU");
        assert_eq!(badge(&url), "URL");
        assert_eq!(badge(&url_kind_video), "URL"); // path wins over kind
        assert!(is_local(&file) && !is_local(&nepu) && !is_local(&url));
        assert!(is_nepu(&nepu) && is_url(&url));
    }

    #[test]
    fn tv_heuristic_matches_reference_rules() {
        assert!(looks_like_tv("Show S01E02", "D:/x.mkv"));
        assert!(looks_like_tv("Show s1e2", "D:/x.mkv"));
        assert!(looks_like_tv("Show Season 2", "D:/x.mkv"));
        assert!(looks_like_tv("Show Episode 5", "D:/x.mkv"));
        assert!(looks_like_tv("Whatever", "D:/TV/Whatever/x.mkv"));
        assert!(looks_like_tv("Whatever", r"D:\Series\x.mkv"));
        // Not tv markers: no digits, movie names, plain folder.
        assert!(!looks_like_tv("Solaris Drift", "D:/Movies/Solaris Drift (2023).mkv"));
        assert!(!looks_like_tv("Sesame", "D:/Movies/Sesame.mkv"));
        assert!(looks_like_tv("Episode of Me", "D:/movies/x.mkv"));
    }

    #[test]
    fn anime_heuristic_folder_marker_or_absolute_episode() {
        assert!(looks_like_anime("Frieren", "D:/Anime/Frieren - 05.mkv"));
        assert!(looks_like_anime("Some Anime Title", "D:/videos/x.mp4"));
        assert!(looks_like_anime("Frieren", "D:/videos/Frieren - 05.mkv")); // absolute ep
        // Serial episode is TV, not anime.
        assert!(!looks_like_anime("Frieren S01E05", "D:/videos/x.mkv"));
        // URLs are never anime.
        assert!(!is_anime(&item(1, "https://anime.example/x", "Anime Stream", "url")));
    }

    #[test]
    fn filters_for_each_chip_on_a_mixed_library() {
        let movie = item(1, "D:/Movies/Solaris Drift (2023).mkv", "Solaris Drift", "local");
        let movie4k = item(2, "D:/Movies/Dune [4K HDR].mkv", "Dune [4K HDR]", "local");
        let tv = item(3, "D:/TV/Show/Show S01E02.mkv", "Show S01E02", "local");
        let anime = item(4, "D:/Anime/Frieren - 05.mkv", "Frieren - 05", "local");
        let nepu = item(5, "nepu:1574163", "The Lord of the Rings [4K]", "nepu");
        let url = item(6, "https://pluto.test/channel.m3u8", "Pluto channel", "url");
        let all = [movie.clone(), movie4k.clone(), tv.clone(), anime.clone(), nepu.clone(), url.clone()];
        let ids = |chip: Chip| -> Vec<i64> {
            all.iter().filter(|i| chip.matches(i, None)).map(|i| i.id).collect()
        };
        assert_eq!(ids(Chip::All), vec![1, 2, 3, 4, 5, 6]);
        assert_eq!(ids(Chip::Movies), vec![1, 2, 5]); // movies + NEPU movie rows, no URL
        assert_eq!(ids(Chip::Tv), vec![3]);
        assert_eq!(ids(Chip::Anime), vec![4]);
        assert_eq!(ids(Chip::Nepu), vec![5]);
        assert_eq!(ids(Chip::Local), vec![1, 2, 3, 4]);
        assert_eq!(ids(Chip::FourK), vec![2, 5]);
        assert_eq!(ids(Chip::Hdr), vec![2]);
    }

    #[test]
    fn unwatched_chip_uses_real_history_only() {
        let fresh = item(1, "D:/a.mkv", "A", "local");
        let started = item(2, "D:/b.mkv", "B", "local");
        let done = item(3, "D:/c.mkv", "C", "local");
        let zero = item(4, "D:/d.mkv", "D", "local");
        // No history row -> unwatched.
        assert!(Chip::Unwatched.matches(&fresh, None));
        // Started, not finished -> watched.
        let p = prog(30.0, 100.0, false);
        assert!(!Chip::Unwatched.matches(&started, Some(&p)));
        // Completed -> watched.
        let p = prog(100.0, 100.0, true);
        assert!(!Chip::Unwatched.matches(&done, Some(&p)));
        // Row exists with zero position -> still unwatched.
        let p = prog(0.0, 100.0, false);
        assert!(Chip::Unwatched.matches(&zero, Some(&p)));
    }

    #[test]
    fn showcase_candidates_are_library_movies_only() {
        let movie = item(1, "D:/Movies/Solaris Drift.mkv", "Solaris Drift", "local");
        let tv = item(2, "D:/TV/Show S01E01.mkv", "Show S01E01", "local");
        let anime = item(3, "D:/Anime/Frieren - 05.mkv", "Frieren - 05", "local");
        let nepu = item(4, "nepu:42", "A NEPU Movie", "nepu");
        let url = item(5, "https://x.test/s.m3u8", "Stream", "url");
        let items = vec![movie, tv, anime, nepu, url];
        let ids: Vec<i64> = showcase_candidates(&items).iter().map(|i| i.id).collect();
        assert_eq!(ids, vec![1, 4]);
    }

    #[test]
    fn shuffle_is_a_seeded_permutation() {
        let a = shuffle_order(6, 12345);
        let mut sorted = a.clone();
        sorted.sort();
        assert_eq!(sorted, vec![0, 1, 2, 3, 4, 5]);
        assert_eq!(a, shuffle_order(6, 12345)); // deterministic per seed
        // Different seeds explore different orders (not one frozen order).
        let differs = (1..20u64).any(|s| shuffle_order(6, s) != a);
        assert!(differs);
        assert!(shuffle_order(0, 1).is_empty());
        assert_eq!(shuffle_order(1, 1), vec![0]);
    }

    #[test]
    fn showcase_carousel_wraps_and_jumps() {
        let mut sc = Showcase::new(4, 7);
        assert_eq!(sc.len(), 4);
        let mut seen = Vec::new();
        for _ in 0..4 {
            seen.push(sc.current().unwrap());
            sc.next();
        }
        assert_eq!(sc.pos(), 0); // wrapped round
        seen.sort();
        assert_eq!(seen, vec![0, 1, 2, 3]);
        sc.prev();
        assert_eq!(sc.pos(), 3);
        sc.jump(2);
        assert_eq!(sc.pos(), 2);
        sc.jump(99);
        assert_eq!(sc.pos(), 2); // out of range ignored
        sc.next();
        assert_eq!(sc.pos(), 3);
        let before = sc.current();
        sc.reshuffle(99);
        assert_eq!(sc.pos(), 0);
        assert_eq!(sc.len(), 4);
        assert!(before.is_some());
        // Empty showcase never panics and has no current slide.
        let mut empty = Showcase::new(0, 1);
        assert_eq!(empty.len(), 0);
        empty.next();
        empty.prev();
        assert_eq!(empty.current(), None);
    }

    #[test]
    fn card_rows_chunk_into_five_columns() {
        let rows = card_rows((0..12).collect::<Vec<i32>>(), POSTER_COLS);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].len(), 5);
        assert_eq!(rows[1].len(), 5);
        assert_eq!(rows[2], vec![10, 11]);
        assert!(card_rows(Vec::<i32>::new(), POSTER_COLS).is_empty());
        assert_eq!(card_rows(vec![1, 2, 3], 0), vec![vec![1], vec![2], vec![3]]);
    }

    #[test]
    fn fmt_date_is_utc_and_empty_for_zero() {
        assert_eq!(fmt_date(0), "");
        assert_eq!(fmt_date(-5), "");
        assert_eq!(fmt_date(1_700_000_000), "2023-11-14");
        assert_eq!(fmt_date(1_700_000_000 + 86_400), "2023-11-15");
    }
}
