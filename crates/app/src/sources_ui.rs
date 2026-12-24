//! `sources_ui` — pure model + honest labels for the Sources page (W2-A) and the
//! thin source pages (W2-B).
//!
//! This module holds NO rendering and does NO I/O. The shell reads real values
//! (hub.db rows, core-module consts, click-only network results) and passes them
//! here to turn into honest strings plus the page routing table. Every label is
//! derived from a real value: a missing measurement or an unread table becomes an
//! explicit `not ...` string — never an invented `online` flag, count or speed
//! (UI-DECISIONS: no fake status dots).

use galahub_core::arbitration::SourceSpeed;

/// Empty-state copy for a source with no `source_speed` row.
pub const NO_MEASUREMENT: &str = "no measurement yet";
/// Empty-state copy for a source nothing has probed yet (no fake online dot).
pub const NOT_PROBED: &str = "not probed yet";

/// One measured lane flattened from the real `source_speed` table (the rows
/// `galahub_core::arbitration::load_all` returns). A plain copy so the card
/// model never has to hold a live `Connection`.
#[derive(Debug, Clone, PartialEq)]
pub struct SpeedSample {
    pub source: String,
    pub lane: String,
    pub ewma_mib_s: f64,
    pub samples: i64,
}

impl SpeedSample {
    /// Flatten `arbitration::load_all` rows into the pure card model.
    pub fn from_rows(rows: &[SourceSpeed]) -> Vec<Self> {
        rows.iter()
            .map(|r| Self {
                source: r.source.clone(),
                lane: r.lane.clone(),
                ewma_mib_s: r.ewma_mib_s,
                samples: r.samples,
            })
            .collect()
    }
}

/// `"4.8 MiB/s"` (one decimal).
pub fn speed_value(mib_s: f64) -> String {
    format!("{mib_s:.1} MiB/s")
}

/// `"1 sample"` / `"3 samples"`.
pub fn samples_label(samples: i64) -> String {
    format!("{samples} sample{}", if samples == 1 { "" } else { "s" })
}

/// A single lane's own measured speed as `"4.8 MiB/s (n samples)"`, or
/// [`NO_MEASUREMENT`] when that exact lane has no `source_speed` row. Unlike
/// [`speed_line`] (which reports the *fastest* lane for the source), this keeps
/// the per-lane rows on the Movy/Cinejoy pages honest — every row shows its own
/// value, never a repeated source-wide best. Matched case-insensitively on both
/// `source` and `lane`; ties on duplicate rows keep the newest by sample count.
pub fn lane_speed_line(samples: &[SpeedSample], source: &str, lane: &str) -> String {
    let mut best: Option<&SpeedSample> = None;
    for s in samples.iter().filter(|s| {
        s.source.eq_ignore_ascii_case(source) && s.lane.eq_ignore_ascii_case(lane)
    }) {
        best = match best {
            None => Some(s),
            Some(b) if s.samples > b.samples => Some(s),
            other => other,
        };
    }
    match best {
        Some(s) => format!("{} ({})", speed_value(s.ewma_mib_s), samples_label(s.samples)),
        None => NO_MEASUREMENT.to_string(),
    }
}

/// The fastest measured lane for `source` as `"4.8 MiB/s (n samples)"`, or
/// [`NO_MEASUREMENT`] when the source has no `source_speed` row. Ties are broken
/// by lane name so the label is deterministic. Case-insensitive on `source`.
pub fn speed_line(samples: &[SpeedSample], source: &str) -> String {
    let mut best: Option<&SpeedSample> = None;
    for s in samples.iter().filter(|s| s.source.eq_ignore_ascii_case(source)) {
        best = match best {
            None => Some(s),
            Some(b) if s.ewma_mib_s > b.ewma_mib_s => Some(s),
            Some(b) if s.ewma_mib_s == b.ewma_mib_s && s.lane < b.lane => Some(s),
            other => other,
        };
    }
    match best {
        Some(s) => format!("{} ({})", speed_value(s.ewma_mib_s), samples_label(s.samples)),
        None => NO_MEASUREMENT.to_string(),
    }
}

/// Distinct lane names measured for `source` (sorted). Empty when nothing has
/// been probed — the Cinejoy/Movy pages show this instead of inventing lanes.
pub fn measured_lanes(samples: &[SpeedSample], source: &str) -> Vec<String> {
    let mut lanes: Vec<String> = samples
        .iter()
        .filter(|s| s.source.eq_ignore_ascii_case(source))
        .map(|s| s.lane.clone())
        .collect();
    lanes.sort();
    lanes.dedup();
    lanes
}

/// Stremio card status from the configured/enabled addon counts (both a pure
/// hub.db read — the manifest fetch behind `addons_get` is never run at render).
pub fn stremio_status(configured: usize, enabled: usize) -> String {
    if configured == 0 {
        return "not connected — 0 addons configured".to_string();
    }
    format!(
        "{configured} addon{} configured · {enabled} enabled",
        if configured == 1 { "" } else { "s" }
    )
}

/// IPTV card status. `None` = the `iptv_sources` read failed (tables absent /
/// hub.db unreadable) -> honest "not connected". `channels` is the summed
/// `iptv_sources.channel_count` so the card reads as a real count
/// (`"1 source · 1519 ch"`), never a bare number with no unit.
pub fn iptv_status(sources: Option<usize>, channels: i64) -> String {
    match sources {
        None => "not connected".to_string(),
        Some(0) => "no list loaded".to_string(),
        Some(n) => {
            let word = if n == 1 { "source" } else { "sources" };
            if channels > 0 {
                format!("{n} {word} · {channels} ch")
            } else {
                format!("{n} {word}")
            }
        }
    }
}

/// Twitch card status from the favourites count. `None` = the read failed.
pub fn twitch_status(favs: Option<usize>) -> String {
    match favs {
        None => "not connected".to_string(),
        Some(0) => "0 favourites — add a channel to follow".to_string(),
        Some(n) => format!("{n} favourite{}", if n == 1 { "" } else { "s" }),
    }
}

/// Pluto card status: honest "not loaded" until the click-only fetch runs.
pub fn pluto_status(loaded: bool, count: usize) -> String {
    if !loaded {
        NOT_PROBED.to_string()
    } else {
        format!("{count} channel{}", if count == 1 { "" } else { "s" })
    }
}

/// NEPU card status: the base domain plus the verified reality — NEPU resolves
/// through the off-screen WebView2 host and was verified live (a 1080p
/// `Playable` result). No fabricated liveness sweep is run at render.
pub fn nepu_status(domain: &str) -> String {
    format!("resolves via the off-screen WebView2 host · verified live (1080p) · base {domain}")
}

/// Movy card status from the lane-count const. Movy is *wired* — the shell
/// builds its off-screen WebView2 hosts and the resolve looks a numeric TMDB id
/// up by title — but no live Movy resolve has succeeded yet, so the copy stays
/// honest about that rather than claiming a working source.
pub fn movy_status(lane_count: usize) -> String {
    format!("{lane_count} lanes · wired (TMDB id lookup + off-screen host) — no live resolve yet")
}

/// Cinejoy card status: how many lanes actually have a measurement. The lane
/// list itself is fetched from `api.wing.st` on demand (network) and the HTTP
/// resolve was verified live, so with no `source_speed` row this reads as an
/// honest "verified but no lane list loaded yet".
pub fn cinejoy_status(measured_lanes: usize) -> String {
    if measured_lanes == 0 {
        "HTTP API resolve · verified live · lane list not loaded yet".to_string()
    } else {
        format!(
            "{measured_lanes} measured lane{}",
            if measured_lanes == 1 { "" } else { "s" }
        )
    }
}

/// Archive.org card status.
pub fn archive_status() -> String {
    "keyless search — results on submit".to_string()
}

/// Static metadata for one Sources card. The honest status/speed strings are
/// derived at render time (see the `*_status` / [`speed_line`] helpers).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CardSpec {
    /// Stable source key, also the `source_speed.source` token.
    pub id: &'static str,
    pub name: &'static str,
    pub glyph: &'static str,
    /// The AppView page id this card opens.
    pub page: &'static str,
}

/// The eight Sources cards, in the locked order.
pub const CARDS: [CardSpec; 8] = [
    CardSpec { id: "nepu", name: "NEPU", glyph: "◈", page: "source-nepu" },
    CardSpec { id: "cinejoy", name: "Cinejoy", glyph: "❖", page: "source-cinejoy" },
    CardSpec { id: "movy", name: "Movy", glyph: "▶", page: "source-movy" },
    CardSpec { id: "stremio", name: "Stremio addons", glyph: "✚", page: "source-stremio" },
    CardSpec { id: "iptv", name: "IPTV", glyph: "▤", page: "source-iptv" },
    CardSpec { id: "twitch", name: "Twitch", glyph: "◉", page: "source-twitch" },
    CardSpec { id: "pluto", name: "Pluto TV", glyph: "✦", page: "source-pluto" },
    CardSpec { id: "archive", name: "Archive.org", glyph: "⌘", page: "source-archive" },
];

/// One of the eight thin source pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourcePage {
    Nepu,
    Cinejoy,
    Movy,
    Stremio,
    Iptv,
    Twitch,
    Pluto,
    Archive,
}

impl SourcePage {
    /// Human name shown in the page heading and the top-strip tag.
    pub fn name(self) -> &'static str {
        match self {
            SourcePage::Nepu => "NEPU",
            SourcePage::Cinejoy => "Cinejoy",
            SourcePage::Movy => "Movy",
            SourcePage::Stremio => "Stremio addons",
            SourcePage::Iptv => "IPTV",
            SourcePage::Twitch => "Twitch",
            SourcePage::Pluto => "Pluto TV",
            SourcePage::Archive => "Archive.org",
        }
    }

    /// Uppercase tag form for the top strip (`GALA HUB / <TAG>`).
    pub fn tag(self) -> &'static str {
        match self {
            SourcePage::Nepu => "NEPU",
            SourcePage::Cinejoy => "CINEJOY",
            SourcePage::Movy => "MOVY",
            SourcePage::Stremio => "STREMIO ADDONS",
            SourcePage::Iptv => "IPTV",
            SourcePage::Twitch => "TWITCH",
            SourcePage::Pluto => "PLUTO TV",
            SourcePage::Archive => "ARCHIVE.ORG",
        }
    }

    /// Parse a source page id (`source-*`). `None` for any other page.
    pub fn from_page(page: &str) -> Option<Self> {
        match page {
            "source-nepu" => Some(SourcePage::Nepu),
            "source-cinejoy" => Some(SourcePage::Cinejoy),
            "source-movy" => Some(SourcePage::Movy),
            "source-stremio" => Some(SourcePage::Stremio),
            "source-iptv" => Some(SourcePage::Iptv),
            "source-twitch" => Some(SourcePage::Twitch),
            "source-pluto" => Some(SourcePage::Pluto),
            "source-archive" => Some(SourcePage::Archive),
            _ => None,
        }
    }
}

/// The sources-hub page id (cards open from here; source pages return here).
#[allow(dead_code)] // the standalone Sources hub page is retired in wave 2b
pub const SOURCES_PAGE: &str = "sources";
/// Back-affordance label on every source page.
pub const BACK_LABEL: &str = "← Settings";

/// The top-strip tag for a source page id (uppercase source name), or `None`.
pub fn source_tag(page: &str) -> Option<&'static str> {
    SourcePage::from_page(page).map(SourcePage::tag)
}

/// Honest note shown when an IPTV "+ Add list" click is refused because the
/// write gate is closed. Adds are allowed only with `GALAHUB_ALLOW_WRITES=1`
/// (the core `iptv_load_*_gated` doors take a `WriteGate` and back up hub.db
/// before writing — see `crates/core/src/iptv.rs`).
pub const IPTV_ADD_READONLY_NOTE: &str =
    "IPTV list: adding needs GALAHUB_ALLOW_WRITES=1 and a restart — this build holds hub.db read-only. Nothing was written.";

/// Whether a media URL is directly playable (used to decide play vs. honest
/// "needs the wry resolver host" note). A direct http(s) media URL plays as-is;
/// a bare id / empty string does not.
pub fn is_direct_url(url: Option<&str>) -> bool {
    matches!(url, Some(u) if u.starts_with("http://") || u.starts_with("https://"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(source: &str, lane: &str, ewma: f64, samples: i64) -> SpeedSample {
        SpeedSample {
            source: source.into(),
            lane: lane.into(),
            ewma_mib_s: ewma,
            samples,
        }
    }

    #[test]
    fn speed_value_and_samples_label_format() {
        assert_eq!(speed_value(4.8), "4.8 MiB/s");
        assert_eq!(speed_value(0.0), "0.0 MiB/s");
        assert_eq!(speed_value(12.34), "12.3 MiB/s");
        assert_eq!(samples_label(1), "1 sample");
        assert_eq!(samples_label(0), "0 samples");
        assert_eq!(samples_label(7), "7 samples");
    }

    #[test]
    fn speed_line_absent_source_is_honest() {
        let none = speed_line(&[], "cinejoy");
        assert_eq!(none, NO_MEASUREMENT);
        let rows = vec![s("movy", "miami", 4.6, 3)];
        assert_eq!(speed_line(&rows, "cinejoy"), NO_MEASUREMENT);
    }

    #[test]
    fn speed_line_picks_the_fastest_lane_and_formats() {
        let rows = vec![
            s("cinejoy", "light", 3.1, 5),
            s("cinejoy", "polaris", 4.8, 7),
            s("cinejoy", "nebula", 2.0, 1),
        ];
        assert_eq!(speed_line(&rows, "cinejoy"), "4.8 MiB/s (7 samples)");
        // A single sample reads "1 sample".
        let one = vec![s("movy", "miami", 4.7, 1)];
        assert_eq!(speed_line(&one, "movy"), "4.7 MiB/s (1 sample)");
    }

    #[test]
    fn speed_line_is_case_insensitive_and_deterministic_on_ties() {
        let rows = vec![
            s("Cinejoy", "zzz", 4.8, 2),
            s("CINEJOY", "aaa", 4.8, 2),
        ];
        // Equal speeds break by lane name ascending -> "aaa".
        assert_eq!(speed_line(&rows, "cinejoy"), "4.8 MiB/s (2 samples)");
        // And the source token is matched case-insensitively.
        assert_eq!(speed_line(&rows, "CineJoy"), "4.8 MiB/s (2 samples)");
    }

    #[test]
    fn measured_lanes_are_sorted_and_deduped() {
        let rows = vec![
            s("cinejoy", "polaris", 4.8, 1),
            s("cinejoy", "polaris", 4.8, 1), // duplicate
            s("cinejoy", "light", 3.1, 1),
            s("movy", "miami", 4.7, 1),
        ];
        assert_eq!(measured_lanes(&rows, "cinejoy"), vec!["light", "polaris"]);
        assert_eq!(measured_lanes(&rows, "movy"), vec!["miami"]);
        assert!(measured_lanes(&rows, "nepu").is_empty());
    }

    #[test]
    fn stremio_status_covers_empty_singular_and_plural() {
        assert_eq!(stremio_status(0, 0), "not connected — 0 addons configured");
        assert_eq!(stremio_status(1, 1), "1 addon configured · 1 enabled");
        assert_eq!(stremio_status(3, 2), "3 addons configured · 2 enabled");
        // All disabled still reports the configured count.
        assert_eq!(stremio_status(2, 0), "2 addons configured · 0 enabled");
    }

    #[test]
    fn iptv_status_covers_read_error_empty_and_counts() {
        assert_eq!(iptv_status(None, 0), "not connected");
        assert_eq!(iptv_status(Some(0), 0), "no list loaded");
        assert_eq!(iptv_status(Some(1), 0), "1 source");
        assert_eq!(iptv_status(Some(4), 0), "4 sources");
    }

    #[test]
    fn iptv_status_includes_the_channel_total_when_known() {
        assert_eq!(iptv_status(Some(1), 1519), "1 source · 1519 ch");
        assert_eq!(iptv_status(Some(2), 40), "2 sources · 40 ch");
        // A read with no channel count stays a bare count, never "0 ch".
        assert_eq!(iptv_status(Some(1), 0), "1 source");
    }

    #[test]
    fn twitch_status_covers_read_error_empty_and_counts() {
        assert_eq!(twitch_status(None), "not connected");
        assert_eq!(twitch_status(Some(0)), "0 favourites — add a channel to follow");
        assert_eq!(twitch_status(Some(1)), "1 favourite");
        assert_eq!(twitch_status(Some(5)), "5 favourites");
    }

    #[test]
    fn pluto_status_is_not_probed_until_loaded() {
        assert_eq!(pluto_status(false, 0), NOT_PROBED);
        // The count is ignored until a load has actually happened.
        assert_eq!(pluto_status(false, 99), NOT_PROBED);
        assert_eq!(pluto_status(true, 0), "0 channels");
        assert_eq!(pluto_status(true, 1), "1 channel");
        assert_eq!(pluto_status(true, 194), "194 channels");
    }

    #[test]
    fn nepu_movy_cinejoy_archive_status_are_honest() {
        let n = nepu_status("https://nepu.us");
        assert!(n.contains("https://nepu.us"), "{n}");
        assert!(n.contains("verified live"), "{n}");
        assert!(n.contains("off-screen WebView2 host"), "{n}");
        assert_eq!(
            movy_status(19),
            "19 lanes · wired (TMDB id lookup + off-screen host) — no live resolve yet"
        );
        assert!(cinejoy_status(0).contains("verified live"));
        assert!(cinejoy_status(0).contains("lane list not loaded"));
        assert_eq!(cinejoy_status(1), "1 measured lane");
        assert_eq!(cinejoy_status(5), "5 measured lanes");
        assert_eq!(archive_status(), "keyless search — results on submit");
    }

    #[test]
    fn card_table_is_complete_unique_and_routes() {
        assert_eq!(CARDS.len(), 8);
        let mut ids: Vec<&str> = CARDS.iter().map(|c| c.id).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 8);
        for c in CARDS {
            assert!(!c.glyph.is_empty());
            let page = SourcePage::from_page(c.page).expect("card page parses");
            assert_eq!(page.name(), c.name, "card {} name", c.id);
            assert!(c.page.starts_with("source-"));
        }
    }

    #[test]
    fn source_page_round_trips_and_tags() {
        // The eight `source-*` page ids the shell routes on.
        let pages = [
            "source-nepu",
            "source-cinejoy",
            "source-movy",
            "source-stremio",
            "source-iptv",
            "source-twitch",
            "source-pluto",
            "source-archive",
        ];
        for id in pages {
            let p = SourcePage::from_page(id).expect("page parses");
            assert_eq!(source_tag(id), Some(p.tag()));
            assert_eq!(p.tag(), p.tag().to_uppercase());
        }
        assert_eq!(SourcePage::from_page("movies"), None);
        assert_eq!(SourcePage::from_page("sources"), None);
        assert_eq!(source_tag("home"), None);
        assert_eq!(source_tag("settings"), None);
    }

    #[test]
    fn direct_url_detection_matches_playability_rule() {
        assert!(is_direct_url(Some("https://cdn/x.m3u8")));
        assert!(is_direct_url(Some("http://cdn/x.mp4")));
        assert!(!is_direct_url(Some("tt0111161")));
        assert!(!is_direct_url(Some("")));
        assert!(!is_direct_url(None));
    }

    #[test]
    fn status_constants_are_honest() {
        assert!(NO_MEASUREMENT.contains("no measurement"));
        assert!(NOT_PROBED.contains("not probed"));
        assert!(IPTV_ADD_READONLY_NOTE.contains("GALAHUB_ALLOW_WRITES=1"));
        assert!(IPTV_ADD_READONLY_NOTE.contains("Nothing was written"));
        assert_eq!(SOURCES_PAGE, "sources");
    }

    #[test]
    fn lane_speed_line_reports_each_lane_own_value() {
        let rows = vec![
            s("movy", "miami", 4.7, 3),
            s("movy", "seoul", 2.1, 5),
        ];
        // Each lane keeps its own number — no source-wide fastest bleed.
        assert_eq!(lane_speed_line(&rows, "movy", "miami"), "4.7 MiB/s (3 samples)");
        assert_eq!(lane_speed_line(&rows, "movy", "seoul"), "2.1 MiB/s (5 samples)");
        // A lane with no row is an honest "no measurement yet".
        assert_eq!(lane_speed_line(&rows, "movy", "tokyo"), NO_MEASUREMENT);
        assert_eq!(lane_speed_line(&rows, "cinejoy", "miami"), NO_MEASUREMENT);
    }

    #[test]
    fn lane_speed_line_is_case_insensitive_and_prefers_more_samples() {
        let rows = vec![
            s("Movy", "Miami", 1.0, 2),
            s("movy", "miami", 9.9, 40),
        ];
        assert_eq!(lane_speed_line(&rows, "movy", "miami"), "9.9 MiB/s (40 samples)");
    }

    #[test]
    fn speed_sample_from_rows_maps_every_field() {
        let rows = vec![
            SourceSpeed {
                source: "cinejoy".into(),
                lane: "polaris".into(),
                ewma_mib_s: 4.8,
                samples: 9,
                last_probe: 1000,
                fail_until: 0,
            },
        ];
        let samples = SpeedSample::from_rows(&rows);
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].source, "cinejoy");
        assert_eq!(samples[0].lane, "polaris");
        assert_eq!(samples[0].samples, 9);
        assert_eq!(speed_line(&samples, "cinejoy"), "4.8 MiB/s (9 samples)");
    }
}
