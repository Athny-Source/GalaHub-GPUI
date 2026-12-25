//! `downloads_service` — thin facade owning the real download machinery for the
//! app (W2-C).
//!
//! This is the single object the GPUI shell talks to for downloads. It holds the
//! real [`galahub_core::downloads_runner::DownloadQueue`] plus a
//! [`galahub_core::downloads_glue::ManagerHandle`] (the manager thread that
//! actually spawns yt-dlp), reads its configuration from the live hub.db
//! `settings` table **read-only**, and exposes a small, honest API:
//!
//! * [`DownloadsService::snapshot`] → a [`QueueView`] for the Downloads tab.
//! * [`DownloadsService::enqueue_resolved`] → validate + enqueue one job.
//! * `pause` / `resume` / `cancel` / `retry` / `prioritize` by id.
//! * [`DownloadsService::shutdown`].
//!
//! Nothing is spawned at import time: the caller builds the service lazily via
//! [`DownloadsService::spawn`] (real manager thread) or
//! [`DownloadsService::inert`] (no thread — used for headless/test wiring).
//!
//! ## Paths and settings (verified)
//!
//! * yt-dlp: resolved by [`galahub_core::paths::ytdlp_bin`] — the bundled
//!   `tools/yt-dlp.exe` on Windows, or `yt-dlp` on `PATH` (a repo-local
//!   `tools/yt-dlp` wins first) on Linux/Unix.
//! * Download dir: `%APPDATA%/media-hub/downloads`. The reference Tauri app
//!   (`E:/MediaHub/src-tauri/src/downloads.rs` and `autodl.rs::app_downloads_dir`)
//!   **hardcodes** this dir — there is **no** `settings` key for it — so this
//!   facade uses the same documented default rather than inventing a key.
//! * Fragment/job concurrency: read from the real keys
//!   `downloads.concurrent_fragments` / `downloads.concurrent_jobs` (validated,
//!   else the core defaults).
//!
//! No hub.db writes happen here — the manager writes only through the runner,
//! and settings are read read-only.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use galahub_core::db;
use galahub_core::downloads;
use galahub_core::downloads_glue::{self, ManagerConfig, ManagerHandle};
use galahub_core::downloads_runner::{DownloadJob, DownloadQueue};
use galahub_core::paths;

use crate::downloads_ui::{build_queue, JobMeta, QueueView};

/// The display name of the yt-dlp binary for honest messages: `yt-dlp.exe` on
/// Windows, `yt-dlp` elsewhere. Keeps the Windows wording byte-identical while
/// not lying to a Linux user about a `.exe` that cannot exist.
fn ytdlp_name() -> &'static str {
    if cfg!(windows) {
        "yt-dlp.exe"
    } else {
        "yt-dlp"
    }
}

/// The documented download dir: `<app_data_dir>/downloads` — `%APPDATA%/media-hub/downloads`
/// on Windows, `$XDG_DATA_HOME/media-hub/downloads` (else `~/.local/share/media-hub/downloads`)
/// on Linux/Unix — the same dir the Tauri app writes completed files into.
/// Falls back to `./media-hub/downloads` only when the per-user data dir cannot
/// be resolved.
pub fn default_downloads_dir() -> PathBuf {
    let base = paths::app_data_dir().unwrap_or_else(|| PathBuf::from(".").join("media-hub"));
    base.join("downloads")
}

/// Everything the service needs to run the manager. Built from hub.db settings
/// via [`ServiceConfig::from_db_path`] or supplied directly by tests.
#[derive(Clone, Default)]
pub struct ServiceConfig {
    /// Path to the resolved yt-dlp executable (`yt-dlp.exe` on Windows,
    /// `yt-dlp` on PATH elsewhere).
    pub ytdlp: PathBuf,
    /// Directory completed files land in.
    pub downloads_dir: PathBuf,
    /// Configured fragment concurrency (`yt-dlp -N`).
    pub configured_fragments: u32,
    /// Max concurrent jobs (coerced to at least 1 by the manager).
    pub concurrency: usize,
    /// Extra yt-dlp args per job (SponsorBlock flags); empty when off.
    pub sponsorblock: Vec<String>,
    /// Optional state-change callback the app fans out to the UI. `None` → a
    /// no-op (the manager still runs; the UI just isn't pushed to).
    pub on_change: Option<Arc<dyn Fn(&DownloadJob) + Send + Sync>>,
}

impl ServiceConfig {
    /// Read the live configuration from hub.db **read-only**. A missing key, an
    /// invalid value or a missing `settings` table all fall back to the core
    /// defaults (never an error). A missing/unreadable db file is an honest
    /// `Err`.
    pub fn from_db_path(path: &Path) -> Result<ServiceConfig, String> {
        let conn = db::open_read_only(path).map_err(|e| e.to_string())?;

        // Closure keeps the concrete Connection type out of this module's API
        // (the app crate does not depend on rusqlite directly).
        let read_u32 = |key: &str| {
            db::settings_get(&conn, key)
                .ok()
                .flatten()
                .and_then(|s| s.trim().parse::<u32>().ok())
        };

        let configured_fragments = read_u32(downloads::SETTING_CONCURRENT_FRAGMENTS)
            .and_then(|n| downloads::validate_concurrent_fragments(n).ok())
            .unwrap_or(downloads::DEFAULT_CONCURRENT_FRAGMENTS);

        let concurrency = read_u32(downloads::SETTING_CONCURRENT_JOBS)
            .and_then(|n| downloads::validate_concurrent_jobs(n).ok())
            .unwrap_or(downloads::DEFAULT_CONCURRENT_JOBS) as usize;

        let sponsorblock = downloads_glue::sponsorblock_flags_for(&conn);

        Ok(ServiceConfig {
            ytdlp: paths::ytdlp_bin(),
            downloads_dir: default_downloads_dir(),
            configured_fragments,
            concurrency,
            sponsorblock,
            on_change: None,
        })
    }
}

/// One job handed to [`DownloadsService::enqueue_resolved`]: the yt-dlp input
/// plus the arbitration-derived [`JobMeta`] to display on its card.
#[derive(Debug, Clone, Default)]
pub struct ResolvedJob {
    pub url: String,
    pub title: Option<String>,
    pub quality: Option<String>,
    pub referer: Option<String>,
    pub meta: JobMeta,
}

impl ResolvedJob {
    /// The simplest job: just a URL (title/quality/source resolved later).
    pub fn url(url: impl Into<String>) -> ResolvedJob {
        ResolvedJob {
            url: url.into(),
            ..Default::default()
        }
    }
}

/// The app-facing download facade. Owns the queue, the manager thread and the
/// per-job display metadata.
pub struct DownloadsService {
    queue: Arc<DownloadQueue>,
    manager: Option<ManagerHandle>,
    metas: Arc<RwLock<HashMap<u64, JobMeta>>>,
    config: ServiceConfig,
}

impl DownloadsService {
    /// Spawn a fully-wired service: construct the queue and start the manager
    /// thread. Returns an honest `Err` (no thread, no queue) when `yt-dlp.exe`
    /// is missing — the caller must not fake a download.
    pub fn spawn(config: ServiceConfig) -> Result<DownloadsService, String> {
        if !config.ytdlp.is_file() {
            return Err(format!(
                "{} not found at {} — downloads cannot start",
                ytdlp_name(),
                config.ytdlp.display()
            ));
        }
        let queue = Arc::new(DownloadQueue::new());
        let manager = downloads_glue::spawn_manager(queue.clone(), build_manager_config(&config));
        Ok(DownloadsService {
            queue,
            manager: Some(manager),
            metas: Arc::new(RwLock::new(HashMap::new())),
            config,
        })
    }

    /// Construct the service **without** a manager thread (headless/test
    /// wiring). Enqueuing still works and shows up in [`Self::snapshot`], but
    /// nothing runs until the caller wires a manager. The app itself always
    /// uses [`Self::spawn`]; this is kept for tests and headless callers.
    #[allow(dead_code)]
    pub fn inert(config: ServiceConfig) -> DownloadsService {
        DownloadsService {
            queue: Arc::new(DownloadQueue::new()),
            manager: None,
            metas: Arc::new(RwLock::new(HashMap::new())),
            config,
        }
    }

    pub fn ytdlp(&self) -> &Path {
        &self.config.ytdlp
    }

    pub fn downloads_dir(&self) -> &Path {
        &self.config.downloads_dir
    }

    pub fn configured_fragments(&self) -> u32 {
        self.config.configured_fragments
    }

    pub fn concurrency(&self) -> usize {
        self.config.concurrency
    }

    /// The underlying queue (read-only use: `jobs`, `job`). Kept public so the
    /// shell can read a single job without a full snapshot.
    pub fn queue(&self) -> &Arc<DownloadQueue> {
        &self.queue
    }

    /// Build the Downloads-tab model from the live queue, attaching each job's
    /// arbitration metadata (or an empty default when none is known).
    pub fn snapshot(&self) -> QueueView {
        let metas = self.metas.read().unwrap_or_else(|e| e.into_inner());
        build_queue(&self.queue.jobs(), |j| {
            metas.get(&j.id).cloned().unwrap_or_default()
        })
    }

    /// Validate + enqueue one resolved job and wake the manager. Returns the new
    /// job id. Errors honestly (and enqueues nothing) when yt-dlp is missing or
    /// the input is not a valid yt-dlp positional.
    pub fn enqueue_resolved(&self, job: ResolvedJob) -> Result<u64, String> {
        if !self.config.ytdlp.is_file() {
            return Err(format!(
                "{} not found at {} — nothing was queued",
                ytdlp_name(),
                self.config.ytdlp.display()
            ));
        }
        downloads::validate_ytdlp_input(&job.url)?;
        let id = self.queue.enqueue(
            &job.url,
            job.referer.as_deref(),
            job.title.as_deref(),
            job.quality.as_deref(),
        )?;
        self.metas
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, job.meta);
        if let Some(m) = &self.manager {
            m.notify(id);
        }
        Ok(id)
    }

    /// Pause a queued/in-flight job (kill-and-resume).
    pub fn pause(&self, id: u64) {
        self.queue.pause(id);
    }

    /// Resume a paused job; returns false for a non-paused/unknown id.
    pub fn resume(&self, id: u64) -> bool {
        let resumed = self.queue.resume(id);
        if resumed {
            if let Some(m) = &self.manager {
                m.notify(id);
            }
        }
        resumed
    }

    /// Cancel a queued/paused/in-flight job.
    pub fn cancel(&self, id: u64) {
        self.queue.cancel(id);
    }

    /// Re-queue a failed/canceled job in place; false otherwise.
    pub fn retry(&self, id: u64) -> bool {
        let retried = self.queue.retry(id);
        if retried {
            if let Some(m) = &self.manager {
                m.notify(id);
            }
        }
        retried
    }

    /// Move a still-queued job to the front; false otherwise.
    pub fn prioritize(&self, id: u64) -> bool {
        self.queue.prioritize(id)
    }

    /// Global pause-all gate.
    pub fn set_paused_all(&self, paused: bool) {
        self.queue.set_paused_all(paused);
    }

    pub fn paused_all(&self) -> bool {
        self.queue.paused_all()
    }

    /// The exact yt-dlp argv this service would build for a job **right now**,
    /// including the per-job fragment budget computed for the queue's current
    /// in-flight count — so it matches what a job enqueued at this moment would
    /// actually run (A2-06). Uses the same [`job_argv`] builder as
    /// [`Self::preview_args_for`] (single source of truth). Per-job args that
    /// depend on a specific job (referer/user-agent/input) are not shown here;
    /// see [`Self::preview_args_for`].
    pub fn preview_args(&self, quality: Option<&str>) -> Result<Vec<String>, String> {
        self.preview_args_for(quality, None, None)
    }

    /// The exact per-attempt argv for a job with a known referer/input, matching
    /// the runner's assembly (`downloads_runner`): core `build_download_args`
    /// (format selector + `--concurrent-fragments N` + output template + completion
    /// markers), then SponsorBlock extra args, then the per-job `--referer` /
    /// `--user-agent`, then `--`, then the positional input.
    ///
    /// The fragment count uses [`downloads::fragments_for_job`] with the queue's
    /// current in-flight count, so the preview reflects the runner's per-job
    /// fragment reduction rather than the raw configured value (A2-06). `quality`
    /// is validated (an unknown token is an honest error, never a silent
    /// downgrade).
    pub fn preview_args_for(
        &self,
        quality: Option<&str>,
        referer: Option<&str>,
        input: Option<&str>,
    ) -> Result<Vec<String>, String> {
        job_argv(
            quality,
            self.config.configured_fragments,
            self.queue.in_flight(),
            &self.config.sponsorblock,
            &self.config.downloads_dir,
            referer,
            input,
        )
    }

    /// Stop the manager thread (no-op for an [`Self::inert`] service) and wait
    /// for it. Idempotent.
    pub fn shutdown(&mut self) {
        if let Some(m) = self.manager.take() {
            m.stop();
        }
    }
}

/// Build the exact per-attempt yt-dlp argv for one job, mirroring the runner's
/// assembly in `downloads_runner::DownloadQueue::run_job_ctx` (single source of
/// truth, so the Settings "exact argv" preview cannot drift from what actually
/// runs — A2-06):
///
/// 1. the core [`downloads::build_download_args`] (format selector,
///    `--concurrent-fragments`, output template, completion markers),
/// 2. the SponsorBlock extra args,
/// 3. the per-job `--referer` / `--user-agent` (only when `referer` is given),
/// 4. `--`, then the positional input (only when `input` is given).
///
/// `configured_fragments` + `in_flight` are passed through
/// [`downloads::fragments_for_job`] so the `--concurrent-fragments` value is the
/// per-job budget the runner would compute, not the raw configured number.
/// Free + pure so the per-job reduction is unit-testable without a live queue.
pub fn job_argv(
    quality: Option<&str>,
    configured_fragments: u32,
    in_flight: usize,
    sponsorblock: &[String],
    downloads_dir: &Path,
    referer: Option<&str>,
    input: Option<&str>,
) -> Result<Vec<String>, String> {
    let q = downloads::normalize_quality(quality)?;
    let (selector, audio_only) = downloads::format_selector(&q);
    let frags = downloads::fragments_for_job(configured_fragments, in_flight);
    let dir = downloads_dir.to_string_lossy().replace('\\', "/");
    let template = format!("{dir}/%(title).180s.%(ext)s");
    // Mirror the runner: `--enable-file-urls` only for genuinely local inputs.
    let mut args = match input {
        Some(i) => {
            downloads::build_download_args_for_input(i, audio_only, &selector, frags, &template)
        }
        None => downloads::build_download_args(audio_only, &selector, frags, &template),
    };
    args.extend(sponsorblock.iter().cloned());
    if let Some(r) = referer {
        args.push("--referer".into());
        args.push(r.to_string());
        args.push("--user-agent".into());
        args.push(galahub_core::downloads_runner::BROWSER_UA.to_string());
    }
    if let Some(input) = input {
        args.push("--".into());
        args.push(input.to_string());
    }
    Ok(args)
}

fn build_manager_config(config: &ServiceConfig) -> ManagerConfig {
    let concurrency = config.concurrency.max(1);
    let sponsorblock = config.sponsorblock.clone();
    let on_change: Arc<dyn Fn(&DownloadJob) + Send + Sync> = config
        .on_change
        .clone()
        .unwrap_or_else(|| Arc::new(|_: &DownloadJob| {}));
    ManagerConfig::new(
        config.ytdlp.clone(),
        config.downloads_dir.clone(),
        config.configured_fragments,
        move || concurrency,
        move || sponsorblock.clone(),
        on_change,
    )
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use galahub_core::arbitration::{Candidate, Quality, SourceKind};
    use galahub_core::writes::{settings_set, WriteGate};

    fn tmp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "galahub-svc-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn fake_ytdlp(dir: &Path) -> PathBuf {
        let p = dir.join(ytdlp_name());
        std::fs::write(&p, b"").unwrap();
        p
    }

    fn cfg(dir: &Path) -> ServiceConfig {
        ServiceConfig {
            ytdlp: fake_ytdlp(dir),
            downloads_dir: dir.join("downloads"),
            configured_fragments: 8,
            concurrency: 2,
            sponsorblock: vec![],
            on_change: None,
        }
    }

    fn cand() -> Candidate {
        Candidate {
            source: SourceKind::Cinejoy,
            lane: "polaris".into(),
            quality: Quality::Hd1080,
            url: "https://cdn/x".into(),
            size_hint: None,
        }
    }

    #[test]
    fn default_downloads_dir_is_under_media_hub() {
        let d = default_downloads_dir();
        assert!(d.ends_with(Path::new("media-hub/downloads")), "{}", d.display());
    }

    #[test]
    fn from_db_path_missing_file_is_an_honest_error() {
        let dir = tmp("missing");
        let err = match ServiceConfig::from_db_path(&dir.join("nope.db")) {
            Ok(_) => panic!("expected an error for a missing db"),
            Err(e) => e,
        };
        assert!(err.contains("does not exist"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn from_db_path_reads_real_settings() {
        let dir = tmp("settings");
        let db = dir.join("hub.db");
        std::fs::write(&db, b"").unwrap(); // empty file → valid new sqlite db
        // Seed the real keys through the write gate (creates the settings table).
        settings_set(&db, WriteGate::Allowed, downloads::SETTING_CONCURRENT_FRAGMENTS, "4", 0)
            .unwrap();
        settings_set(&db, WriteGate::Allowed, downloads::SETTING_CONCURRENT_JOBS, "3", 0).unwrap();

        let cfg = ServiceConfig::from_db_path(&db).unwrap();
        assert_eq!(cfg.configured_fragments, 4);
        assert_eq!(cfg.concurrency, 3);
        assert!(cfg.ytdlp.ends_with(ytdlp_name()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn from_db_path_defaults_when_keys_absent() {
        let dir = tmp("defaults");
        let db = dir.join("hub.db");
        std::fs::write(&db, b"").unwrap();
        // Create the settings table with no download keys.
        settings_set(&db, WriteGate::Allowed, "ui_theme", "ember", 0).unwrap();

        let cfg = ServiceConfig::from_db_path(&db).unwrap();
        assert_eq!(cfg.configured_fragments, downloads::DEFAULT_CONCURRENT_FRAGMENTS);
        assert_eq!(cfg.concurrency, downloads::DEFAULT_CONCURRENT_JOBS as usize);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn spawn_errors_honestly_when_ytdlp_missing() {
        let dir = tmp("noytdlp");
        let mut config = cfg(&dir);
        config.ytdlp = dir.join("does-not-exist.exe");
        let err = match DownloadsService::spawn(config) {
            Ok(_) => panic!("expected spawn to fail without yt-dlp"),
            Err(e) => e,
        };
        assert!(err.contains(&format!("{} not found", ytdlp_name())), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enqueue_resolved_errors_when_ytdlp_missing_and_queues_nothing() {
        let dir = tmp("enq_missing");
        let mut config = cfg(&dir);
        config.ytdlp = dir.join("missing.exe");
        let svc = DownloadsService::inert(config);
        let err = svc.enqueue_resolved(ResolvedJob::url("https://cdn/x")).unwrap_err();
        assert!(err.contains("nothing was queued"), "{err}");
        assert!(svc.snapshot().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enqueue_resolved_rejects_option_like_input() {
        let dir = tmp("enq_bad");
        let svc = DownloadsService::inert(cfg(&dir));
        let err = svc
            .enqueue_resolved(ResolvedJob::url("--exec=calc"))
            .unwrap_err();
        assert!(err.contains("starts with a dash"), "{err}");
        assert!(svc.snapshot().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enqueue_resolved_shows_a_queued_card_in_snapshot() {
        let dir = tmp("enq_ok");
        let svc = DownloadsService::inert(cfg(&dir));
        let mut job = ResolvedJob::url("https://cdn/x.m3u8");
        job.title = Some("DUNE (2021)".into());
        job.meta.chosen = Some(cand());
        job.meta.ranked = vec![cand()];
        let id = svc.enqueue_resolved(job).unwrap();
        assert_eq!(id, 1);

        let view = svc.snapshot();
        assert_eq!(view.counts.queued, 1);
        assert_eq!(view.queued[0].id, 1);
        assert_eq!(view.queued[0].title, "DUNE (2021)");
        assert_eq!(view.queued[0].source_pill, "QUEUED · waiting for a free lane");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pause_resume_retry_cancel_prioritize_by_id() {
        let dir = tmp("ops");
        let mut svc = DownloadsService::inert(cfg(&dir));
        let a = svc.enqueue_resolved(ResolvedJob::url("https://cdn/a")).unwrap();
        let b = svc.enqueue_resolved(ResolvedJob::url("https://cdn/b")).unwrap();

        // prioritize a still-queued job
        assert!(svc.prioritize(a));
        // pause/resume round-trips through the queue state
        svc.pause(a);
        assert_eq!(svc.queue().job(a).unwrap().status, "paused");
        assert!(svc.resume(a));
        assert_eq!(svc.queue().job(a).unwrap().status, "queued");
        // cancel then retry b
        svc.cancel(b);
        assert_eq!(svc.queue().job(b).unwrap().status, "canceled");
        assert!(svc.retry(b));
        assert_eq!(svc.queue().job(b).unwrap().status, "queued");

        svc.set_paused_all(true);
        assert!(svc.paused_all());
        svc.shutdown(); // inert → no-op, must not panic
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn accessors_expose_the_resolved_config() {
        let dir = tmp("accessors");
        let svc = DownloadsService::inert(cfg(&dir));
        assert!(svc.ytdlp().ends_with(ytdlp_name()));
        assert!(svc.downloads_dir().ends_with("downloads"));
        assert_eq!(svc.configured_fragments(), 8);
        assert_eq!(svc.concurrency(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn preview_args_uses_core_builders() {
        let dir = tmp("preview");
        let svc = DownloadsService::inert(cfg(&dir));
        let args = svc.preview_args(Some("1080p")).unwrap();
        // Core builder facts: js-runtime, no --limit-rate, an -f selector,
        // the output template, and the __MHFP__ completion marker.
        assert!(args.iter().any(|a| a == "--js-runtimes"));
        assert!(!args.iter().any(|a| a == "--limit-rate" || a == "-r"));
        let fi = args.iter().position(|a| a == "-f").unwrap();
        assert_eq!(args[fi + 1], "bv*[height<=1080]+ba/b[height<=1080]");
        assert!(args.iter().any(|a| a.contains("%(title).180s")));
        assert!(args.iter().any(|a| a.contains("__MHFP__")));

        // Unknown quality is an honest error, not a silent downgrade.
        assert!(svc.preview_args(Some("8k")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn frag_value(args: &[String]) -> u32 {
        let i = args
            .iter()
            .position(|a| a == "--concurrent-fragments")
            .expect("--concurrent-fragments present");
        args[i + 1].parse().expect("frag count is numeric")
    }

    #[test]
    fn preview_args_reflects_per_job_fragment_reduction() {
        let dir = tmp("preview_frags");
        let svc = DownloadsService::inert(cfg(&dir)); // configured_fragments = 8
        // Idle queue: a lone job keeps the full configured budget.
        let args = svc.preview_args(None).unwrap();
        assert_eq!(frag_value(&args), 8);
        // With another job in flight the same builder reduces the budget — proved
        // directly through the shared `job_argv` the service now uses (A2-06).
        let reduced = job_argv(None, 8, 1, &[], &dir.join("downloads"), None, None).unwrap();
        assert_eq!(frag_value(&reduced), downloads::fragments_for_job(8, 1));
        assert!(frag_value(&reduced) < 8, "in-flight jobs reduce the per-job frags");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn preview_args_for_appends_the_runner_job_tail() {
        let dir = tmp("preview_tail");
        let svc = DownloadsService::inert(cfg(&dir));
        let args = svc
            .preview_args_for(Some("720p"), Some("https://nepu.us/"), Some("https://cdn/x.m3u8"))
            .unwrap();
        let r = args.iter().position(|a| a == "--referer").expect("--referer present");
        assert_eq!(args[r + 1], "https://nepu.us/");
        assert_eq!(args[r + 2], "--user-agent");
        assert_eq!(args[r + 3], galahub_core::downloads_runner::BROWSER_UA);
        let d = args.iter().position(|a| a == "--").expect("-- terminator present");
        assert_eq!(args[d + 1], "https://cdn/x.m3u8");
        assert_eq!(d + 1, args.len() - 1, "-- then input is the tail");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
