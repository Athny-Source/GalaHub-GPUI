//! Home page model (U3): Source Hub tiles, recommendation labels, source tags
//! and the real CPU/RAM line. Everything here is derived from real data
//! (`recommendations` / `watch_history` rows, Win32 counters) — nothing is
//! invented; a missing value is an explicit empty/unavailable state.

use galahub_core::db::HistoryEntry;
use galahub_core::system::SystemSnapshot;

/// One Source Hub tile (H1): static art, click routes to the Sources page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceTile {
    pub id: &'static str,
    pub label: &'static str,
    /// Honest one-liner: what the source is, not a fake "connected" status.
    pub note: &'static str,
    pub glyph: &'static str,
}

/// Locked row order from UI-DECISIONS / U3: NEPU, Cinejoy, Movy, IPTV, Twitch,
/// Pluto TV.
pub const SOURCE_TILES: [SourceTile; 6] = [
    SourceTile { id: "nepu", label: "NEPU", note: "Stream resolver", glyph: "◈" },
    SourceTile { id: "cinejoy", label: "Cinejoy", note: "Lane resolver", glyph: "❖" },
    SourceTile { id: "movy", label: "Movy", note: "Lane resolver", glyph: "▶" },
    SourceTile { id: "iptv", label: "IPTV", note: "Playlist channels", glyph: "▤" },
    SourceTile { id: "twitch", label: "Twitch", note: "Live streams", glyph: "◉" },
    SourceTile { id: "pluto", label: "Pluto TV", note: "Free channels", glyph: "✦" },
];

/// Short uppercase label for a recommendation's `source` column (reference
/// `sourceLabel`).
pub fn rec_source_label(source: &str) -> String {
    match source {
        "nepu-release" => "NEPU".into(),
        "tmdb" => "TMDB".into(),
        "taste" => "Your taste".into(),
        "" => "Picked".into(),
        other => other.to_uppercase(),
    }
}

/// `Picked YYYY-MM-DD` (UTC) from the row's `created_at`; empty when unset.
pub fn picked_label(created_at: i64) -> String {
    let d = crate::library::fmt_date(created_at);
    if d.is_empty() {
        String::new()
    } else {
        format!("Picked {d}")
    }
}

/// Last path segment (filename) of a path or URL — honest label fallback.
pub fn base_name(path: &str) -> &str {
    let clean = path.split(['?', '#']).next().unwrap_or(path);
    clean.rsplit(['/', '\\']).find(|s| !s.is_empty()).unwrap_or(path)
}

/// Short codec/container label from the real extension (reference
/// `codecLabel`): `m3u8`/`m3u` → HLS, `mp4` → MP4, extensionless URL → HLS,
/// extensionless local path → FILE.
pub fn codec_label(path: &str) -> String {
    let base = base_name(path);
    if let Some(dot) = base.rfind('.') {
        let ext = &base[dot + 1..];
        if (2..=5).contains(&ext.len()) && ext.chars().all(|c| c.is_ascii_alphanumeric()) {
            let lower = ext.to_ascii_lowercase();
            if lower == "m3u8" || lower == "m3u" {
                return "HLS".into();
            }
            return lower.to_ascii_uppercase();
        }
    }
    if path.to_ascii_lowercase().starts_with("http") || path.contains("://") {
        "HLS".into()
    } else {
        "FILE".into()
    }
}

/// Short source tag for a Continue-watching badge, derived from the real
/// path/URL and the `watch_history.source` column (reference `sourceTag`).
pub fn source_tag(path: &str, source: &str) -> String {
    let p = path.to_ascii_lowercase();
    let s = source.to_ascii_lowercase();
    if p.starts_with("nepu:") || p.contains("nepu") || s.contains("nepu") {
        return "NEPU".into();
    }
    if p.contains("youtube") || p.contains("youtu.be") || s.contains("youtube") {
        return "YT".into();
    }
    if p.contains("://") {
        return "URL".into();
    }
    codec_label(path)
}

/// Progress percent 0..=100 for a history row (`duration_sec <= 0` → 0, an
/// honest "unknown" that never shows a made-up percentage).
pub fn progress_pct(e: &HistoryEntry) -> u32 {
    if e.completed {
        return 100;
    }
    if e.duration_sec <= 0.0 || e.position_sec <= 0.0 {
        return 0;
    }
    let frac = (e.position_sec / e.duration_sec).clamp(0.0, 1.0);
    (frac * 100.0).round() as u32
}

/// Real CPU/RAM line for the Home footer. `None` snapshot (API failure on a
/// non-Windows host) is an explicit unavailable state, never a fabricated 0.
pub fn cpu_ram_line(snap: Option<&SystemSnapshot>) -> String {
    match snap {
        Some(s) => format!(
            "CPU {:.1}%  ·  RAM {:.1} / {:.1} GB",
            s.cpu_percent, s.ram_used_gb, s.ram_total_gb
        ),
        None => "CPU/RAM unavailable".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hist(path: &str, source: &str, dur: f64, pos: f64, done: bool) -> HistoryEntry {
        HistoryEntry {
            id: 1,
            source: source.into(),
            title: "T".into(),
            path: path.into(),
            duration_sec: dur,
            position_sec: pos,
            watched_at: 100,
            completed: done,
        }
    }

    #[test]
    fn source_hub_tiles_match_locked_row() {
        let labels: Vec<&str> = SOURCE_TILES.iter().map(|t| t.label).collect();
        assert_eq!(labels, ["NEPU", "Cinejoy", "Movy", "IPTV", "Twitch", "Pluto TV"]);
        assert!(SOURCE_TILES.iter().all(|t| !t.glyph.is_empty() && !t.note.is_empty()));
        let ids: Vec<&str> = SOURCE_TILES.iter().map(|t| t.id).collect();
        let mut uniq = ids.clone();
        uniq.sort();
        uniq.dedup();
        assert_eq!(uniq.len(), ids.len());
    }

    #[test]
    fn rec_source_labels_match_reference() {
        assert_eq!(rec_source_label("nepu-release"), "NEPU");
        assert_eq!(rec_source_label("tmdb"), "TMDB");
        assert_eq!(rec_source_label("taste"), "Your taste");
        assert_eq!(rec_source_label(""), "Picked");
        assert_eq!(rec_source_label("library"), "LIBRARY");
    }

    #[test]
    fn picked_label_is_real_date_or_empty() {
        assert_eq!(picked_label(0), "");
        assert_eq!(picked_label(-10), "");
        assert_eq!(picked_label(1_700_000_000), "Picked 2023-11-14");
    }

    #[test]
    fn base_name_and_codec_label() {
        assert_eq!(base_name("D:/Movies/Film.mkv"), "Film.mkv");
        assert_eq!(base_name("https://x.test/a/b.m3u8?token=1#frag"), "b.m3u8");
        assert_eq!(base_name("plain"), "plain");
        assert_eq!(codec_label("D:/Movies/Film.mkv"), "MKV");
        assert_eq!(codec_label("https://pluto.test/live.m3u8"), "HLS");
        assert_eq!(codec_label("D:/a/b.MP4"), "MP4");
        assert_eq!(codec_label("https://example.test/stream"), "HLS");
        assert_eq!(codec_label("D:/Movies/NoExt"), "FILE");
        assert_eq!(codec_label("D:/x/archive.tar.gz"), "GZ");
    }

    #[test]
    fn source_tag_from_real_path_and_source() {
        assert_eq!(source_tag("nepu:1234", ""), "NEPU");
        assert_eq!(source_tag("https://nepu.example/1", ""), "NEPU");
        assert_eq!(source_tag("https://x/y.mkv", "nepu"), "NEPU");
        assert_eq!(source_tag("https://youtube.com/watch?v=1", ""), "YT");
        assert_eq!(source_tag("https://youtu.be/abc", "local"), "YT");
        assert_eq!(source_tag("https://pluto.test/c.m3u8", "url"), "URL");
        assert_eq!(source_tag("D:/Movies/Film.mkv", "local"), "MKV");
        assert_eq!(source_tag("D:/Movies/NoExt", "local"), "FILE");
    }

    #[test]
    fn progress_pct_is_honest() {
        assert_eq!(progress_pct(&hist("a.mp4", "local", 100.0, 40.0, false)), 40);
        assert_eq!(progress_pct(&hist("a.mp4", "local", 100.0, 60.0, false)), 60);
        assert_eq!(progress_pct(&hist("a.mp4", "local", 100.0, 100.0, true)), 100);
        assert_eq!(progress_pct(&hist("a.mp4", "local", 0.0, 12.0, false)), 0);
        assert_eq!(progress_pct(&hist("a.mp4", "local", 100.0, 0.0, false)), 0);
        assert_eq!(progress_pct(&hist("a.mp4", "local", 100.0, 500.0, false)), 100);
    }

    #[test]
    fn cpu_ram_line_formats_real_values_or_unavailable() {
        assert_eq!(cpu_ram_line(None), "CPU/RAM unavailable");
        let s = SystemSnapshot { cpu_percent: 12.34, ram_used_gb: 21.44, ram_total_gb: 63.8 };
        assert_eq!(cpu_ram_line(Some(&s)), "CPU 12.3%  ·  RAM 21.4 / 63.8 GB");
    }
}
