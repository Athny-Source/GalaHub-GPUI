//! Settings page model (U6, concept I5) — pure, tabled.
//!
//! Reads the real `settings` rows from hub.db (via `galahub_core::db::settings_all`)
//! and describes the download-arbitration preferences from
//! `docs/design/DOWNLOAD-ARBITRATION.md` + `POSTER-STORAGE.md`. **Read-only
//! until U7**: nothing here writes, and the page never shows a value it did not
//! read from the database (or a documented default clearly labelled as one).

use std::collections::BTreeMap;

use crate::prefs::Prefs;
use crate::theme::ThemeId;

/// Mask used for credential values. Only the last 4 characters stay visible
/// (and only when the value is longer than 4 characters).
pub const MASK: &str = "••••••••";

/// Keys whose value is a credential: never rendered in full.
pub fn is_secret(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    k.ends_with("_key")
        || k.ends_with("_secret")
        || k.ends_with("_token")
        || k.ends_with("_password")
        || k.contains("api_key")
        || k.contains("client_secret")
}

/// Keys that store a boolean flag ("1" / "0") in the reference app.
const FLAG_KEYS: &[&str] = &[
    "downloads.auto_delete_watched_30d",
    "downloads.notify_complete",
    "subtitle_auto",
    "anime4k_enabled",
    "skip_intros",
    "skip_recaps",
    "skip_credits",
    "sb_enabled",
    "sb_dearrow",
    "scrob_enabled",
    "trakt_scrobble_enabled",
    "discord_enabled",
    "nepu_autoplay",
    "stream_buffer_aggressive",
    "autodl_enabled",
    "stremio_player_enabled",
];

pub fn is_flag_key(key: &str) -> bool {
    FLAG_KEYS.contains(&key)
}

/// Display value: secrets masked, empty = "not set", known flags On/Off,
/// long free-form values clipped with an ellipsis.
pub fn display_value(key: &str, raw: &str) -> String {
    if raw.is_empty() {
        return "not set".to_string();
    }
    if is_secret(key) {
        let n = raw.chars().count();
        if n <= 4 {
            return MASK.to_string();
        }
        let tail: String = raw.chars().skip(n - 4).collect();
        return format!("{MASK}{tail}");
    }
    if is_flag_key(key) {
        return match raw.trim() {
            "1" => "On".to_string(),
            "0" => "Off".to_string(),
            _ => raw.to_string(),
        };
    }
    if raw.chars().count() > 72 {
        let head: String = raw.chars().take(72).collect();
        return format!("{head}…");
    }
    raw.to_string()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Section {
    Appearance,
    Downloads,
    Playback,
    Subtitles,
    Sources,
    Keys,
    Other,
}

/// Section order on the page; headings are uppercase tag labels.
pub const SECTIONS: [(Section, &str); 7] = [
    (Section::Appearance, "APPEARANCE"),
    (Section::Downloads, "DOWNLOADS"),
    (Section::Playback, "PLAYBACK"),
    (Section::Subtitles, "SUBTITLES"),
    (Section::Sources, "SOURCES"),
    (Section::Keys, "API KEYS"),
    (Section::Other, "OTHER STORED SETTINGS"),
];

pub fn section_of(key: &str) -> Section {
    match key {
        "ui_theme" => Section::Appearance,
        "tmdb_api_key" | "openrouter_api_key" => Section::Keys,
        "subtitle_lang" | "subtitle_auto" => Section::Subtitles,
        _ => {
            if key.starts_with("downloads.")
                || key.starts_with("autodl_")
                || key.starts_with("posters_")
                || key == "prefer_source"
            {
                Section::Downloads
            } else if key.starts_with("igdb_") {
                Section::Keys
            } else if key.starts_with("subtitle_") {
                Section::Subtitles
            } else if key.starts_with("nepu_") || key.starts_with("stremio_") {
                Section::Sources
            } else if matches!(
                key,
                "video_fill_mode"
                    | "stream_buffer_aggressive"
                    | "discord_enabled"
                    | "discord_app_id"
                    | "trakt_scrobble_enabled"
            ) || key.starts_with("anime4k_")
                || key.starts_with("skip_")
                || key.starts_with("sb_")
                || key.starts_with("scrob_")
            {
                Section::Playback
            } else {
                Section::Other
            }
        }
    }
}

/// Friendly label for the known keys the reference app writes; unknown keys
/// fall through to the raw key (shown verbatim so nothing is hidden).
pub fn label_of(key: &str) -> &str {
    match key {
        "ui_theme" => "Colour theme (Tauri picker)",
        "downloads.concurrent_jobs" => "Downloads at once",
        "downloads.concurrent_fragments" => "Fragments per download",
        "downloads.auto_delete_watched_30d" => "Auto-delete watched downloads after 30 days",
        "downloads.notify_complete" => "Notify when a download completes",
        "downloads.source_priority" => "Source priority",
        "downloads.slow_lane_warning" => "Slow-lane warning",
        "posters_max_gb" => "Poster cache cap (GB)",
        "subtitle_lang" => "Subtitle language",
        "subtitle_auto" => "Auto-load subtitles",
        "video_fill_mode" => "Video fill mode",
        "stream_buffer_aggressive" => "Aggressive stream buffering",
        "anime4k_enabled" => "Anime4K enabled",
        "anime4k_mode" => "Anime4K mode",
        "skip_intros" => "Skip intros",
        "skip_recaps" => "Skip recaps",
        "skip_credits" => "Skip credits",
        "sb_enabled" => "SponsorBlock",
        "sb_categories" => "SponsorBlock categories",
        "sb_dearrow" => "DeArrow titles",
        "scrob_enabled" => "Scrobbling",
        "scrob_base_url" => "Scrobble server",
        "scrob_api_key" => "Scrobble API key",
        "trakt_scrobble_enabled" => "Trakt scrobbling",
        "discord_enabled" => "Discord Rich Presence",
        "discord_app_id" => "Discord app id",
        "nepu_base_url" => "NEPU base URL",
        "nepu_domain_override" => "NEPU domain override",
        "nepu_domain_probe" => "NEPU domain probe results",
        "nepu_autoplay" => "NEPU autoplay",
        "stremio_addons" => "Stremio addons",
        "stremio_addons_disabled" => "Stremio addons disabled",
        "autodl_enabled" => "Auto-download new episodes",
        "autodl_cap_gb" => "Auto-download size cap (GB)",
        "tmdb_api_key" => "TMDB API key",
        "openrouter_api_key" => "OpenRouter API key",
        "igdb_client_id" => "IGDB client id",
        "igdb_client_secret" => "IGDB client secret",
        "recommend_last_run" => "Recommendation last run",
        "recommend_model_used" => "Recommendation model used",
        "launcher_entries_seeded" => "Launcher entries seeded",
        other => other,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SettingRow {
    pub key: String,
    pub label: String,
    pub section: Section,
    pub value: String,
    pub secret: bool,
}

/// Every stored row, grouped by section (locked section order) then key.
pub fn entries(map: &BTreeMap<String, String>) -> Vec<SettingRow> {
    let mut out: Vec<SettingRow> = map
        .iter()
        .map(|(k, v)| SettingRow {
            key: k.clone(),
            label: label_of(k).to_string(),
            section: section_of(k),
            value: display_value(k, v),
            secret: is_secret(k),
        })
        .collect();
    out.sort_by(|a, b| {
        let sa = SECTIONS.iter().position(|(s, _)| *s == a.section).unwrap_or(usize::MAX);
        let sb = SECTIONS.iter().position(|(s, _)| *s == b.section).unwrap_or(usize::MAX);
        sa.cmp(&sb).then_with(|| a.key.cmp(&b.key))
    });
    out
}

pub fn rows_in(rows: &[SettingRow], section: Section) -> Vec<SettingRow> {
    rows.iter().filter(|r| r.section == section).cloned().collect()
}

/// Number of stored rows whose value is a masked credential.
pub fn secret_count(rows: &[SettingRow]) -> usize {
    rows.iter().filter(|r| r.secret && r.value != "not set").count()
}

// ── Download source arbitration (DOWNLOAD-ARBITRATION.md) ────────────────

/// Planned hub.db keys for the arbitration preferences. Absent today (the
/// Tauri app keeps `prefer_source` per job); the page shows the documented
/// defaults and labels them as defaults, never as stored choices.
pub const KEY_SOURCE_PRIORITY: &str = "downloads.source_priority";
pub const KEY_SLOW_LANE_WARNING: &str = "downloads.slow_lane_warning";
pub const KEY_POSTERS_MAX_GB: &str = "posters_max_gb";
/// Reference concurrency keys (`downloads.rs` get_concurrent_jobs / _fragments).
pub const KEY_CONCURRENT_JOBS: &str = "downloads.concurrent_jobs";
pub const KEY_CONCURRENT_FRAGMENTS: &str = "downloads.concurrent_fragments";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SourcePriority {
    QualityFirst,
    Fastest,
    NepuFirst,
}

impl SourcePriority {
    pub fn label(self) -> &'static str {
        match self {
            SourcePriority::QualityFirst => "Quality first (recommended)",
            SourcePriority::Fastest => "Fastest",
            SourcePriority::NepuFirst => "NEPU first",
        }
    }
    pub fn note(self) -> &'static str {
        match self {
            SourcePriority::QualityFirst => "Highest quality bucket (4K/HDR > 1080p) wins; fastest lane within it. Never below 1080p.",
            SourcePriority::Fastest => "Fastest measured lane first, still never below 1080p.",
            SourcePriority::NepuFirst => "Force NEPU ahead of every other source (owner override).",
        }
    }
    /// Value stored in hub.db (round-trips through `parse_priority`).
    pub fn key(self) -> &'static str {
        match self {
            SourcePriority::QualityFirst => "quality",
            SourcePriority::Fastest => "fastest",
            SourcePriority::NepuFirst => "nepu",
        }
    }
}

/// Choices the poster-cap control cycles through (GB). The documented default
/// is 4; a reset (unset row) falls back to it.
pub const POSTER_CAP_CHOICES: [u32; 4] = [2, 4, 8, 16];

/// The next poster-cache cap after `current` in the fixed choice list
/// (wraps; an off-list stored value advances to the first larger choice).
pub fn next_poster_cap(current: u32) -> u32 {
    POSTER_CAP_CHOICES
        .iter()
        .find(|c| **c > current)
        .copied()
        .unwrap_or(POSTER_CAP_CHOICES[0])
}

/// Design order for the option list (owner decision 1: quality first default).
pub const PRIORITIES: [SourcePriority; 3] = [
    SourcePriority::QualityFirst,
    SourcePriority::Fastest,
    SourcePriority::NepuFirst,
];

pub fn parse_priority(s: &str) -> Option<SourcePriority> {
    match s.trim().to_ascii_lowercase().as_str() {
        "quality" | "quality_first" | "quality-first" => Some(SourcePriority::QualityFirst),
        "fastest" | "speed" => Some(SourcePriority::Fastest),
        "nepu" | "nepu_first" | "nepu-first" => Some(SourcePriority::NepuFirst),
        _ => None,
    }
}

pub const DEFAULT_POSTERS_MAX_GB: u32 = 4;
/// Season/episode rule shown on the Downloads card.
pub const SEASON_NOTE: &str =
    "Season downloads run one episode at a time (E01 → E0N) — never all episodes at once.";
/// Design rule: amber slow-lane chip when NEPU is the only candidate and the
/// estimate at measured speed exceeds 60 minutes.
pub const SLOW_LANE_NOTE: &str =
    "When only the slow lane (NEPU) is left and the estimate exceeds 60 minutes, the job card gets an amber “slow lane” chip. No blocking prompt.";

#[derive(Debug, Clone, PartialEq)]
pub struct ArbitrationView {
    pub priority: SourcePriority,
    /// Whether the priority came from hub.db (`false` = documented default).
    pub priority_stored: bool,
    pub slow_lane_warning: bool,
    pub slow_lane_stored: bool,
    pub posters_max_gb: u32,
    pub posters_stored: bool,
}

pub fn arbitration(map: &BTreeMap<String, String>) -> ArbitrationView {
    let stored_priority = map.get(KEY_SOURCE_PRIORITY).and_then(|v| parse_priority(v));
    let stored_slow = map.get(KEY_SLOW_LANE_WARNING).map(|v| v.trim() != "0");
    let stored_cap = map
        .get(KEY_POSTERS_MAX_GB)
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|n| *n >= 1);
    ArbitrationView {
        priority: stored_priority.unwrap_or(SourcePriority::QualityFirst),
        priority_stored: stored_priority.is_some(),
        slow_lane_warning: stored_slow.unwrap_or(true),
        slow_lane_stored: stored_slow.is_some(),
        posters_max_gb: stored_cap.unwrap_or(DEFAULT_POSTERS_MAX_GB),
        posters_stored: stored_cap.is_some(),
    }
}

// ── Download concurrency (reference downloads.rs defaults/ranges) ────────

pub const DEFAULT_CONCURRENT_JOBS: u32 = 2;
pub const MIN_CONCURRENT_JOBS: u32 = 1;
pub const MAX_CONCURRENT_JOBS: u32 = 4;
pub const DEFAULT_CONCURRENT_FRAGMENTS: u32 = 8;
pub const MAX_CONCURRENT_FRAGMENTS: u32 = 32;

#[derive(Debug, Clone, PartialEq)]
pub enum ConcStatus {
    /// Stored value parsed and is in range — the effective value is the stored one.
    Stored,
    /// Key absent (or blank): the reference default applies.
    Default,
    /// Stored value is not a number in range: the reference falls back to the default.
    Invalid(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Concurrency {
    pub effective: u32,
    pub status: ConcStatus,
}

impl Concurrency {
    /// One honest line: effective value + where it came from.
    pub fn line(&self, default: u32, max: u32) -> String {
        match &self.status {
            ConcStatus::Stored => format!("{} (stored in hub.db)", self.effective),
            ConcStatus::Default => format!("{} (default · not stored yet)", self.effective),
            ConcStatus::Invalid(raw) => format!(
                "{} (default · stored “{raw}” is outside 1–{max}; using {default})",
                self.effective
            ),
        }
    }
}

fn parse_conc(
    map: &BTreeMap<String, String>,
    key: &str,
    default: u32,
    min: u32,
    max: u32,
) -> Concurrency {
    match map.get(key).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) {
        None => Concurrency { effective: default, status: ConcStatus::Default },
        Some(raw) => match raw.parse::<u32>() {
            Ok(n) if (min..=max).contains(&n) => {
                Concurrency { effective: n, status: ConcStatus::Stored }
            }
            _ => Concurrency { effective: default, status: ConcStatus::Invalid(raw) },
        },
    }
}

/// Effective "downloads at once" (reference `get_concurrent_jobs`).
pub fn concurrent_jobs(map: &BTreeMap<String, String>) -> Concurrency {
    parse_conc(
        map,
        KEY_CONCURRENT_JOBS,
        DEFAULT_CONCURRENT_JOBS,
        MIN_CONCURRENT_JOBS,
        MAX_CONCURRENT_JOBS,
    )
}

/// Effective HLS/DASH fragment concurrency (`yt-dlp -N`).
pub fn concurrent_fragments(map: &BTreeMap<String, String>) -> Concurrency {
    parse_conc(
        map,
        KEY_CONCURRENT_FRAGMENTS,
        DEFAULT_CONCURRENT_FRAGMENTS,
        1,
        MAX_CONCURRENT_FRAGMENTS,
    )
}

/// Honest note shown when a write is attempted with the gate closed (U7).
pub const WRITES_DISABLED_NOTE: &str =
    "Nothing saved — writes are disabled. Set GALAHUB_ALLOW_WRITES=1 and restart GalaHub to enable them (hub.db is untouched).";

/// Short gate line for the Settings subtitle / footer.
pub const GATE_ON_LINE: &str = "writes enabled (GALAHUB_ALLOW_WRITES=1) — each save copies hub.db to hub.db.bak-<ts> first";
pub const GATE_OFF_LINE: &str = "read-only — set GALAHUB_ALLOW_WRITES=1 and restart to edit";

/// Honest note shown by the Hub → RELEASES grid when hub.db has no TMDB key
/// (ReleaseWatcher.tsx's "Not connected — add a TMDB API key in Settings").
pub const TMDB_KEY_MISSING_NOTE: &str =
    "Not connected — add a TMDB API key in Settings to see upcoming movies & TV. (No rows are invented.)";

/// Poster cache copy (U8c): one decimal MB value from real bytes.
pub fn fmt_mb(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1_048_576.0)
}

/// Settings cache stats line from the real poster-cache index (or an honest
/// no-cache-on-disk line when the index file does not exist) plus the live
/// decoded-texture numbers from ArtCache.
pub fn cache_stats_line(stats: Option<&galahub_core::poster_store::ArtStats>, held: usize, held_bytes: u64) -> String {
    let budget_mb = crate::art::TEXTURE_BUDGET_BYTES / 1_048_576;
    match stats {
        None => format!(
            "No poster cache on disk yet — 0 files · 0.0 MB · {held} texture{} held ({budget_mb} MB texture budget).",
            if held == 1 { "" } else { "s" }
        ),
        Some(st) => format!(
            "{} file{} · {} on disk · {held} texture{} held ({} in memory · {budget_mb} MB texture budget).",
            st.files,
            if st.files == 1 { "" } else { "s" },
            fmt_mb(st.bytes),
            if held == 1 { "" } else { "s" },
            fmt_mb(held_bytes)
        ),
    }
}

/// Honest result line for one prefetch run: what the queue really did, what
/// the cap did, and (when the TMDB API key is unset) that only the URLs
/// already cached in hub.db were fetched.
pub fn prefetch_note(
    report: &galahub_core::poster_store::PrefetchReport,
    evicted: &galahub_core::poster_store::EvictReport,
    cap_gb: u32,
    tmdb_key_set: bool,
) -> String {
    let mut s = String::new();
    if !tmdb_key_set {
        s.push_str("TMDB API key not set — fetching only the image URLs already cached in hub.db. ");
    }
    s.push_str(&format!(
        "Prefetch: {} fetched · {} already cached or fresh 404 · {} not found (404, skipped for 30 days) · {} failed (retried next run).",
        report.done, report.skipped, report.missing, report.failed
    ));
    if evicted.removed > 0 {
        s.push_str(&format!(
            " Cap {cap_gb} GB: evicted {} non-library file{} ({} freed), {} left on disk; library art kept.",
            evicted.removed,
            if evicted.removed == 1 { "" } else { "s" },
            fmt_mb(evicted.bytes_freed),
            fmt_mb(evicted.remaining_bytes)
        ));
    } else {
        s.push_str(&format!(
            " Cap {cap_gb} GB: nothing evicted, {} on disk.",
            fmt_mb(evicted.remaining_bytes)
        ));
    }
    s
}

/// Copy for the empty queue: no ok TMDB rows in hub.db -> nothing to fetch.
pub const PREFETCH_EMPTY_NOTE: &str =
    "Nothing to prefetch — hub.db has no ok TMDB poster/backdrop rows yet (the Tauri app fills poster_cache / backdrop_cache when it resolves metadata).";

/// Copy for a prefetch started while one is already running.
pub const PREFETCH_BUSY_NOTE: &str = "Prefetch already running — its result line will appear here.";

/// Honest result line for one local-cover-art run: real counts, plus the
/// ffmpeg that was used and its first error line when anything failed.
pub fn local_art_note(
    report: &galahub_core::poster_store::LocalArtReport,
    ffmpeg: &str,
) -> String {
    let mut s = format!(
        "Local cover art: {} extracted · {} skipped (not a local video, missing file, or already extracted) · {} failed.",
        report.extracted, report.skipped, report.failed
    );
    if report.failed > 0 {
        s.push_str(&format!(" ffmpeg: {ffmpeg}."));
        if let Some(e) = report.errors.first() {
            s.push_str(&format!(" First error: {e}."));
        }
    }
    s
}

/// Copy for an empty candidate list: no local library rows without a TMDB
/// poster in hub.db -> nothing to extract.
pub const LOCAL_ART_EMPTY_NOTE: &str =
    "Nothing to extract — hub.db has no local video rows without a TMDB poster.";

/// Copy for an extraction started while one is already running.
pub const LOCAL_ART_BUSY_NOTE: &str =
    "Local cover art extraction already running — its result line will appear here.";

/// Colour themes the reference app ships. Superseded by
/// [`crate::theme::ThemeId`] (all eleven are now ported and selectable); kept
/// for their tests + the nav/theme reference table — the live picker in the
/// shell uses [`crate::theme::ThemeId`].
#[allow(dead_code)]
pub const ACTIVE_THEME: &str = "Navy · stream";
#[allow(dead_code)]
pub const UNPORTED_THEMES: [&str; 10] = [
    "Ember", "Midnight", "Forest", "Plum", "Mono", "Sunset", "Ocean", "Vanta", "Daylight", "Bloom",
];

// ── GPUI-owned preferences (prefs.rs) ───────────────────────────────────
//
// Theme, download source priority and per-source domain overrides are
// preferences the GPUI app owns outright. They are persisted to the GPUI
// prefs store (`%APPDATA%/media-hub/gpui-prefs.json`), which is **never**
// gated by `GALAHUB_ALLOW_WRITES` — that env gate only guards editing the
// Tauri-owned `hub.db`. Every save below therefore returns `Ok` and the value
// can be read back on the next launch.
//
// Wave 2 wiring: at startup read `prefs.theme()` and call
// `theme::set_active(...)`; on a picker click call `save_theme`; on a
// source-priority click call `save_source_priority` (not the hub.db path in
// the shell's `settings_apply`).

/// Persist the chosen download source priority to the GPUI prefs store.
#[allow(dead_code)] // wave 1: wired by the shell in wave 2
pub fn save_source_priority(prefs: &mut Prefs, p: SourcePriority) -> Result<(), String> {
    prefs.set_source_priority(p)
}

/// Read back the effective source priority and whether it was actually stored
/// (vs the documented `QualityFirst` default).
#[allow(dead_code)]
pub fn source_priority_pref(prefs: &Prefs) -> (SourcePriority, bool) {
    match prefs.get(KEY_SOURCE_PRIORITY).and_then(|v| parse_priority(&v)) {
        Some(p) => (p, true),
        None => (SourcePriority::QualityFirst, false),
    }
}

/// Persist the chosen theme id to the GPUI prefs store.
#[allow(dead_code)]
pub fn save_theme(prefs: &mut Prefs, id: ThemeId) -> Result<(), String> {
    prefs.set_theme(id)
}

/// Read back the stored theme id (defaults to Navy when unset/unknown).
#[allow(dead_code)]
pub fn theme_pref(prefs: &Prefs) -> ThemeId {
    prefs.theme()
}

/// Persist a per-source domain override.
#[allow(dead_code)]
pub fn save_source_domain(prefs: &mut Prefs, name: &str, domain: &str) -> Result<(), String> {
    prefs.set_source_domain(name, domain)
}

/// Read back a per-source domain override.
#[allow(dead_code)]
pub fn source_domain_pref(prefs: &Prefs, name: &str) -> Option<String> {
    prefs.source_domain(name)
}

/// Honest one-line note for a GPUI-pref save (ungated; names the file when the
/// path is known).
#[allow(dead_code)]
pub fn pref_saved_note(key: &str, value: &str, path: Option<&std::path::Path>) -> String {
    match path {
        Some(p) => format!("Saved {key} = “{value}” to {}.", p.display()),
        None => format!("Saved {key} = “{value}”."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn secrets_are_detected_and_masked() {
        for k in ["tmdb_api_key", "openrouter_api_key", "scrob_api_key", "igdb_client_secret", "x_token", "y_password"] {
            assert!(is_secret(k), "{k} should be secret");
        }
        for k in ["downloads.concurrent_jobs", "ui_theme", "nepu_base_url", "sb_categories"] {
            assert!(!is_secret(k), "{k} should not be secret");
        }
        assert_eq!(display_value("tmdb_api_key", "6e5468226cc8834c9ecced3dd7988b56"), "••••••••8b56");
        assert_eq!(display_value("openrouter_api_key", "sk-or-v1-abcdef12349a40"), "••••••••9a40");
        assert_eq!(display_value("tmdb_api_key", "abcd"), MASK);
        assert_eq!(display_value("tmdb_api_key", ""), "not set");
        // Never leaks more than 4 characters of a long secret.
        let shown = display_value("scrob_api_key", "Ea4Eq-N5i5m7aMglvYKpBsL193sRNs_wmine9lNLlUc");
        assert!(!shown.contains("Ea4Eq"));
        assert!(shown.ends_with("LlUc"));
    }

    #[test]
    fn plain_values_and_flags_render() {
        assert_eq!(display_value("ui_theme", "ember"), "ember");
        assert_eq!(display_value("sb_enabled", "0"), "Off");
        assert_eq!(display_value("subtitle_auto", "1"), "On");
        assert_eq!(display_value("nepu_autoplay", "1"), "On");
        assert_eq!(display_value("nepu_autoplay", "yes"), "yes");
        assert_eq!(display_value("sb_categories", ""), "not set");
        let long = "x".repeat(120);
        assert_eq!(display_value("sb_categories", &long).chars().count(), 73);
        assert!(is_flag_key("downloads.notify_complete"));
    }

    #[test]
    fn sections_and_labels_cover_the_reference_keys() {
        assert_eq!(section_of("ui_theme"), Section::Appearance);
        assert_eq!(section_of("downloads.concurrent_jobs"), Section::Downloads);
        assert_eq!(section_of("autodl_cap_gb"), Section::Downloads);
        assert_eq!(section_of("subtitle_lang"), Section::Subtitles);
        assert_eq!(section_of("nepu_base_url"), Section::Sources);
        assert_eq!(section_of("stremio_addons"), Section::Sources);
        assert_eq!(section_of("tmdb_api_key"), Section::Keys);
        assert_eq!(section_of("igdb_client_secret"), Section::Keys);
        assert_eq!(section_of("sb_enabled"), Section::Playback);
        assert_eq!(section_of("anime4k_mode"), Section::Playback);
        assert_eq!(section_of("recommend_last_run"), Section::Other);
        assert_eq!(label_of("downloads.concurrent_jobs"), "Downloads at once");
        assert_eq!(label_of("tmdb_api_key"), "TMDB API key");
        assert_eq!(label_of("unknown_key_xyz"), "unknown_key_xyz");
        // Locked section order: Appearance first, Other last.
        assert_eq!(SECTIONS[0].0, Section::Appearance);
        assert_eq!(SECTIONS[SECTIONS.len() - 1].0, Section::Other);
    }

    #[test]
    fn entries_group_by_section_then_key() {
        let m = map(&[
            ("ui_theme", "ember"),
            ("sb_enabled", "0"),
            ("tmdb_api_key", "6e5468226cc8834c9ecced3dd7988b56"),
            ("downloads.concurrent_jobs", "8"),
            ("downloads.concurrent_fragments", "8"),
            ("zzz_unknown", "1"),
            ("openrouter_api_key", "sk-or-abcdef9a40"),
        ]);
        let rows = entries(&m);
        let secs: Vec<Section> = rows.iter().map(|r| r.section).collect();
        assert_eq!(secs, [Section::Appearance, Section::Downloads, Section::Downloads,
            Section::Playback, Section::Keys, Section::Keys, Section::Other]);
        // Same-section rows are key-sorted.
        assert_eq!(rows[1].key, "downloads.concurrent_fragments");
        assert_eq!(rows[2].key, "downloads.concurrent_jobs");
        assert_eq!(rows[0].label, "Colour theme (Tauri picker)");
        assert_eq!(rows[3].value, "Off");
        assert_eq!(rows[4].key, "openrouter_api_key");
        assert!(rows[4].secret && rows[4].value == "••••••••9a40");
        assert_eq!(rows[5].key, "tmdb_api_key");
        assert!(rows[5].secret && rows[5].value == "••••••••8b56");
        assert!(!rows[2].secret);
        assert_eq!(secret_count(&rows), 2);
        assert_eq!(rows_in(&rows, Section::Downloads).len(), 2);
        assert_eq!(rows_in(&rows, Section::Subtitles).len(), 0);
        assert_eq!(rows.iter().find(|r| r.key == "zzz_unknown").unwrap().label, "zzz_unknown");
    }

    #[test]
    fn arbitration_defaults_match_the_design_note() {
        let a = arbitration(&BTreeMap::new());
        assert_eq!(a.priority, SourcePriority::QualityFirst);
        assert!(!a.priority_stored);
        assert!(a.slow_lane_warning);
        assert!(!a.slow_lane_stored);
        assert_eq!(a.posters_max_gb, DEFAULT_POSTERS_MAX_GB);
        assert!(!a.posters_stored);
        // Design order: Quality first (recommended), Fastest, NEPU first.
        assert_eq!(PRIORITIES[0], SourcePriority::QualityFirst);
        assert_eq!(PRIORITIES[1], SourcePriority::Fastest);
        assert_eq!(PRIORITIES[2], SourcePriority::NepuFirst);
        assert_eq!(parse_priority("fastest"), Some(SourcePriority::Fastest));
        assert_eq!(parse_priority("nepu_first"), Some(SourcePriority::NepuFirst));
        assert_eq!(parse_priority("warp"), None);
        assert_eq!(PRIORITIES[0].label(), "Quality first (recommended)");
        assert_eq!(PRIORITIES[2].label(), "NEPU first");
    }

    #[test]
    fn arbitration_reads_stored_preferences() {
        let m = map(&[
            ("downloads.source_priority", "fastest"),
            ("downloads.slow_lane_warning", "0"),
            ("posters_max_gb", "8"),
        ]);
        let a = arbitration(&m);
        assert_eq!(a.priority, SourcePriority::Fastest);
        assert!(a.priority_stored);
        assert!(!a.slow_lane_warning);
        assert!(a.slow_lane_stored);
        assert_eq!(a.posters_max_gb, 8);
        assert!(a.posters_stored);
        // Unknown priority / bogus cap fall back to documented defaults.
        let b = arbitration(&map(&[("downloads.source_priority", "warp"), ("posters_max_gb", "0")]));
        assert_eq!(b.priority, SourcePriority::QualityFirst);
        assert!(!b.priority_stored);
        assert_eq!(b.posters_max_gb, DEFAULT_POSTERS_MAX_GB);
        assert!(!b.posters_stored);
        assert_eq!(parse_priority("NEPU"), Some(SourcePriority::NepuFirst));
        assert_eq!(parse_priority("quality_first"), Some(SourcePriority::QualityFirst));
    }

    #[test]
    fn concurrency_follows_reference_defaults_and_range() {
        // Absent keys -> reference defaults, labelled default.
        let none = BTreeMap::new();
        let jobs = concurrent_jobs(&none);
        assert_eq!(jobs.effective, DEFAULT_CONCURRENT_JOBS);
        assert_eq!(jobs.status, ConcStatus::Default);
        assert_eq!(jobs.line(DEFAULT_CONCURRENT_JOBS, MAX_CONCURRENT_JOBS), "2 (default · not stored yet)");
        let frags = concurrent_fragments(&none);
        assert_eq!(frags.effective, DEFAULT_CONCURRENT_FRAGMENTS);
        assert_eq!(frags.status, ConcStatus::Default);
        // Stored in-range value wins.
        let ok = map(&[("downloads.concurrent_jobs", "3"), ("downloads.concurrent_fragments", "8")]);
        assert_eq!(concurrent_jobs(&ok).effective, 3);
        assert_eq!(concurrent_jobs(&ok).status, ConcStatus::Stored);
        assert_eq!(concurrent_jobs(&ok).line(DEFAULT_CONCURRENT_JOBS, MAX_CONCURRENT_JOBS), "3 (stored in hub.db)");
        assert_eq!(concurrent_fragments(&ok).status, ConcStatus::Stored);
        // The real hub.db carries downloads.concurrent_jobs = 8, outside 1..=4:
        // the reference falls back to 2 — shown honestly, never as 8.
        let bad = map(&[("downloads.concurrent_jobs", "8"), ("downloads.concurrent_fragments", "99")]);
        let j = concurrent_jobs(&bad);
        assert_eq!(j.effective, 2);
        assert_eq!(j.status, ConcStatus::Invalid("8".into()));
        assert_eq!(j.line(DEFAULT_CONCURRENT_JOBS, MAX_CONCURRENT_JOBS),
            "2 (default · stored “8” is outside 1–4; using 2)");
        let f = concurrent_fragments(&bad);
        assert_eq!(f.effective, 8);
        assert_eq!(f.status, ConcStatus::Invalid("99".into()));
        // Non-numeric, zero and blank values.
        assert_eq!(concurrent_jobs(&map(&[("downloads.concurrent_jobs", "abc")])).effective, 2);
        assert_eq!(concurrent_jobs(&map(&[("downloads.concurrent_jobs", "0")])).status, ConcStatus::Invalid("0".into()));
        assert_eq!(concurrent_jobs(&map(&[("downloads.concurrent_jobs", "  ")])).status, ConcStatus::Default);
    }

    #[test]
    fn static_copy_is_honest() {
        assert!(WRITES_DISABLED_NOTE.contains("GALAHUB_ALLOW_WRITES=1"));
        assert!(SEASON_NOTE.contains("one episode at a time"));
        assert!(SLOW_LANE_NOTE.contains("60 minutes"));
        assert!(UNPORTED_THEMES.contains(&"Ember") && UNPORTED_THEMES.contains(&"Midnight"));
        assert!(!UNPORTED_THEMES.contains(&ACTIVE_THEME));
        assert_eq!(MAX_CONCURRENT_JOBS, 4);
        assert_eq!(MAX_CONCURRENT_FRAGMENTS, 32);
        assert!(!GATE_ON_LINE.contains("read-only"));
        assert!(GATE_OFF_LINE.contains("GALAHUB_ALLOW_WRITES=1"));
    }

    #[test]
    fn cache_stats_line_is_honest_about_missing_and_real_indexes() {
        let none = cache_stats_line(None, 0, 0);
        assert!(none.starts_with("No poster cache on disk yet"));
        assert!(none.contains("0 files"));
        assert!(none.contains("96 MB texture budget"));
        let st = galahub_core::poster_store::ArtStats { files: 3, bytes: 768 * 1024 * 3 };
        let line = cache_stats_line(Some(&st), 2, 1_048_576 * 5 / 2);
        assert!(line.starts_with("3 files · 2.2 MB on disk"), "{line}");
        assert!(line.contains("2 textures held (2.5 MB in memory · 96 MB texture budget)"));
        let one = cache_stats_line(Some(&galahub_core::poster_store::ArtStats { files: 1, bytes: 1024 }), 1, 0);
        assert!(one.starts_with("1 file · 0.0 MB on disk"));
        assert!(one.contains("1 texture held"));
        assert_eq!(fmt_mb(0), "0.0 MB");
        assert_eq!(fmt_mb(1_048_576), "1.0 MB");
    }

    #[test]
    fn prefetch_note_states_results_cap_and_missing_key() {
        use galahub_core::poster_store::{EvictReport, PrefetchReport};
        let rep = PrefetchReport { done: 4, skipped: 10, missing: 2, failed: 1 };
        let ev = EvictReport { removed: 0, bytes_freed: 0, remaining_bytes: 8 * 1_048_576 };
        let with_key = prefetch_note(&rep, &ev, 4, true);
        assert!(!with_key.contains("TMDB API key not set"));
        assert!(with_key.contains("4 fetched"));
        assert!(with_key.contains("10 already cached or fresh 404"));
        assert!(with_key.contains("2 not found (404, skipped for 30 days)"));
        assert!(with_key.contains("1 failed (retried next run)"));
        assert!(with_key.contains("Cap 4 GB: nothing evicted, 8.0 MB on disk."));
        let ev2 = EvictReport { removed: 2, bytes_freed: 3 * 1_048_576, remaining_bytes: 5 * 1_048_576 };
        let no_key = prefetch_note(&rep, &ev2, 2, false);
        assert!(no_key.starts_with("TMDB API key not set"));
        assert!(no_key.contains("evicted 2 non-library files (3.0 MB freed), 5.0 MB left on disk; library art kept."));
        assert!(no_key.contains("Cap 2 GB"));
        let ev3 = EvictReport { removed: 1, bytes_freed: 1_048_576, remaining_bytes: 0 };
        let n = prefetch_note(&PrefetchReport::default(), &ev3, 16, true);
        assert!(n.contains("evicted 1 non-library file (1.0 MB freed)"));
        assert!(PREFETCH_EMPTY_NOTE.contains("hub.db has no ok TMDB"));
        assert!(PREFETCH_BUSY_NOTE.contains("already running"));
    }

    #[test]
    fn write_value_helpers_round_trip() {
        // Source priority keys parse back to the same option.
        for p in PRIORITIES {
            assert_eq!(parse_priority(p.key()), Some(p), "{:?}", p.key());
        }
        // Poster cap cycles through the fixed choices and wraps.
        assert_eq!(next_poster_cap(4), 8);
        assert_eq!(next_poster_cap(16), 2);
        assert_eq!(next_poster_cap(2), 4);
        // An off-list stored value advances to the first larger choice.
        assert_eq!(next_poster_cap(3), 4);
        assert_eq!(next_poster_cap(99), 2);
        // A stored key is read back by `arbitration` as stored.
        let m = map(&[
            ("downloads.source_priority", "fastest"),
            ("downloads.slow_lane_warning", "0"),
            ("posters_max_gb", "8"),
        ]);
        let a = arbitration(&m);
        assert_eq!(a.priority, SourcePriority::Fastest);
        assert!(a.priority_stored && a.slow_lane_stored && a.posters_stored);
        assert!(!a.slow_lane_warning);
        assert_eq!(a.posters_max_gb, 8);
    }

    #[test]
    fn local_art_note_states_counts_and_first_error() {
        use galahub_core::poster_store::LocalArtReport;
        let ok = LocalArtReport { extracted: 3, skipped: 2, failed: 0, errors: vec![] };
        let n = local_art_note(&ok, "ffmpeg");
        assert!(n.starts_with("Local cover art: 3 extracted · 2 skipped"), "{n}");
        assert!(n.contains("0 failed"), "{n}");
        assert!(!n.contains("First error"), "no error text when nothing failed: {n}");

        let bad = LocalArtReport {
            extracted: 0,
            skipped: 1,
            failed: 2,
            errors: vec!["spawn ffmpeg: program not found".into()],
        };
        let n = local_art_note(&bad, "ffmpeg");
        assert!(n.contains("2 failed"), "{n}");
        assert!(n.contains("ffmpeg: ffmpeg."), "{n}");
        assert!(n.contains("First error: spawn ffmpeg: program not found."), "{n}");
        assert!(LOCAL_ART_EMPTY_NOTE.contains("no local video rows"));
        assert!(LOCAL_ART_BUSY_NOTE.contains("already running"));
    }

    #[test]
    fn source_priority_and_theme_persist_via_prefs_without_the_write_gate() {
        // The GPUI-owned prefs store is never gated by GALAHUB_ALLOW_WRITES.
        // These saves must succeed and read back on a fresh load.
        let dir = std::env::temp_dir().join(format!(
            "galahub-settings-prefs-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("gpui-prefs.json");

        let mut p = Prefs::load_from(&path);
        // Defaults before any choice.
        assert_eq!(source_priority_pref(&p), (SourcePriority::QualityFirst, false));
        assert_eq!(theme_pref(&p), ThemeId::Navy);

        // Save a non-default priority and theme — both return Ok.
        save_source_priority(&mut p, SourcePriority::Fastest).unwrap();
        save_theme(&mut p, ThemeId::Ocean).unwrap();
        save_source_domain(&mut p, "nepu", "nepu.to").unwrap();

        // A fresh load reads the choices back (persisted for next launch).
        let q = Prefs::load_from(&path);
        assert_eq!(source_priority_pref(&q), (SourcePriority::Fastest, true));
        assert_eq!(theme_pref(&q), ThemeId::Ocean);
        assert_eq!(source_domain_pref(&q, "nepu").as_deref(), Some("nepu.to"));
        assert_eq!(q.theme(), ThemeId::Ocean);
        assert_eq!(q.source_priority(), SourcePriority::Fastest);

        // The save note is honest and names the file.
        let note = pref_saved_note(KEY_SOURCE_PRIORITY, "fastest", Some(&path));
        assert!(note.contains("Saved downloads.source_priority = “fastest”"));
        assert!(note.contains("gpui-prefs.json"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
