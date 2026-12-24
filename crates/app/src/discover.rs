//! Discover / Movies page model (U4, H2 concept): filter chips that start at
//! Movie (no "All"), the Sort control, and the left SOURCES lane pane.
//!
//! Everything here is derived from real rows: the library chips reuse the
//! Library page's `library_items` heuristics, and the lane pane reads the
//! optional `source_speed` table (DOWNLOAD-ARBITRATION). When that table is
//! absent nothing is measured yet — the pane says "not connected" /
//! "not measured yet" instead of inventing speeds.

// The Discover library listing + SOURCES pane were removed in wave 2b (Discover
// is now the NEPU catalog hub); this model is retained for its heuristics.
#![allow(dead_code)]

use galahub_core::db::{LibraryItem, SpeedRow};

use crate::library;

/// Width of the left SOURCES pane (H2 concept: 240px).
pub const SOURCES_PANE_W: f32 = 240.0;
/// Dense 5-column poster wall.
pub const WALL_COLS: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoverChip {
    Movie,
    Series,
    Anime,
    FourK,
    Hdr,
}

/// Chip row in locked H2 order — no "All" chip (owner decision).
pub const CHIPS: [DiscoverChip; 5] = [
    DiscoverChip::Movie,
    DiscoverChip::Series,
    DiscoverChip::Anime,
    DiscoverChip::FourK,
    DiscoverChip::Hdr,
];

impl DiscoverChip {
    pub fn label(self) -> &'static str {
        match self {
            DiscoverChip::Movie => "Movie",
            DiscoverChip::Series => "Series",
            DiscoverChip::Anime => "Anime",
            DiscoverChip::FourK => "4K",
            DiscoverChip::Hdr => "HDR",
        }
    }

    pub fn matches(self, item: &LibraryItem) -> bool {
        match self {
            DiscoverChip::Movie => library::is_movie(item),
            DiscoverChip::Series => library::is_tv(item),
            DiscoverChip::Anime => library::is_anime(item),
            DiscoverChip::FourK => library::has_4k(item),
            DiscoverChip::Hdr => library::has_hdr(item),
        }
    }
}

/// Sort control values. The concept's "Popular" needs a popularity signal we
/// do not have (no ratings table), so the default is the honest newest-first
/// "Recently added"; the label says exactly what is sorted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sort {
    RecentlyAdded,
    Title,
    LastPlayed,
}

pub const SORTS: [Sort; 3] = [Sort::RecentlyAdded, Sort::Title, Sort::LastPlayed];

impl Sort {
    pub fn label(self) -> &'static str {
        match self {
            Sort::RecentlyAdded => "Recently added",
            Sort::Title => "Title A–Z",
            Sort::LastPlayed => "Last played",
        }
    }

    /// Next option in `SORTS` order (what a click on the control does).
    pub fn next(self) -> Sort {
        let i = SORTS.iter().position(|s| *s == self).unwrap_or(0);
        SORTS[(i + 1) % SORTS.len()]
    }

    /// Order the rows deterministically; ties fall back to `id`.
    pub fn apply(self, items: &[LibraryItem]) -> Vec<LibraryItem> {
        let mut v = items.to_vec();
        match self {
            Sort::RecentlyAdded => v.sort_by(|a, b| {
                b.added_at.cmp(&a.added_at).then_with(|| b.id.cmp(&a.id))
            }),
            Sort::Title => v.sort_by(|a, b| {
                a.title
                    .to_lowercase()
                    .cmp(&b.title.to_lowercase())
                    .then_with(|| a.id.cmp(&b.id))
            }),
            Sort::LastPlayed => v.sort_by(|a, b| {
                b.last_played_at
                    .cmp(&a.last_played_at)
                    .then_with(|| b.added_at.cmp(&a.added_at))
                    .then_with(|| b.id.cmp(&a.id))
            }),
        }
        v
    }
}

/// One measured lane in the SOURCES pane.
#[derive(Debug, Clone, PartialEq)]
pub struct LaneRow {
    pub source: String,
    pub lane: String,
    /// Speed label (`4.8 MiB/s`), `cooling down`, or `not measured yet`.
    pub status: String,
    /// True when a real measurement backs `status` and the lane is not in
    /// cooldown.
    pub measured: bool,
    /// The fastest measured lane gets the gold left edge (concept H2).
    pub fastest: bool,
    /// Real EWMA value (0 when unmeasured) for ordering/labels.
    pub ewma_mib_s: f64,
}

/// A source group in the left pane: the known sources always appear (with
/// "not connected" until a lane row exists); unknown sources with real
/// `source_speed` rows are appended so nothing measured is hidden.
#[derive(Debug, Clone, PartialEq)]
pub struct SourceGroup {
    pub id: String,
    pub label: String,
    pub glyph: &'static str,
    pub lanes: Vec<LaneRow>,
}

/// Known sources in pane order (H2 concept: NEPU, Cinejoy, Movy, IPTV,
/// Twitch, Pluto TV, Archive.org). No fake "online" status.
pub const SOURCES: [(&str, &str, &str); 7] = [
    ("nepu", "NEPU", "◈"),
    ("cinejoy", "Cinejoy", "❖"),
    ("movy", "Movy", "▶"),
    ("iptv", "IPTV", "▤"),
    ("twitch", "Twitch", "◉"),
    ("pluto", "Pluto TV", "✦"),
    ("archive", "Archive.org", "▣"),
];

impl SourceGroup {
    /// Honest status when the group has no measured lane.
    pub fn status(&self) -> String {
        if self.lanes.is_empty() {
            return "not connected".to_string();
        }
        let best = self
            .lanes
            .iter()
            .filter(|l| l.measured)
            .fold(0.0_f64, |m, l| m.max(l.ewma_mib_s));
        let n = self.lanes.len();
        let word = if n == 1 { "lane" } else { "lanes" };
        if best > 0.0 {
            format!("{n} {word} · best {}", format_speed(best))
        } else {
            format!("{n} {word} · no measurement yet")
        }
    }
}

/// `4.8 MiB/s` (one decimal ≥ 1, two decimals below 1); empty for a
/// non-positive value (unknown is never rendered as 0).
pub fn format_speed(mib_s: f64) -> String {
    if !(mib_s > 0.0) {
        return String::new();
    }
    if mib_s >= 1.0 {
        format!("{mib_s:.1} MiB/s")
    } else {
        format!("{mib_s:.2} MiB/s")
    }
}

/// Build lane rows from real `source_speed` rows: cooldown (`fail_until` in
/// the future) wins over the EWMA; zero samples or zero speed = not measured
/// yet. `now` is unix seconds. The single fastest measured lane is flagged.
pub fn lanes(speeds: &[SpeedRow], now: i64) -> Vec<LaneRow> {
    let mut out: Vec<LaneRow> = speeds
        .iter()
        .map(|r| {
            let cooling = r.fail_until > now;
            let has_value = r.samples > 0 && r.ewma_mib_s > 0.0;
            let (status, measured) = if cooling {
                ("cooling down".to_string(), false)
            } else if !has_value {
                ("not measured yet".to_string(), false)
            } else {
                (format_speed(r.ewma_mib_s), true)
            };
            LaneRow {
                source: r.source.clone(),
                lane: r.lane.clone(),
                status,
                measured,
                fastest: false,
                ewma_mib_s: if measured { r.ewma_mib_s } else { 0.0 },
            }
        })
        .collect();
    let mut best: Option<(usize, f64)> = None;
    for (i, l) in out.iter().enumerate() {
        if l.measured && best.map(|(_, v)| l.ewma_mib_s > v).unwrap_or(true) {
            best = Some((i, l.ewma_mib_s));
        }
    }
    if let Some((i, _)) = best {
        out[i].fastest = true;
    }
    out
}

/// Group real `source_speed` rows under the known sources (in `SOURCES`
/// order), appending any measured source that is not in the known list.
pub fn build_groups(speeds: &[SpeedRow], now: i64) -> Vec<SourceGroup> {
    let all = lanes(speeds, now);
    let mut groups: Vec<SourceGroup> = SOURCES
        .iter()
        .map(|(id, label, glyph)| SourceGroup {
            id: (*id).to_string(),
            label: (*label).to_string(),
            glyph,
            lanes: all
                .iter()
                .filter(|l| l.source.eq_ignore_ascii_case(id))
                .cloned()
                .collect(),
        })
        .collect();
    let mut extras: Vec<&LaneRow> = all
        .iter()
        .filter(|l| !SOURCES.iter().any(|(id, _, _)| l.source.eq_ignore_ascii_case(id)))
        .collect();
    extras.sort_by(|a, b| a.source.cmp(&b.source).then_with(|| a.lane.cmp(&b.lane)));
    for l in extras {
        if let Some(g) = groups.iter_mut().find(|g| g.id.eq_ignore_ascii_case(&l.source)) {
            g.lanes.push(l.clone());
        } else {
            groups.push(SourceGroup {
                id: l.source.clone(),
                label: l.source.clone(),
                glyph: "•",
                lanes: vec![l.clone()],
            });
        }
    }
    groups
}

/// Quality pill text for a poster corner (`4K · HDR`, `4K`, `HDR`, or empty).
pub fn quality_pill(item: &LibraryItem) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if library::has_4k(item) {
        parts.push("4K");
    }
    if library::has_hdr(item) {
        parts.push("HDR");
    }
    parts.join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: i64, path: &str, title: &str, kind: &str, added: i64, played: Option<i64>) -> LibraryItem {
        LibraryItem {
            id,
            path: path.into(),
            title: title.into(),
            kind: kind.into(),
            added_at: added,
            last_played_at: played,
            favourite: false,
        }
    }

    fn speed(source: &str, lane: &str, ewma: f64, samples: i64, fail_until: i64) -> SpeedRow {
        SpeedRow {
            source: source.into(),
            lane: lane.into(),
            ewma_mib_s: ewma,
            samples,
            last_probe: 1_700_000_000,
            fail_until,
        }
    }

    #[test]
    fn chip_row_starts_at_movie_and_has_no_all() {
        let labels: Vec<&str> = CHIPS.iter().map(|c| c.label()).collect();
        assert_eq!(labels, ["Movie", "Series", "Anime", "4K", "HDR"]);
        assert_eq!(CHIPS[0], DiscoverChip::Movie);
        assert!(!labels.iter().any(|l| l.eq_ignore_ascii_case("all")));
    }

    #[test]
    fn chips_filter_the_real_library_rows() {
        let movie = item(1, "D:/Movies/Solaris Drift (2023).mkv", "Solaris Drift", "local", 10, None);
        let movie4k = item(2, "D:/Movies/Dune [4K HDR].mkv", "Dune [4K HDR]", "local", 20, None);
        let tv = item(3, "D:/TV/Show S01E02.mkv", "Show S01E02", "local", 30, None);
        let anime = item(4, "D:/Anime/Frieren - 05.mkv", "Frieren - 05", "local", 40, None);
        let nepu = item(5, "nepu:99", "NEPU Movie", "nepu", 50, None);
        let stream = item(6, "https://pluto.test/c.m3u8", "Pluto channel", "url", 60, None);
        let all = [movie, movie4k, tv, anime, nepu, stream];
        let ids = |c: DiscoverChip| -> Vec<i64> {
            all.iter().filter(|i| c.matches(i)).map(|i| i.id).collect()
        };
        assert_eq!(ids(DiscoverChip::Movie), vec![1, 2, 5]);
        assert_eq!(ids(DiscoverChip::Series), vec![3]);
        assert_eq!(ids(DiscoverChip::Anime), vec![4]);
        assert_eq!(ids(DiscoverChip::FourK), vec![2]);
        assert_eq!(ids(DiscoverChip::Hdr), vec![2]);
    }

    #[test]
    fn sort_cycles_and_orders_real_fields() {
        assert_eq!(SORTS[0], Sort::RecentlyAdded);
        assert_eq!(Sort::RecentlyAdded.next(), Sort::Title);
        assert_eq!(Sort::Title.next(), Sort::LastPlayed);
        assert_eq!(Sort::LastPlayed.next(), Sort::RecentlyAdded);
        assert_eq!(Sort::RecentlyAdded.label(), "Recently added");

        let a = item(1, "a.mkv", "Zeta", "local", 100, Some(50));
        let b = item(2, "b.mkv", "alpha", "local", 300, None);
        let c = item(3, "c.mkv", "Mid", "local", 200, Some(900));
        let items = vec![a, b, c];
        let ids = |s: Sort| -> Vec<i64> { s.apply(&items).iter().map(|i| i.id).collect() };
        assert_eq!(ids(Sort::RecentlyAdded), vec![2, 3, 1]);
        assert_eq!(ids(Sort::Title), vec![2, 3, 1]);
        assert_eq!(ids(Sort::LastPlayed), vec![3, 1, 2]);
        let t1 = item(7, "x.mkv", "Same", "local", 5, None);
        let t2 = item(8, "y.mkv", "Same", "local", 5, None);
        assert_eq!(
            Sort::RecentlyAdded.apply(&[t1, t2]).iter().map(|i| i.id).collect::<Vec<_>>(),
            vec![8, 7]
        );
    }

    #[test]
    fn speed_labels_are_never_zero_or_fabricated() {
        assert_eq!(format_speed(4.8), "4.8 MiB/s");
        assert_eq!(format_speed(0.57), "0.57 MiB/s");
        assert_eq!(format_speed(1.0), "1.0 MiB/s");
        assert_eq!(format_speed(0.0), "");
        assert_eq!(format_speed(-3.0), "");
        let empty = lanes(&[], 1_700_000_000);
        assert!(empty.is_empty());
        let groups = build_groups(&[], 1_700_000_000);
        assert_eq!(groups.len(), SOURCES.len());
        assert!(groups.iter().all(|g| g.lanes.is_empty() && g.status() == "not connected"));
    }

    #[test]
    fn lanes_flag_the_fastest_measured_and_respect_cooldown() {
        let now = 1_700_000_500;
        let rows = vec![
            speed("cinejoy", "nebula", 2.1, 3, 0),
            speed("cinejoy", "polaris", 4.8, 30, 0),
            speed("movy", "seattle", 4.7, 12, 0),
            speed("movy", "miami", 9.9, 5, now + 100),
            speed("nepu", "default", 0.57, 4, 0),
            speed("nepu", "fresh", 0.0, 0, 0),
        ];
        let ls = lanes(&rows, now);
        assert_eq!(ls.len(), 6);
        assert_eq!(ls[0].status, "2.1 MiB/s");
        assert!(ls[0].measured && !ls[0].fastest);
        assert_eq!(ls[1].status, "4.8 MiB/s");
        assert!(ls[1].measured && ls[1].fastest);
        assert_eq!(ls[2].status, "4.7 MiB/s");
        assert!(!ls[2].fastest);
        assert_eq!(ls[3].status, "cooling down");
        assert!(!ls[3].measured && !ls[3].fastest);
        assert_eq!(ls[4].status, "0.57 MiB/s");
        assert_eq!(ls[5].status, "not measured yet");
        assert!(!ls[5].measured);

        let g = build_groups(&rows, now);
        assert_eq!(g.len(), SOURCES.len());
        let cinejoy = g.iter().find(|x| x.id == "cinejoy").unwrap();
        assert_eq!(cinejoy.lanes.len(), 2);
        assert_eq!(cinejoy.status(), "2 lanes · best 4.8 MiB/s");
        let nepu = g.iter().find(|x| x.id == "nepu").unwrap();
        assert_eq!(nepu.status(), "2 lanes · best 0.57 MiB/s");
        let iptv = g.iter().find(|x| x.id == "iptv").unwrap();
        assert_eq!(iptv.status(), "not connected");
    }

    #[test]
    fn unknown_measured_source_is_appended_not_hidden() {
        let rows = vec![speed("stremio", "addon", 3.3, 2, 0)];
        let g = build_groups(&rows, 1_700_000_000);
        assert_eq!(g.len(), SOURCES.len() + 1);
        let last = g.last().unwrap();
        assert_eq!(last.id, "stremio");
        assert_eq!(last.lanes[0].status, "3.3 MiB/s");
        assert!(last.lanes[0].fastest);
    }

    #[test]
    fn quality_pill_uses_real_markers_only() {
        let plain = item(1, "D:/x.mkv", "Plain", "local", 1, None);
        let uhd = item(2, "D:/x/4K.mkv", "Dune 4K HDR", "local", 1, None);
        let hdr = item(3, "D:/x.mkv", "Film HDR", "local", 1, None);
        assert_eq!(quality_pill(&plain), "");
        assert_eq!(quality_pill(&uhd), "4K · HDR");
        assert_eq!(quality_pill(&hdr), "HDR");
    }
}
