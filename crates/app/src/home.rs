//! Home page model (U3): recommendation labels, source tags and the real
//! CPU/RAM line. Everything here is derived from real data (`recommendations` /
//! `watch_history` rows, Win32 counters) — nothing is invented; a missing value
//! is an explicit empty/unavailable state.

use galahub_core::db::{HistoryEntry, Recommendation};
use galahub_core::recommender::RecommendStatus;
use galahub_core::system::SystemSnapshot;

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

/// Whether a stored recommendation title is a usable Spotlight hero title: a
/// displayed title that is not empty and not one of the derived junk labels
/// (`Untitled`, `Untitled file`, `Video stream`). A library-sourced pick whose
/// title is a bare hash/stream name is therefore skipped for the hero.
pub fn is_meaningful_hero_title(raw: &str) -> bool {
    let t = crate::titles::display_title(raw);
    let t = t.trim();
    !t.is_empty()
        && t != crate::titles::UNTITLED
        && t != crate::titles::UNTITLED_FILE
        && t != crate::titles::VIDEO_STREAM
}

/// Pick the Spotlight hero from the stored picks (already newest-run first):
/// the first pick whose title is meaningful, so a junk-titled library clip
/// never headlines the page while a titled pick exists. Falls back to the
/// newest pick when *every* pick is junk (the page still shows something the
/// recommender actually stored — nothing is fabricated), else `None`.
pub fn pick_hero(recs: &[Recommendation]) -> Option<Recommendation> {
    let first = recs.first()?;
    Some(
        recs.iter()
            .find(|r| is_meaningful_hero_title(&r.title))
            .cloned()
            .unwrap_or_else(|| first.clone()),
    )
}

/// The episodes pill text for a title/subtitle that really carries an episode
/// marker (`Dexter S01E03`, `Show S1E1`, `cloak S02 E10`). The marker must be an
/// adjacent `S<digits>E<digits>` (optionally spaced) — a bare season (`S5`) or
/// prose (`Season 1 Episode 1`) matches nothing. The result is normalised to
/// two digits each (`S01E03`). Real text only; `None` when there is no episode.
pub fn episode_pill(text: &str) -> Option<String> {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut i = 0;
    while i < n {
        if chars[i].eq_ignore_ascii_case(&'s') {
            let s_start = i + 1;
            let mut j = s_start;
            while j < n && chars[j].is_ascii_digit() && j - s_start < 2 {
                j += 1;
            }
            if j > s_start {
                // Skip a single optional space/separator before the episode marker.
                let mut e_pos = j;
                if e_pos < n && (chars[e_pos] == ' ' || chars[e_pos] == '-') {
                    e_pos += 1;
                }
                if e_pos < n && chars[e_pos].eq_ignore_ascii_case(&'e') {
                    let e_start = e_pos + 1;
                    let mut k = e_start;
                    while k < n && chars[k].is_ascii_digit() && k - e_start < 2 {
                        k += 1;
                    }
                    if k > e_start {
                        let season: String = chars[s_start..j].iter().collect();
                        let episode: String = chars[e_start..k].iter().collect();
                        if let (Ok(s), Ok(e)) = (season.parse::<u32>(), episode.parse::<u32>()) {
                            return Some(format!("S{s:02}E{e:02}"));
                        }
                    }
                }
            }
        }
        i += 1;
    }
    None
}

/// Up to `up_to` real stored picks to feature in the Home hero slideshow: only
/// rows whose `poster` URL resolves to real on-disk art (`has_art(url)`), so a
/// slide never headlines a banner with no backdrop image. The meaningful-titled
/// hero ([`pick_hero`]) leads when it is among them, the rest keep their stored
/// (newest-run-first) order. Anything with no art is skipped — nothing is
/// invented.
pub fn featured(
    recs: &[Recommendation],
    up_to: usize,
    has_art: &dyn Fn(&str) -> bool,
) -> Vec<Recommendation> {
    let mut with_art: Vec<Recommendation> = recs
        .iter()
        .filter(|r| r.poster.as_deref().map(has_art).unwrap_or(false))
        .cloned()
        .collect();
    if let Some(hero) = pick_hero(recs)
        && let Some(pos) = with_art.iter().position(|r| r.id == hero.id)
    {
        let h = with_art.remove(pos);
        with_art.insert(0, h);
    }
    with_art.truncate(up_to);
    with_art
}

/// Paging for a Home row of `len` items shown `per` at a time: returns the
/// clamped current `page` and the total `pages` (always at least 1). Pure so the
/// ◀ / ▶ arrow paging is unit-tested.
pub fn page_bounds(len: usize, page: usize, per: usize) -> (usize, usize) {
    let per = per.max(1);
    let pages = len.div_ceil(per).max(1);
    (page.min(pages - 1), pages)
}

/// The recommender status line shown under PICKED FOR YOU / in the Spotlight
/// empty state: last run (real date or "never run"), the model used, the live
/// model availability, and the stored pick count. Everything comes from real
/// `recommender::status` data — nothing is invented. `None` when no status has
/// been read yet (the line is simply absent).
pub fn rec_status_line(status: Option<&RecommendStatus>) -> Option<String> {
    let s = status?;
    let when = crate::library::fmt_date(s.last_run);
    let model = if s.model_used.is_empty() {
        "unknown model".to_string()
    } else {
        s.model_used.clone()
    };
    let avail = match (&s.llama_server, s.openrouter) {
        (Some(base), _) => format!("llama-server {base}"),
        (None, true) => "OpenRouter key set (no llama-server)".to_string(),
        (None, false) => "no model reachable".to_string(),
    };
    Some(if when.is_empty() {
        format!(
            "Recommender: never run · {avail} · {} pick(s) stored",
            s.stored_count
        )
    } else {
        format!(
            "Recommender: last run {when} · {model} · {avail} · {} pick(s) stored",
            s.stored_count
        )
    })
}

/// The Home note after a pick is dismissed ("× Not interested"). Reference
/// `Dismissed “title”` — states exactly what happened, nothing more.
pub fn dismiss_note(title: &str) -> String {
    format!("Dismissed “{title}” — it won't appear in future picks.")
}

/// The Home note after every dismissal is cleared.
pub fn restore_note() -> String {
    "Restored dismissed picks.".to_string()
}

/// The section-header link label for the dismissed-picks restore control:
/// `Some("Restore dismissed (N)")` when any dismissal exists, else `None`.
pub fn dismissed_link_label(count: usize) -> Option<String> {
    (count > 0).then(|| format!("Restore dismissed ({count})"))
}

/// The Home note after an idle auto-refresh stored `n` picks. The count is a
/// real stored-row count from the finished run (never a guess).
pub fn auto_refresh_note(n: usize) -> String {
    let plural = if n == 1 { "" } else { "s" };
    format!("Auto-refreshed while idle (local model) — {n} pick{plural} stored.")
}


/// Index into the top-N popular list for the Home hero feature. Deterministic
/// for a given `seed` (nanosecond clock in the app) and always in bounds.
pub fn popular_pick_index(len: usize, seed: u64) -> usize {
    if len == 0 {
        0
    } else {
        (seed % len as u64) as usize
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

    fn rec(id: i64, title: &str) -> Recommendation {
        Recommendation {
            id,
            title: title.into(),
            reason: String::new(),
            source: "library".into(),
            poster: None,
            created_at: 100,
            play_url: None,
            play_stream_id: None,
        }
    }

    #[test]
    fn meaningful_hero_title_skips_derived_junk_labels() {
        assert!(is_meaningful_hero_title("Avengers: Doomsday"));
        assert!(is_meaningful_hero_title("Big_Buck_Bunny_mp4_4.mkv"));
        assert!(!is_meaningful_hero_title(""));
        assert!(!is_meaningful_hero_title("   "));
        assert!(!is_meaningful_hero_title("1e50ec986bf8a5d72a3107b664f4c313.mp4"));
        assert!(!is_meaningful_hero_title("master.m3u8?advertisingId="));
    }

    #[test]
    fn pick_hero_prefers_a_titled_pick_over_a_junk_first_row() {
        // The newest pick is a junk hash clip; the hero must skip it.
        let recs = vec![
            rec(1, "1e50ec986bf8a5d72a3107b664f4c313.mp4"),
            rec(2, "Avengers: Doomsday"),
            rec(3, "Interstellar"),
        ];
        assert_eq!(pick_hero(&recs).unwrap().id, 2);
        // All junk -> honest fallback to the newest stored pick (nothing invented).
        let all_junk = vec![rec(1, "master.m3u8?x=1"), rec(2, "")];
        assert_eq!(pick_hero(&all_junk).unwrap().id, 1);
        // Empty list -> None.
        assert!(pick_hero(&[]).is_none());
        // A meaningful first pick stays.
        assert_eq!(pick_hero(&[rec(5, "Dune")]).unwrap().id, 5);
    }

    #[test]
    fn episode_pill_parses_real_markers_only() {
        assert_eq!(episode_pill("Dexter S01E03"), Some("S01E03".into()));
        assert_eq!(episode_pill("Show S1E1"), Some("S01E01".into()));
        assert_eq!(episode_pill("cloak S02 E10"), Some("S02E10".into()));
        assert_eq!(episode_pill("The Expanse S3E12 · 1080p"), Some("S03E12".into()));
        assert_eq!(episode_pill("Stranger Things S5"), None, "bare season is not an episode");
        assert_eq!(episode_pill("Season 1 Episode 1"), None, "prose is not a marker");
        assert_eq!(episode_pill(""), None);
        assert_eq!(episode_pill("Interstellar"), None);
    }

    fn with_poster(id: i64, title: &str, poster: Option<&str>) -> Recommendation {
        Recommendation { poster: poster.map(|s| s.into()), ..rec(id, title) }
    }

    #[test]
    fn featured_keeps_only_rows_with_disk_art_and_leads_with_the_hero() {
        // has_art: only "keep" stems are on disk.
        let has_art = |u: &str| u.contains("keep");
        let recs = vec![
            with_poster(1, "Junk clip", Some("https://image.tmdb.org/t/p/w342/drop.jpg")),
            with_poster(2, "Dune", Some("https://image.tmdb.org/t/p/w342/keepA.jpg")),
            with_poster(3, "Interstellar", Some("https://image.tmdb.org/t/p/w342/keepB.jpg")),
            with_poster(4, "No poster", None),
        ];
        let f = featured(&recs, 5, &has_art);
        // Only rows with on-disk art; hero (meaningful pick #2, first non-junk) leads.
        assert_eq!(f.iter().map(|r| r.id).collect::<Vec<_>>(), vec![2, 3]);
        // up_to caps the count.
        let capped = featured(&recs, 1, &has_art);
        assert_eq!(capped.len(), 1);
        assert_eq!(capped[0].id, 2);
        // No art anywhere -> empty (the shell falls back to a static hero).
        assert!(featured(&recs, 5, &|_| false).is_empty());
    }

    #[test]
    fn page_bounds_pages_and_clamps() {
        // 5 items, 3 per page -> 2 pages; page index clamps into range.
        assert_eq!(page_bounds(5, 0, 3), (0, 2));
        assert_eq!(page_bounds(5, 1, 3), (1, 2));
        assert_eq!(page_bounds(5, 9, 3), (1, 2));
        // 6 items, 3 per page -> 2 pages.
        assert_eq!(page_bounds(6, 1, 3), (1, 2));
        // Exactly one page when it fits (or is empty).
        assert_eq!(page_bounds(3, 0, 3), (0, 1));
        assert_eq!(page_bounds(0, 0, 3), (0, 1));
        // per=0 is guarded (never divides by zero).
        assert_eq!(page_bounds(4, 0, 0), (0, 4));
    }

    fn status(last_run: i64, model_used: &str, llama: Option<&str>, or: bool, stored: i64) -> RecommendStatus {
        RecommendStatus {
            last_run,
            model_used: model_used.into(),
            llama_server: llama.map(|s| s.into()),
            openrouter: or,
            stored_count: stored,
            suggestion_count: 0,
        }
    }

    #[test]
    fn rec_status_line_reports_real_values_or_never_run() {
        assert_eq!(rec_status_line(None), None);
        // Never run, no model reachable, zero stored — honest, nothing invented.
        let s = status(0, "", None, false, 0);
        assert_eq!(
            rec_status_line(Some(&s)).unwrap(),
            "Recommender: never run · no model reachable · 0 pick(s) stored"
        );
        // A real run via a local llama-server.
        let s = status(
            1_700_000_000,
            "llama-server (http://127.0.0.1:8080)",
            Some("http://127.0.0.1:8080"),
            false,
            7,
        );
        assert_eq!(
            rec_status_line(Some(&s)).unwrap(),
            "Recommender: last run 2023-11-14 · llama-server (http://127.0.0.1:8080) · llama-server http://127.0.0.1:8080 · 7 pick(s) stored"
        );
        // A real run via the OpenRouter fallback; unknown model is stated honestly.
        let s = status(1_700_000_000, "", None, true, 3);
        assert_eq!(
            rec_status_line(Some(&s)).unwrap(),
            "Recommender: last run 2023-11-14 · unknown model · OpenRouter key set (no llama-server) · 3 pick(s) stored"
        );
    }

    #[test]
    fn dismiss_restore_and_auto_notes_are_honest() {
        assert_eq!(
            dismiss_note("Dune"),
            "Dismissed “Dune” — it won't appear in future picks."
        );
        assert_eq!(restore_note(), "Restored dismissed picks.");
        // The restore link only shows when dismissals actually exist.
        assert_eq!(dismissed_link_label(0), None);
        assert_eq!(dismissed_link_label(1).unwrap(), "Restore dismissed (1)");
        assert_eq!(dismissed_link_label(7).unwrap(), "Restore dismissed (7)");
        // The auto-refresh note carries the real stored pick count.
        assert_eq!(
            auto_refresh_note(1),
            "Auto-refreshed while idle (local model) — 1 pick stored."
        );
        assert_eq!(
            auto_refresh_note(5),
            "Auto-refreshed while idle (local model) — 5 picks stored."
        );
    }
}

#[cfg(test)]
mod popular_pick_tests {
    use super::popular_pick_index;

    #[test]
    fn pick_index_is_bounded_and_deterministic() {
        assert_eq!(popular_pick_index(0, 12345), 0);
        for len in 1..=10usize {
            for seed in [0u64, 1, 9, 123456789012345] {
                let i = popular_pick_index(len, seed);
                assert!(i < len, "len {len} seed {seed} -> {i}");
            }
            assert_eq!(popular_pick_index(len, 42), popular_pick_index(len, 42));
        }
    }
}
