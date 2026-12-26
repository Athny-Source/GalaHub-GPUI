//! TV and Anime tab models (U5, I1 / I2 concepts): tab-scoped chips, wall
//! column counts, and the corner badges.
//!
//! Everything is derived from real `library_items` rows through the same
//! Library heuristics U2/U4 use. The concept chips "Airing"/"Ended"/"Sub"/
//! "Dub"/"Ongoing" have no data source in hub.db yet, so they are NOT offered
//! as fake filters; the chips here are only ones a real column can answer.

// The standalone TV page these model was removed from the rail in wave 2b; the
// code is retained (the TV NEPU catalog is still reachable in code).
#![allow(dead_code)]

use galahub_core::db::{LibraryItem, WatchProgress};
use galahub_core::nepu;
use galahub_core::organize;

use crate::discover::quality_pill;
use crate::library;

/// TV page wall columns (I1 concept: 5-col).
pub const TV_COLS: usize = 6;
/// Anime page wall columns (I2 concept: dense 6-col).
pub const ANIME_COLS: usize = 6;
/// Movies (Discover) catalog wall columns — same density as the Discover wall.
pub const MOVIE_COLS: usize = 6;

/// TV tab chips (I1 concept: Series first). Unwatched comes from real
/// `watch_history` progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TvChip {
    Series,
    FourK,
    Hdr,
    Unwatched,
}

pub const TV_CHIPS: [TvChip; 4] = [TvChip::Series, TvChip::FourK, TvChip::Hdr, TvChip::Unwatched];

impl TvChip {
    pub fn label(self) -> &'static str {
        match self {
            TvChip::Series => "Series",
            TvChip::FourK => "4K",
            TvChip::Hdr => "HDR",
            TvChip::Unwatched => "Unwatched",
        }
    }

    pub fn matches(self, item: &LibraryItem, prog: Option<&WatchProgress>) -> bool {
        match self {
            TvChip::Series => true,
            TvChip::FourK => library::has_4k(item),
            TvChip::Hdr => library::has_hdr(item),
            TvChip::Unwatched => library::is_unwatched(prog),
        }
    }
}

/// Anime tab chips (I2 concept: All first). Series/Movies reuse the Library
/// heuristics within the anime scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnimeChip {
    All,
    Series,
    Movies,
    FourK,
    Hdr,
}

pub const ANIME_CHIPS: [AnimeChip; 5] = [
    AnimeChip::All,
    AnimeChip::Series,
    AnimeChip::Movies,
    AnimeChip::FourK,
    AnimeChip::Hdr,
];

/// True when the path looks like an absolute-numbered anime episode
/// (`Frieren - 05.mkv`) — those are series rows, not films.
fn anime_absolute_episode(item: &LibraryItem) -> bool {
    if item.path.contains("://") {
        return false;
    }
    organize::parse_episode_info(&item.path)
        .map(|e| e.is_absolute)
        .unwrap_or(false)
}

impl AnimeChip {
    pub fn label(self) -> &'static str {
        match self {
            AnimeChip::All => "All",
            AnimeChip::Series => "Series",
            AnimeChip::Movies => "Movies",
            AnimeChip::FourK => "4K",
            AnimeChip::Hdr => "HDR",
        }
    }

    /// Whether picking this chip needs a server-side category reload (All,
    /// Series and Movies map to NEPU anime categories; 4K/HDR only change the
    /// local display filter).
    pub fn category_changes_catalog(self) -> bool {
        matches!(self, AnimeChip::All | AnimeChip::Series | AnimeChip::Movies)
    }

    /// Within the anime scope: Series = looks like an episode row, Movies =
    /// everything else (anime films).
    pub fn matches(self, item: &LibraryItem) -> bool {
        match self {
            AnimeChip::All => true,
            AnimeChip::Series => {
                library::looks_like_tv(&item.title, &item.path) || anime_absolute_episode(item)
            }
            AnimeChip::Movies => {
                !library::looks_like_tv(&item.title, &item.path) && !anime_absolute_episode(item)
            }
            AnimeChip::FourK => library::has_4k(item),
            AnimeChip::Hdr => library::has_hdr(item),
        }
    }
}

/// Anime audio-track toggle (concept I2 SUB/DUB pills). NEPU's anime
/// categories split by audio + kind (33 sub series, 35 sub movies,
/// 36 dub movies, 37 dub series), so switching reloads the category.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnimeAudio {
    Sub,
    Dub,
}

impl AnimeAudio {
    pub fn label(self) -> &'static str {
        match self {
            AnimeAudio::Sub => "SUB",
            AnimeAudio::Dub => "DUB",
        }
    }

    /// The NEPU `category` filter id for this audio track + content chip.
    pub fn category(self, chip: AnimeChip) -> &'static str {
        match (self, chip) {
            (AnimeAudio::Sub, AnimeChip::Movies) => nepu::CAT_ANIME_SUB_MOVIES,
            (AnimeAudio::Sub, _) => nepu::CAT_ANIME_SUB_SERIES,
            (AnimeAudio::Dub, AnimeChip::Movies) => nepu::CAT_ANIME_DUB_MOVIES,
            (AnimeAudio::Dub, _) => nepu::CAT_ANIME_DUB_SERIES,
        }
    }
}

/// TV card corner badge: the real season number when the filename carries an
/// `SxxEyy` pattern (`S2`), else the quality pill (`4K · HDR`), else `TV`.
pub fn tv_badge(item: &LibraryItem) -> String {
    if !item.path.contains("://") {
        if let Some(info) = organize::parse_episode_info(&item.path) {
            if info.season > 0 {
                return format!("S{}", info.season);
            }
        }
    }
    let q = quality_pill(item);
    if !q.is_empty() {
        return q;
    }
    "TV".to_string()
}

/// Anime card corner badge: quality pill when real markers exist, else a plain
/// `ANIME` pill (the concept's SUB/DUB pills need metadata we do not have).
pub fn anime_badge(item: &LibraryItem) -> String {
    let q = quality_pill(item);
    if !q.is_empty() {
        return q;
    }
    "ANIME".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: i64, path: &str, title: &str) -> LibraryItem {
        LibraryItem {
            id,
            path: path.into(),
            title: title.into(),
            kind: "local".into(),
            added_at: 10,
            last_played_at: None,
            favourite: false,
        }
    }

    #[test]
    fn tv_chips_scope_and_filter_real_rows() {
        assert_eq!(TV_CHIPS[0], TvChip::Series);
        let labels: Vec<&str> = TV_CHIPS.iter().map(|c| c.label()).collect();
        assert_eq!(labels, ["Series", "4K", "HDR", "Unwatched"]);
        let ep = item(1, "D:/TV/Severance.S02E01.1080p.mkv", "Severance S02E01");
        let ep4k = item(2, "D:/TV/Dune Prophecy S01E03 4K HDR.mkv", "Dune Prophecy S01E03");
        let anime = item(3, "D:/Anime/Frieren - 05.mkv", "Frieren - 05");
        let movie = item(4, "D:/Movies/Solaris Drift (2023).mkv", "Solaris Drift");
        assert!(library::is_tv(&ep) && library::is_tv(&ep4k));
        assert!(!library::is_tv(&anime) && !library::is_tv(&movie));
        let prog = WatchProgress { position_sec: 600.0, duration_sec: 3600.0, completed: false };
        assert!(TvChip::Series.matches(&ep, None));
        assert!(TvChip::FourK.matches(&ep4k, None) && !TvChip::FourK.matches(&ep, None));
        assert!(TvChip::Hdr.matches(&ep4k, None));
        assert!(TvChip::Unwatched.matches(&ep, None));
        assert!(!TvChip::Unwatched.matches(&ep, Some(&prog)));
        assert_eq!(tv_badge(&ep), "S2");
        assert_eq!(tv_badge(&ep4k), "S1");
        let plain = item(5, "D:/TV/Some Show.mkv", "Some Show");
        assert_eq!(tv_badge(&plain), "TV");
    }

    #[test]
    fn anime_chips_scope_and_badges() {
        assert_eq!(ANIME_CHIPS[0], AnimeChip::All);
        let labels: Vec<&str> = ANIME_CHIPS.iter().map(|c| c.label()).collect();
        assert_eq!(labels, ["All", "Series", "Movies", "4K", "HDR"]);
        let series = item(1, "D:/Anime/Frieren - 05.mkv", "Frieren - 05");
        let series_s = item(2, "D:/Anime/Show/Show S01E02.mkv", "Show S01E02");
        let film = item(3, "D:/Anime/Film/Your Name (2016) 4K.mkv", "Your Name");
        let film_hdr = item(4, "D:/Anime/Film/Weathering HDR.mkv", "Weathering");
        for i in [&series, &series_s, &film, &film_hdr] {
            assert!(library::is_anime(i), "{} should be anime-scope", i.title);
        }
        assert!(AnimeChip::All.matches(&film));
        assert!(AnimeChip::Series.matches(&series) && AnimeChip::Series.matches(&series_s));
        assert!(!AnimeChip::Series.matches(&film) && !AnimeChip::Series.matches(&film_hdr));
        assert!(AnimeChip::Movies.matches(&film) && !AnimeChip::Movies.matches(&series));
        assert!(AnimeChip::FourK.matches(&film) && !AnimeChip::FourK.matches(&series));
        assert!(AnimeChip::Hdr.matches(&film_hdr));
        assert_eq!(anime_badge(&film), "4K");
        assert_eq!(anime_badge(&series), "ANIME");
        assert_eq!(ANIME_COLS, 6);
        assert_eq!(TV_COLS, 6);
    }
    #[test]
    fn anime_audio_maps_to_nepu_categories() {
        assert_eq!(AnimeAudio::Sub.label(), "SUB");
        assert_eq!(AnimeAudio::Dub.label(), "DUB");
        assert_eq!(AnimeAudio::Sub.category(AnimeChip::All), nepu::CAT_ANIME_SUB_SERIES);
        assert_eq!(AnimeAudio::Sub.category(AnimeChip::Series), nepu::CAT_ANIME_SUB_SERIES);
        assert_eq!(AnimeAudio::Sub.category(AnimeChip::Movies), nepu::CAT_ANIME_SUB_MOVIES);
        assert_eq!(AnimeAudio::Dub.category(AnimeChip::All), nepu::CAT_ANIME_DUB_SERIES);
        assert_eq!(AnimeAudio::Dub.category(AnimeChip::Movies), nepu::CAT_ANIME_DUB_MOVIES);
        assert!(AnimeChip::Series.category_changes_catalog());
        assert!(!AnimeChip::FourK.category_changes_catalog());
    }

}
