//! `downloads_ui` — pure, UI-agnostic view-model for the Downloads tab (W2-C).
//!
//! This module owns *presentation only*: it turns the real core download types
//! ([`galahub_core::downloads_runner::DownloadJob`]) plus an optional
//! arbitration-derived [`JobMeta`] into [`JobCard`]s and a grouped
//! [`QueueView`]. Every field is either read straight off a core type or
//! computed by a pure, tested helper — nothing is invented.
//!
//! ## Honest limits of `DownloadJob`
//!
//! The core `DownloadJob` (the single source of truth the runner writes) carries
//! `id`, `url`, `title`, `status`, `progress_percent`, `speed` (a string like
//! `"3.19MiB/s"`), `eta` (a string like `"04:12"`), `error`, `output_path`,
//! `referer` and `quality`. It does **not** record the chosen source/lane, a
//! download duration, a poster key, a file size or a season plan — those arrive
//! from the arbitration layer and are passed in as [`JobMeta`]. When a piece of
//! metadata is absent the card shows an honest unknown (`None` / "pending")
//! rather than a fabricated number. In particular there is **no duration on a
//! completed `DownloadJob`**, so `duration_label` is `None` unless the caller
//! supplies one.
//!
//! Source-pill glyphs follow the design concept
//! (`docs/design/concepts/prompt-i4-downloads.txt`): `AUTO → CINEJOY · POLARIS`.

use galahub_core::arbitration::{
    self, Candidate, EpisodeState, SeasonPlan, SourceKind, SwitchReason,
};
use galahub_core::downloads_runner::{
    DownloadJob, STATUS_CANCELED, STATUS_DONE, STATUS_DOWNLOADING, STATUS_FAILED, STATUS_PAUSED,
    STATUS_QUEUED,
};

/// MiB → Mbit (decimal SI): `1 MiB = 8.388608 Mbit`. Used for the `Mbps` label.
pub const MIB_TO_MBIT: f64 = 8.388_608;

/// Slow-lane threshold in seconds (amber chip). Mirrors
/// [`arbitration::SLOW_LANE_SECS`] (60 minutes) so the two cannot drift.
pub const SLOW_LANE_SECS: f64 = arbitration::SLOW_LANE_SECS;

// ---------------------------------------------------------------------------
// State / section
// ---------------------------------------------------------------------------

/// The coarse state a card renders. Derived from `DownloadJob::status`.
///
/// A `paused` job renders as [`JobState::Active`] (it is in-progress and
/// resumable) with the separate `paused` flag set; a `canceled` job is its own
/// state so it is never shown as a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobState {
    Active,
    Queued,
    Completed,
    Failed,
    Canceled,
}

/// The four grouped sections the header chips cover. `Canceled` jobs fold into
/// [`Section::Failed`] so the four counts always sum to the job total.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Section {
    Active,
    Queued,
    Completed,
    Failed,
}

/// Map a raw status string to a [`JobState`]. Unknown statuses read as
/// `Queued` (the least-surprising non-terminal bucket) — never invented as
/// done/failed.
pub fn job_state(status: &str) -> JobState {
    match status {
        STATUS_DOWNLOADING | STATUS_PAUSED => JobState::Active,
        STATUS_QUEUED => JobState::Queued,
        STATUS_DONE => JobState::Completed,
        STATUS_FAILED => JobState::Failed,
        STATUS_CANCELED => JobState::Canceled,
        _ => JobState::Queued,
    }
}

/// The section a state belongs to (for grouping + the header chips).
pub fn section_for(state: JobState) -> Section {
    match state {
        JobState::Active => Section::Active,
        JobState::Queued => Section::Queued,
        JobState::Completed => Section::Completed,
        JobState::Failed | JobState::Canceled => Section::Failed,
    }
}

// ---------------------------------------------------------------------------
// Season progress
// ---------------------------------------------------------------------------

/// Per-season progress for a season job ("Episode 4 of 10" + inner bar + ticks).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SeasonProgress {
    /// 1-based episode number currently downloading (the running episode).
    pub current_episode: Option<u32>,
    /// Total episodes in the plan.
    pub total: usize,
    /// Episodes already done.
    pub done: usize,
    /// Percent of the *current* episode (0..=100) — the inner bar.
    pub inner_percent: f64,
    /// Episode numbers finished so far (the tick list), in plan order.
    pub finished: Vec<u32>,
}

impl SeasonProgress {
    /// `"Episode 4 of 10"`, or `"3 of 10 done"` when nothing is running.
    pub fn label(&self) -> String {
        match self.current_episode {
            Some(ep) => format!("Episode {ep} of {}", self.total),
            None => format!("{} of {} done", self.done, self.total),
        }
    }
}

/// Derive a [`SeasonProgress`] from a real [`SeasonPlan`]. `inner_percent` is
/// the current episode's downloaded fraction (from the live job).
pub fn season_progress(plan: &SeasonPlan, inner_percent: f64) -> SeasonProgress {
    let (done, total) = plan.progress();
    let current_episode = plan
        .current()
        .and_then(|i| plan.episodes().get(i))
        .map(|e| e.episode);
    let mut finished = Vec::new();
    for (i, e) in plan.episodes().iter().enumerate() {
        if plan.state(i) == Some(EpisodeState::Done) {
            finished.push(e.episode);
        }
    }
    SeasonProgress {
        current_episode,
        total,
        done,
        inner_percent: clamp_percent(inner_percent),
        finished,
    }
}

// ---------------------------------------------------------------------------
// Formatting helpers
// ---------------------------------------------------------------------------

fn clamp_percent(p: f64) -> f64 {
    if p.is_finite() { p.clamp(0.0, 100.0) } else { 0.0 }
}

/// `78` → `"78%"` (rounded, clamped to 0..=100; non-finite → `"0%"`).
pub fn format_percent(p: f64) -> String {
    format!("{:.0}%", clamp_percent(p))
}

/// MiB/s → Mbit/s (decimal). Negative/non-finite clamps to 0.
pub fn mib_to_mbps(mib_s: f64) -> f64 {
    if mib_s.is_finite() && mib_s > 0.0 {
        mib_s * MIB_TO_MBIT
    } else {
        0.0
    }
}

/// `12.4` MiB/s → `"104.0 Mbps"`. One decimal, SI megabit.
pub fn format_speed_mbps(mib_s: f64) -> String {
    format!("{:.1} Mbps", mib_to_mbps(mib_s))
}

/// Parse a yt-dlp speed token (`"3.19MiB/s"`, `"218.53KiB/s"`, `"1.01MiB/s"`)
/// into MiB/s. Unknown/blank/`Unknown` → `None` (never a fake `0.0`).
pub fn parse_speed_mib(s: &str) -> Option<f64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    let t = t.strip_suffix("/s").unwrap_or(t);
    // Longest units first: `"1MiB"` also ends in `"B"`.
    let (num, mult) = if let Some(n) = t.strip_suffix("GiB") {
        (n, 1024.0_f64)
    } else if let Some(n) = t.strip_suffix("MiB") {
        (n, 1.0)
    } else if let Some(n) = t.strip_suffix("KiB") {
        (n, 1.0 / 1024.0)
    } else if let Some(n) = t.strip_suffix("B") {
        (n, 1.0 / (1024.0 * 1024.0))
    } else {
        return None;
    };
    let v: f64 = num.trim().parse().ok()?;
    if !v.is_finite() || v < 0.0 {
        return None;
    }
    Some(v * mult)
}

/// Total seconds → compact human duration (`"4m"`, `"1h 30m"`, `"12s"`).
pub fn format_duration(total_secs: u64) -> String {
    let h = total_secs / 3600;
    let m = (total_secs % 3600) / 60;
    let s = total_secs % 60;
    if h > 0 {
        if m > 0 {
            format!("{h}h {m}m")
        } else {
            format!("{h}h")
        }
    } else if m > 0 {
        format!("{m}m")
    } else {
        format!("{s}s")
    }
}

/// Parse a yt-dlp ETA token (`"MM:SS"` or `"HH:MM:SS"`) to a compact label
/// (`"4m"`). Blank / `Unknown` / `NA` / unparseable → `None`.
pub fn format_eta_human(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("unknown") || t.eq_ignore_ascii_case("na") {
        return None;
    }
    let parts: Vec<&str> = t.split(':').collect();
    let (h, m, s) = match parts.as_slice() {
        [m, s] => (0u64, m.parse::<u64>().ok()?, s.parse::<u64>().ok()?),
        [h, m, s] => (
            h.parse::<u64>().ok()?,
            m.parse::<u64>().ok()?,
            s.parse::<u64>().ok()?,
        ),
        _ => return None,
    };
    Some(format_duration(h * 3600 + m * 60 + s))
}

/// Short source name, title-cased (`SourceKind::Cinejoy` → `"Cinejoy"`).
pub fn source_title(source: &SourceKind) -> String {
    let s = source.as_str();
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
        None => String::new(),
    }
}

/// The failover note shown on a mid-flight switch, derived from the real core
/// [`SwitchReason`]: `"switched from Cinejoy · 429"`.
pub fn failover_note(from: &SourceKind, reason: SwitchReason) -> String {
    let name = source_title(from);
    match reason {
        SwitchReason::RateLimited => format!("switched from {name} · 429"),
        SwitchReason::Stalled => format!("switched from {name} · stalled"),
        SwitchReason::SlowThroughput { .. } => format!("switched from {name} · slow"),
    }
}

/// The amber slow-lane estimate: `Some(seconds)` when
/// [`arbitration::estimate_seconds`] exceeds [`SLOW_LANE_SECS`], else `None`.
/// Unknown size or unknown speed → `None` (no honest estimate).
pub fn slow_lane_estimate(size_bytes: Option<u64>, mib_s: Option<f64>) -> Option<f64> {
    let size = size_bytes?;
    let mib = mib_s?;
    let secs = arbitration::estimate_seconds(size, mib)?;
    if secs > SLOW_LANE_SECS {
        Some(secs)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Job card
// ---------------------------------------------------------------------------

/// Arbitration-derived metadata attached to a job id. The core `DownloadJob`
/// does not carry any of this; the caller fills what it knows and leaves the
/// rest at [`JobMeta::default`].
///
/// Note: not `PartialEq` — the raw [`SeasonPlan`] it may carry is not
/// comparable, and nothing needs to compare two metas.
#[derive(Debug, Clone, Default)]
pub struct JobMeta {
    /// The candidate arbitration chose for this job (source + lane + quality).
    pub chosen: Option<Candidate>,
    /// The full ranked candidate list (best first) — drives the "fastest" chip
    /// and the queued "will try …" note.
    pub ranked: Vec<Candidate>,
    /// A precomputed failover note (`failover_note(...)`), when the job switched.
    pub failover_note: Option<String>,
    /// The raw mid-flight switch (source switched away from + reason).
    /// [`JobCard::build`] turns this into a [`failover_note`]; a precomputed
    /// `failover_note` wins when both are set.
    pub switch: Option<(SourceKind, SwitchReason)>,
    /// Season plan progress for a season job.
    pub season: Option<SeasonProgress>,
    /// The raw season plan. [`JobCard::build`] turns this into a
    /// [`SeasonProgress`] using the live job's percent; a precomputed `season`
    /// wins when both are set.
    pub season_plan: Option<SeasonPlan>,
    /// Estimated total bytes (drives the slow-lane ETA). `None` when unknown.
    pub size_bytes: Option<u64>,
    /// The chosen lane's measured/estimated speed in MiB/s (slow-lane ETA).
    pub lane_mib_s: Option<f64>,
    /// Poster cache key for the poster slot (from the app's poster store).
    pub poster_key: Option<String>,
    /// Human duration label for a completed row. `None` — a `DownloadJob`
    /// exposes no duration, so this is only set when the caller has one.
    pub duration_label: Option<String>,
}

/// One Download-tab job card. All fields are pure derivations (see module doc).
#[derive(Debug, Clone, PartialEq)]
pub struct JobCard {
    pub id: u64,
    pub title: String,
    /// Poster slot key; `None` when no poster metadata is known.
    pub poster_key: Option<String>,
    /// `"AUTO → CINEJOY · POLARIS"`, or `"QUEUED · waiting for a free lane"`.
    pub source_pill: String,
    /// True only when the chosen lane is the top-ranked (fastest) one.
    pub fastest: bool,
    /// `"switched from Cinejoy · 429"` when the job failed over.
    pub failover_note: Option<String>,
    pub state: JobState,
    pub percent: f64,
    /// Parsed from `DownloadJob::speed`; `None` when unknown.
    pub speed_mib_s: Option<f64>,
    /// `"12.4 Mbps"`; `None` when the speed is unknown.
    pub speed_label: Option<String>,
    /// `"4m"`; `None` when the ETA is unknown.
    pub eta_label: Option<String>,
    /// The one-line status text (`"78% · 12.4 Mbps · 4m left"`).
    pub status_line: String,
    /// True when the lane's estimate exceeds 60 minutes (amber chip).
    pub slow_lane: bool,
    /// `"est 1h 30m"` when `slow_lane`, else `None`.
    pub slow_lane_label: Option<String>,
    /// Season progress for a season job.
    pub season: Option<SeasonProgress>,
    pub paused: bool,
    /// `"will try Cinejoy, then Movy, then NEPU"` for a queued card.
    pub queued_note: Option<String>,
    /// The failure reason for a failed card.
    pub error: Option<String>,
    /// Duration label for a completed row; `None` unless the caller supplied one.
    pub duration_label: Option<String>,
}

impl JobCard {
    /// Build a card from a real job + its (possibly empty) metadata.
    pub fn build(job: &DownloadJob, meta: &JobMeta) -> JobCard {
        let state = job_state(&job.status);
        let paused = job.status == STATUS_PAUSED;
        let percent = clamp_percent(job.progress_percent);
        let speed_mib_s = parse_speed_mib(&job.speed);
        let speed_label = speed_mib_s.map(format_speed_mbps);
        let eta_label = format_eta_human(&job.eta);

        let slow = slow_lane_estimate(meta.size_bytes, meta.lane_mib_s);
        // Prefer a precomputed season; otherwise derive one from a raw plan.
        let season = match (&meta.season, &meta.season_plan) {
            (Some(s), _) => {
                let mut s = s.clone();
                // The inner bar tracks the live job's current-episode progress.
                s.inner_percent = clamp_percent(job.progress_percent);
                Some(s)
            }
            (None, Some(plan)) => Some(season_progress(plan, job.progress_percent)),
            (None, None) => None,
        };
        // Prefer a precomputed failover note; otherwise derive it from the raw
        // mid-flight switch (source switched away from + reason).
        let failover = meta.failover_note.clone().or_else(|| {
            meta.switch
                .as_ref()
                .map(|(from, reason)| failover_note(from, *reason))
        });
        let status_line = status_line(
            state,
            paused,
            percent,
            &speed_label,
            &eta_label,
            &job.error,
            &meta.duration_label,
        );

        JobCard {
            id: job.id,
            title: job.title.clone(),
            poster_key: meta.poster_key.clone(),
            source_pill: source_pill(state, meta),
            fastest: is_fastest(meta),
            failover_note: failover,
            state,
            percent,
            speed_mib_s,
            speed_label,
            eta_label,
            status_line,
            slow_lane: slow.is_some(),
            slow_lane_label: slow.map(arbitration::eta_label),
            season,
            paused,
            queued_note: (state == JobState::Queued).then(|| queued_plan_note(meta)),
            error: job.error.clone(),
            duration_label: meta.duration_label.clone(),
        }
    }

    /// The section this card groups into.
    pub fn section(&self) -> Section {
        section_for(self.state)
    }
}

fn is_fastest(meta: &JobMeta) -> bool {
    match (meta.chosen.as_ref(), meta.ranked.first()) {
        (Some(c), Some(top)) => c.source == top.source && c.lane == top.lane,
        _ => false,
    }
}

fn source_pill(state: JobState, meta: &JobMeta) -> String {
    match state {
        JobState::Queued => "QUEUED · waiting for a free lane".to_string(),
        _ => match &meta.chosen {
            Some(c) => format!(
                "AUTO → {} · {}",
                c.source.as_str().to_ascii_uppercase(),
                c.lane.to_ascii_uppercase()
            ),
            None => "AUTO → pending".to_string(),
        },
    }
}

/// `"will try Cinejoy, then Movy, then NEPU"` — sourced from the ranked lanes
/// when present, else the documented default order (Cinejoy → Movy → NEPU).
fn queued_plan_note(meta: &JobMeta) -> String {
    let names: Vec<String> = if meta.ranked.is_empty() {
        vec!["Cinejoy".to_string(), "Movy".to_string(), "NEPU".to_string()]
    } else {
        let mut seen = Vec::new();
        for c in &meta.ranked {
            let name = source_title(&c.source);
            if !seen.contains(&name) {
                seen.push(name);
            }
        }
        seen
    };
    format!("will try {}", names.join(", then "))
}

fn status_line(
    state: JobState,
    paused: bool,
    percent: f64,
    speed: &Option<String>,
    eta: &Option<String>,
    error: &Option<String>,
    duration: &Option<String>,
) -> String {
    match state {
        JobState::Active => {
            let mut parts = vec![format_percent(percent)];
            if paused {
                parts.insert(0, "Paused".to_string());
            }
            if let Some(s) = speed {
                parts.push(s.clone());
            }
            if let Some(e) = eta {
                parts.push(format!("{e} left"));
            }
            parts.join(" · ")
        }
        JobState::Queued => "Queued · waiting for a free lane".to_string(),
        JobState::Completed => match duration {
            Some(d) => format!("Completed · {d}"),
            None => "Completed".to_string(),
        },
        JobState::Canceled => "Canceled".to_string(),
        JobState::Failed => error.clone().unwrap_or_else(|| "Failed".to_string()),
    }
}

// ---------------------------------------------------------------------------
// Queue view
// ---------------------------------------------------------------------------

/// Real counts behind the header chips. Sum equals the total job count.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HeaderCounts {
    pub active: usize,
    pub queued: usize,
    pub completed: usize,
    pub failed: usize,
}

/// The whole Downloads tab model: header chip counts + four grouped card lists.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct QueueView {
    pub counts: HeaderCounts,
    pub active: Vec<JobCard>,
    pub queued: Vec<JobCard>,
    pub completed: Vec<JobCard>,
    pub failed: Vec<JobCard>,
}

impl QueueView {
    /// Group cards into sections (insertion order preserved) and count them.
    pub fn new(cards: Vec<JobCard>) -> QueueView {
        let mut view = QueueView::default();
        for card in cards {
            match card.section() {
                Section::Active => view.active.push(card),
                Section::Queued => view.queued.push(card),
                Section::Completed => view.completed.push(card),
                Section::Failed => view.failed.push(card),
            }
        }
        view.counts = HeaderCounts {
            active: view.active.len(),
            queued: view.queued.len(),
            completed: view.completed.len(),
            failed: view.failed.len(),
        };
        view
    }

    /// The four sections in header order.
    pub fn sections(&self) -> [(Section, &[JobCard]); 4] {
        [
            (Section::Active, &self.active),
            (Section::Queued, &self.queued),
            (Section::Completed, &self.completed),
            (Section::Failed, &self.failed),
        ]
    }

    pub fn is_empty(&self) -> bool {
        self.total() == 0
    }

    pub fn total(&self) -> usize {
        self.counts.active + self.counts.queued + self.counts.completed + self.counts.failed
    }
}

/// Build the full tab model from the real job list, attaching per-job metadata
/// via `meta_for`.
pub fn build_queue(
    jobs: &[DownloadJob],
    meta_for: impl Fn(&DownloadJob) -> JobMeta,
) -> QueueView {
    QueueView::new(
        jobs.iter()
            .map(|j| JobCard::build(j, &meta_for(j)))
            .collect(),
    )
}

// ---------------------------------------------------------------------------
// Download action (the shell's Discover/Library ⇩ button)
// ---------------------------------------------------------------------------

/// What the shell should do with a library row when the user clicks Download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadAction {
    /// A direct http(s) URL — enqueue a real job through the queue.
    Queue,
    /// No direct URL (a bare id / local path) — needs the wry resolver host
    /// (W2-D) to turn it into a URL, so nothing can be queued yet.
    NeedsResolver,
}

/// Decide the download action for a media target. Only a direct http(s) URL is
/// queued; anything else honestly reports that resolution is still pending.
pub fn download_action(url: Option<&str>) -> DownloadAction {
    match url {
        Some(u) if u.starts_with("http://") || u.starts_with("https://") => DownloadAction::Queue,
        _ => DownloadAction::NeedsResolver,
    }
}

// ---------------------------------------------------------------------------
// Downloads URL entry (manual add: URL + quality + Start)
// ---------------------------------------------------------------------------

/// The yt-dlp quality tokens the Downloads URL row cycles through, paired with
/// the human labels the Tauri reference used (`Downloads.tsx` `QUALITY_OPTIONS`).
/// A test pins the tokens to [`galahub_core::downloads::QUALITIES`] so the two
/// cannot drift — an unrecognised token would be rejected at enqueue.
pub const QUALITY_OPTIONS: [(&str, &str); 5] = [
    ("best", "Best available"),
    ("1080p", "1080p"),
    ("720p", "720p"),
    ("480p", "480p"),
    ("audio", "Audio only (m4a)"),
];

/// The quality token at `idx` (out-of-range clamps to the last option), e.g.
/// `"best"`.
pub fn quality_token(idx: usize) -> &'static str {
    QUALITY_OPTIONS[idx.min(QUALITY_OPTIONS.len() - 1)].0
}

/// The human label for the quality at `idx` (out-of-range clamps), e.g.
/// `"Best available"`.
pub fn quality_label(idx: usize) -> &'static str {
    QUALITY_OPTIONS[idx.min(QUALITY_OPTIONS.len() - 1)].1
}

/// The next quality index (wraps). The row's pill cycles through the options.
pub fn next_quality_index(idx: usize) -> usize {
    (idx + 1) % QUALITY_OPTIONS.len()
}

/// True for a direct http(s) URL after trimming whitespace. Gates the Downloads
/// `Start` button so an empty or non-http(s) value is refused with an honest
/// hint instead of being enqueued.
pub fn is_acceptable_download_url(s: &str) -> bool {
    let t = s.trim();
    t.starts_with("http://") || t.starts_with("https://")
}

/// The finished-episode tick list (`"✓1 ✓2 ✓3"`); empty when none are done.
pub fn finished_ticks(finished: &[u32]) -> String {
    finished
        .iter()
        .map(|e| format!("✓{e}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The page subtitle counts line:
/// `"2 active · 1 queued · 14 completed · 0 failed"`.
pub fn counts_line(c: &HeaderCounts) -> String {
    format!(
        "{} active · {} queued · {} completed · {} failed",
        c.active, c.queued, c.completed, c.failed
    )
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use galahub_core::arbitration::{Episode, Quality};

    fn job(id: u64, status: &str) -> DownloadJob {
        DownloadJob {
            id,
            url: "https://cdn.example/x.m3u8".into(),
            title: format!("Movie {id}"),
            status: status.into(),
            progress_percent: 0.0,
            speed: String::new(),
            eta: String::new(),
            error: None,
            output_path: None,
            referer: None,
            quality: "best".into(),
        }
    }

    fn cand(source: SourceKind, lane: &str) -> Candidate {
        Candidate {
            source,
            lane: lane.into(),
            quality: Quality::Hd1080,
            url: "https://cdn/x".into(),
            size_hint: None,
        }
    }

    // ---- state mapping -------------------------------------------------

    #[test]
    fn job_state_maps_every_status() {
        assert_eq!(job_state(STATUS_DOWNLOADING), JobState::Active);
        assert_eq!(job_state(STATUS_PAUSED), JobState::Active);
        assert_eq!(job_state(STATUS_QUEUED), JobState::Queued);
        assert_eq!(job_state(STATUS_DONE), JobState::Completed);
        assert_eq!(job_state(STATUS_FAILED), JobState::Failed);
        assert_eq!(job_state(STATUS_CANCELED), JobState::Canceled);
        assert_eq!(job_state("weird"), JobState::Queued);
    }

    #[test]
    fn section_maps_states_and_folds_canceled_into_failed() {
        assert_eq!(section_for(JobState::Canceled), Section::Failed);
        assert_eq!(section_for(JobState::Active), Section::Active);
        assert_eq!(section_for(JobState::Queued), Section::Queued);
        assert_eq!(section_for(JobState::Completed), Section::Completed);
    }

    #[test]
    fn paused_job_is_active_and_flagged_paused() {
        let mut j = job(1, STATUS_PAUSED);
        j.progress_percent = 42.0;
        j.speed = "1.0MiB/s".into();
        let card = JobCard::build(&j, &JobMeta::default());
        assert_eq!(card.state, JobState::Active);
        assert!(card.paused);
        assert!(card.status_line.starts_with("Paused"), "{}", card.status_line);
    }

    // ---- fastest chip --------------------------------------------------

    #[test]
    fn fastest_chip_only_for_top_ranked_lane() {
        let meta = JobMeta {
            chosen: Some(cand(SourceKind::Cinejoy, "polaris")),
            ranked: vec![
                cand(SourceKind::Cinejoy, "polaris"),
                cand(SourceKind::Movy, "seattle"),
            ],
            ..Default::default()
        };
        let card = JobCard::build(&job(1, STATUS_DOWNLOADING), &meta);
        assert!(card.fastest, "top-ranked lane must get the bolt chip");
    }

    #[test]
    fn fastest_chip_absent_when_chosen_is_not_top() {
        let meta = JobMeta {
            chosen: Some(cand(SourceKind::Movy, "seattle")),
            ranked: vec![
                cand(SourceKind::Cinejoy, "polaris"),
                cand(SourceKind::Movy, "seattle"),
            ],
            ..Default::default()
        };
        let card = JobCard::build(&job(1, STATUS_DOWNLOADING), &meta);
        assert!(!card.fastest, "a non-top lane must NOT get the bolt chip");
    }

    #[test]
    fn fastest_chip_absent_without_meta() {
        let card = JobCard::build(&job(1, STATUS_DOWNLOADING), &JobMeta::default());
        assert!(!card.fastest);
        assert_eq!(card.source_pill, "AUTO → pending");
    }

    // ---- failover note -------------------------------------------------

    #[test]
    fn failover_note_rate_limited_reads_429() {
        let note = failover_note(&SourceKind::Cinejoy, SwitchReason::RateLimited);
        assert_eq!(note, "switched from Cinejoy · 429");
    }

    #[test]
    fn failover_note_stalled_and_slow() {
        assert_eq!(
            failover_note(&SourceKind::Movy, SwitchReason::Stalled),
            "switched from Movy · stalled"
        );
        assert_eq!(
            failover_note(
                &SourceKind::Nepu,
                SwitchReason::SlowThroughput {
                    observed_mib_s: 0.2,
                    estimate_mib_s: 4.8
                }
            ),
            "switched from Nepu · slow"
        );
    }

    #[test]
    fn failover_note_is_placed_on_the_card() {
        let meta = JobMeta {
            chosen: Some(cand(SourceKind::Movy, "seattle")),
            failover_note: Some(failover_note(&SourceKind::Cinejoy, SwitchReason::RateLimited)),
            ..Default::default()
        };
        let card = JobCard::build(&job(1, STATUS_DOWNLOADING), &meta);
        assert_eq!(card.failover_note.as_deref(), Some("switched from Cinejoy · 429"));
    }

    // ---- source pill ---------------------------------------------------

    #[test]
    fn source_pill_is_uppercased_source_and_lane() {
        let meta = JobMeta {
            chosen: Some(cand(SourceKind::Cinejoy, "polaris")),
            ..Default::default()
        };
        let card = JobCard::build(&job(1, STATUS_DOWNLOADING), &meta);
        assert_eq!(card.source_pill, "AUTO → CINEJOY · POLARIS");
    }

    #[test]
    fn queued_card_shows_queued_pill_and_plan_note() {
        let card = JobCard::build(&job(1, STATUS_QUEUED), &JobMeta::default());
        assert_eq!(card.source_pill, "QUEUED · waiting for a free lane");
        assert_eq!(
            card.queued_note.as_deref(),
            Some("will try Cinejoy, then Movy, then NEPU")
        );
    }

    #[test]
    fn queued_note_follows_ranked_lanes() {
        let meta = JobMeta {
            ranked: vec![
                cand(SourceKind::Movy, "seattle"),
                cand(SourceKind::Cinejoy, "polaris"),
                cand(SourceKind::Nepu, "default"),
            ],
            ..Default::default()
        };
        let card = JobCard::build(&job(1, STATUS_QUEUED), &meta);
        assert_eq!(
            card.queued_note.as_deref(),
            Some("will try Movy, then Cinejoy, then Nepu")
        );
    }

    #[test]
    fn queued_note_dedupes_repeated_sources() {
        let meta = JobMeta {
            ranked: vec![
                cand(SourceKind::Movy, "seattle"),
                cand(SourceKind::Movy, "portland"),
            ],
            ..Default::default()
        };
        let card = JobCard::build(&job(1, STATUS_QUEUED), &meta);
        assert_eq!(card.queued_note.as_deref(), Some("will try Movy"));
    }

    // ---- season --------------------------------------------------------

    #[test]
    fn season_progress_shows_episode_of_total() {
        let mut plan = SeasonPlan::new((1..=10).map(|e| Episode::new(1, e)).collect());
        // Complete three episodes, leaving the 4th running.
        for _ in 0..3 {
            plan.start_next().unwrap();
            plan.complete_current();
        }
        plan.start_next().unwrap();
        let sp = season_progress(&plan, 55.0);
        assert_eq!(sp.total, 10);
        assert_eq!(sp.done, 3);
        assert_eq!(sp.current_episode, Some(4));
        assert_eq!(sp.label(), "Episode 4 of 10");
        assert_eq!(sp.finished, vec![1, 2, 3]);
        assert_eq!(sp.inner_percent, 55.0);
    }

    #[test]
    fn season_progress_label_without_current() {
        let plan = SeasonPlan::new(vec![Episode::new(2, 1), Episode::new(2, 2)]);
        let sp = season_progress(&plan, 0.0);
        assert_eq!(sp.current_episode, None);
        assert_eq!(sp.label(), "0 of 2 done");
    }

    #[test]
    fn season_inner_percent_tracks_the_live_job() {
        let mut plan = SeasonPlan::new(vec![Episode::new(1, 1), Episode::new(1, 2)]);
        plan.start_next().unwrap();
        let meta = JobMeta {
            season: Some(season_progress(&plan, 0.0)),
            ..Default::default()
        };
        let mut j = job(1, STATUS_DOWNLOADING);
        j.progress_percent = 78.0;
        let card = JobCard::build(&j, &meta);
        assert_eq!(card.season.as_ref().unwrap().inner_percent, 78.0);
    }

    // ---- slow lane -----------------------------------------------------

    #[test]
    fn slow_lane_chip_only_above_one_hour() {
        let gib = 1024u64 * 1024 * 1024;
        // NEPU-ish 0.57 MiB/s over a typical feature (~3.3 GiB) → > 1h.
        assert!(slow_lane_estimate(Some(3_500 * 1024 * 1024), Some(0.57)).is_some());
        // Fast lane, same size → under an hour.
        assert!(slow_lane_estimate(Some(3_500 * 1024 * 1024), Some(4.8)).is_none());
        // Unknown size or speed → no estimate, never faked.
        assert!(slow_lane_estimate(None, Some(0.57)).is_none());
        assert!(slow_lane_estimate(Some(gib), None).is_none());
        assert!(slow_lane_estimate(Some(gib), Some(0.0)).is_none());
    }

    #[test]
    fn slow_lane_label_uses_core_eta_format() {
        let card = JobCard::build(
            &job(1, STATUS_DOWNLOADING),
            &JobMeta {
                size_bytes: Some(3_500 * 1024 * 1024),
                lane_mib_s: Some(0.57),
                ..Default::default()
            },
        );
        assert!(card.slow_lane);
        let label = card.slow_lane_label.unwrap();
        assert!(label.starts_with("est "), "{label}");
        assert!(label.contains('h'), "{label}");
    }

    #[test]
    fn slow_lane_false_for_fast_lane() {
        let card = JobCard::build(
            &job(1, STATUS_DOWNLOADING),
            &JobMeta {
                size_bytes: Some(3_500 * 1024 * 1024),
                lane_mib_s: Some(4.8),
                ..Default::default()
            },
        );
        assert!(!card.slow_lane);
        assert!(card.slow_lane_label.is_none());
    }

    // ---- header counts / sections -------------------------------------

    #[test]
    fn header_counts_are_real_and_sum_to_total() {
        let jobs = vec![
            job(1, STATUS_DOWNLOADING),
            job(2, STATUS_DOWNLOADING),
            job(3, STATUS_QUEUED),
            job(4, STATUS_DONE),
            job(5, STATUS_DONE),
            job(6, STATUS_FAILED),
            job(7, STATUS_CANCELED),
        ];
        let view = build_queue(&jobs, |_| JobMeta::default());
        assert_eq!(
            view.counts,
            HeaderCounts {
                active: 2,
                queued: 1,
                completed: 2,
                failed: 2,
            }
        );
        assert_eq!(view.total(), 7);
        assert_eq!(view.counts.active + view.counts.queued + view.counts.completed + view.counts.failed, 7);
    }

    #[test]
    fn sections_preserve_insertion_order() {
        let jobs = vec![
            job(1, STATUS_DOWNLOADING),
            job(2, STATUS_QUEUED),
            job(3, STATUS_DOWNLOADING),
            job(4, STATUS_DONE),
        ];
        let view = build_queue(&jobs, |_| JobMeta::default());
        let active_ids: Vec<u64> = view.active.iter().map(|c| c.id).collect();
        assert_eq!(active_ids, vec![1, 3]);
        assert!(view.queued[0].queued_note.is_some());
    }

    #[test]
    fn empty_queue_is_empty() {
        let view = build_queue(&[], |_| JobMeta::default());
        assert!(view.is_empty());
        assert_eq!(view.total(), 0);
    }

    #[test]
    fn sections_partition_every_card_once() {
        let jobs = vec![
            job(1, STATUS_DOWNLOADING),
            job(2, STATUS_QUEUED),
            job(3, STATUS_DONE),
            job(4, STATUS_FAILED),
        ];
        let view = build_queue(&jobs, |_| JobMeta::default());
        let seen: Vec<(Section, usize)> = view
            .sections()
            .iter()
            .map(|(s, cards)| (*s, cards.len()))
            .collect();
        assert_eq!(
            seen,
            vec![
                (Section::Active, 1),
                (Section::Queued, 1),
                (Section::Completed, 1),
                (Section::Failed, 1),
            ]
        );
        let total: usize = view.sections().iter().map(|(_, c)| c.len()).sum();
        assert_eq!(total, 4);
    }

    // ---- formatting ----------------------------------------------------

    #[test]
    fn format_percent_rounds_and_clamps() {
        assert_eq!(format_percent(78.0), "78%");
        assert_eq!(format_percent(77.6), "78%");
        assert_eq!(format_percent(-5.0), "0%");
        assert_eq!(format_percent(150.0), "100%");
        assert_eq!(format_percent(f64::NAN), "0%");
    }

    #[test]
    fn parse_speed_handles_every_unit_and_unknown() {
        assert_eq!(parse_speed_mib("12.4MiB/s"), Some(12.4));
        assert_eq!(parse_speed_mib("1.5MiB/s"), Some(1.5));
        assert!(matches!(parse_speed_mib("512KiB/s"), Some(v) if (v - 0.5).abs() < 1e-9));
        assert_eq!(parse_speed_mib("2GiB/s"), Some(2048.0));
        assert_eq!(parse_speed_mib(""), None);
        assert_eq!(parse_speed_mib("Unknown"), None);
        assert_eq!(parse_speed_mib("12.4"), None);
    }

    #[test]
    fn format_speed_mbps_is_si_megabit() {
        assert_eq!(format_speed_mbps(1.0), "8.4 Mbps");
        // 12.4 Mbps is ~1.478 MiB/s.
        assert_eq!(format_speed_mbps(12.4 / MIB_TO_MBIT), "12.4 Mbps");
        assert_eq!(format_speed_mbps(-1.0), "0.0 Mbps");
    }

    #[test]
    fn format_eta_parses_mmss_and_hhmmss() {
        assert_eq!(format_eta_human("04:12").as_deref(), Some("4m"));
        assert_eq!(format_eta_human("01:30:00").as_deref(), Some("1h 30m"));
        assert_eq!(format_eta_human("00:12").as_deref(), Some("12s"));
        assert_eq!(format_eta_human(""), None);
        assert_eq!(format_eta_human("Unknown"), None);
        assert_eq!(format_eta_human("NA"), None);
        assert_eq!(format_eta_human("nonsense"), None);
    }

    #[test]
    fn format_duration_edges() {
        assert_eq!(format_duration(0), "0s");
        assert_eq!(format_duration(59), "59s");
        assert_eq!(format_duration(60), "1m");
        assert_eq!(format_duration(3600), "1h");
        assert_eq!(format_duration(5400), "1h 30m");
    }

    // ---- status line ---------------------------------------------------

    #[test]
    fn active_status_line_composes_percent_speed_eta() {
        let mut j = job(1, STATUS_DOWNLOADING);
        j.progress_percent = 78.0;
        j.speed = "12.4MiB/s".into();
        j.eta = "04:12".into();
        let card = JobCard::build(&j, &JobMeta::default());
        // 12.4 MiB/s → 104.0 Mbps.
        assert_eq!(card.status_line, "78% · 104.0 Mbps · 4m left");
    }

    #[test]
    fn active_status_line_omits_unknown_parts() {
        let mut j = job(1, STATUS_DOWNLOADING);
        j.progress_percent = 42.0;
        let card = JobCard::build(&j, &JobMeta::default());
        assert_eq!(card.status_line, "42%");
        assert!(card.speed_label.is_none());
        assert!(card.speed_mib_s.is_none());
        assert!(card.eta_label.is_none());
    }

    #[test]
    fn completed_row_has_no_fake_duration_unless_supplied() {
        let plain = JobCard::build(&job(1, STATUS_DONE), &JobMeta::default());
        assert_eq!(plain.status_line, "Completed");
        assert!(plain.duration_label.is_none());

        let with_dur = JobCard::build(
            &job(2, STATUS_DONE),
            &JobMeta {
                chosen: Some(cand(SourceKind::Cinejoy, "polaris")),
                duration_label: Some("1h 12m".into()),
                ..Default::default()
            },
        );
        assert_eq!(with_dur.status_line, "Completed · 1h 12m");
        assert_eq!(with_dur.source_pill, "AUTO → CINEJOY · POLARIS");
    }

    #[test]
    fn failed_row_shows_reason() {
        let mut j = job(1, STATUS_FAILED);
        j.error = Some("HTTP Error 429: Too Many Requests".into());
        let card = JobCard::build(&j, &JobMeta::default());
        assert_eq!(card.state, JobState::Failed);
        assert_eq!(card.status_line, "HTTP Error 429: Too Many Requests");
        assert_eq!(card.error.as_deref(), Some("HTTP Error 429: Too Many Requests"));
    }

    #[test]
    fn canceled_row_is_not_a_failure_message() {
        let card = JobCard::build(&job(1, STATUS_CANCELED), &JobMeta::default());
        assert_eq!(card.state, JobState::Canceled);
        assert_eq!(card.status_line, "Canceled");
        assert_eq!(card.section(), Section::Failed);
    }

    #[test]
    fn poster_key_passes_through_from_meta() {
        let card = JobCard::build(
            &job(1, STATUS_DOWNLOADING),
            &JobMeta {
                poster_key: Some("tmdb-157336".into()),
                ..Default::default()
            },
        );
        assert_eq!(card.poster_key.as_deref(), Some("tmdb-157336"));
    }

    // ---- download action / helpers ------------------------------------

    #[test]
    fn download_action_queues_only_direct_urls() {
        assert_eq!(download_action(Some("https://cdn/x.m3u8")), DownloadAction::Queue);
        assert_eq!(download_action(Some("http://cdn/x.mp4")), DownloadAction::Queue);
        assert_eq!(download_action(Some("tt0111161")), DownloadAction::NeedsResolver);
        assert_eq!(download_action(Some("")), DownloadAction::NeedsResolver);
        assert_eq!(download_action(None), DownloadAction::NeedsResolver);
    }

    #[test]
    fn counts_line_lists_all_four_buckets() {
        let c = HeaderCounts { active: 2, queued: 1, completed: 14, failed: 0 };
        assert_eq!(counts_line(&c), "2 active · 1 queued · 14 completed · 0 failed");
    }

    #[test]
    fn quality_options_pin_to_core_tokens() {
        // The row must offer exactly the tokens `downloads::normalize_quality`
        // accepts, or Start would enqueue an invalid quality.
        let core: Vec<&str> = galahub_core::downloads::QUALITIES.to_vec();
        let ours: Vec<&str> = QUALITY_OPTIONS.iter().map(|(t, _)| *t).collect();
        assert_eq!(ours, core);
    }

    #[test]
    fn quality_index_cycles_and_clamps() {
        assert_eq!(next_quality_index(0), 1);
        assert_eq!(next_quality_index(QUALITY_OPTIONS.len() - 1), 0);
        assert_eq!(quality_token(0), "best");
        assert_eq!(quality_token(2), "720p");
        assert_eq!(quality_label(4), "Audio only (m4a)");
        // Out-of-range clamps to the last option rather than panicking.
        assert_eq!(quality_token(99), "audio");
    }

    #[test]
    fn download_url_validation_accepts_only_http_and_trims() {
        assert!(is_acceptable_download_url("https://cdn/x.m3u8"));
        assert!(is_acceptable_download_url("http://example.test/a.mp4"));
        assert!(is_acceptable_download_url("  https://x/y  "));
        assert!(!is_acceptable_download_url(""));
        assert!(!is_acceptable_download_url("   "));
        assert!(!is_acceptable_download_url("ftp://x/y"));
        assert!(!is_acceptable_download_url("file:///c:/a.mkv"));
        assert!(!is_acceptable_download_url("example.com/x"));
        assert!(!is_acceptable_download_url("tt0111161"));
    }

    #[test]
    fn finished_ticks_renders_tick_list() {
        assert_eq!(finished_ticks(&[]), "");
        assert_eq!(finished_ticks(&[1, 2, 3]), "✓1 ✓2 ✓3");
    }

    #[test]
    fn build_derives_failover_note_from_raw_switch() {
        let meta = JobMeta {
            switch: Some((SourceKind::Cinejoy, SwitchReason::RateLimited)),
            ..Default::default()
        };
        let card = JobCard::build(&job(1, STATUS_DOWNLOADING), &meta);
        assert_eq!(card.failover_note.as_deref(), Some("switched from Cinejoy · 429"));
    }

    #[test]
    fn precomputed_failover_note_wins_over_raw_switch() {
        let meta = JobMeta {
            failover_note: Some("switched from Movy · stalled".into()),
            switch: Some((SourceKind::Cinejoy, SwitchReason::RateLimited)),
            ..Default::default()
        };
        let card = JobCard::build(&job(1, STATUS_DOWNLOADING), &meta);
        assert_eq!(card.failover_note.as_deref(), Some("switched from Movy · stalled"));
    }

    #[test]
    fn build_derives_season_from_raw_plan() {
        let mut plan = SeasonPlan::new(vec![Episode::new(1, 1), Episode::new(1, 2)]);
        plan.start_next().unwrap();
        let meta = JobMeta { season_plan: Some(plan), ..Default::default() };
        let mut j = job(1, STATUS_DOWNLOADING);
        j.progress_percent = 40.0;
        let card = JobCard::build(&j, &meta);
        let sp = card.season.expect("season derived from the raw plan");
        assert_eq!(sp.total, 2);
        assert_eq!(sp.inner_percent, 40.0);
    }
}
