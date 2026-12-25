//! Downloads runner — the process-spawning half of `E:/MediaHub/src-tauri/src/downloads.rs`.
//!
//! Tauri-free: no `AppHandle`, no events, no notification plugin. The queue state
//! machine owns plain `Mutex`/`Atomic` fields; the UI observes changes through a
//! callback passed to [`DownloadQueue::run_job`].
//!
//! The manager thread loop, notification batching, SponsorBlock flags and the
//! library upsert live in `downloads_glue.rs`; the in-app library upsert is a
//! DB write and stays deferred to the writes milestone (U7).

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::downloads::{
    build_download_args_for_input, check_disk_space, cleanup_temp_manifest,
    format_selector,
    fragments_for_job, last_error_line, label_from_url, looks_rate_limited, materialize_data_url,
    normalize_quality, parse_progress, validate_ytdlp_input, verify_duration, MH_DURATION_MARK,
    MH_FILEPATH_MARK, MIN_FREE_BYTES,
};

#[cfg(windows)]
use std::os::windows::process::CommandExt;
#[cfg(not(windows))]
use std::os::unix::process::CommandExt;

/// CREATE_NO_WINDOW — keep child processes from flashing a console window.
#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Browser UA used when a job needs an explicit `User-Agent` (CDN segments
/// behind a hotlink check). Matches nepu.rs::UA.
pub const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

pub const STATUS_QUEUED: &str = "queued";
pub const STATUS_DOWNLOADING: &str = "downloading";
pub const STATUS_PAUSED: &str = "paused";
pub const STATUS_DONE: &str = "done";
pub const STATUS_FAILED: &str = "failed";
pub const STATUS_CANCELED: &str = "canceled";

/// One download job, serialized for the frontend (same shape as the Tauri app).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DownloadJob {
    pub id: u64,
    pub url: String,
    pub title: String,
    /// queued | downloading | paused | done | failed | canceled
    pub status: String,
    pub progress_percent: f64,
    pub speed: String,
    pub eta: String,
    pub error: Option<String>,
    pub output_path: Option<String>,
    #[serde(default)]
    pub referer: Option<String>,
    #[serde(default = "default_quality")]
    pub quality: String,
}

fn default_quality() -> String {
    "best".to_string()
}

// ---------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------

/// The status a job must have for a retry to act on it, and the status it becomes.
pub fn retry_transition(status: &str) -> Option<&'static str> {
    match status {
        STATUS_FAILED | STATUS_CANCELED => Some(STATUS_QUEUED),
        _ => None,
    }
}

/// Flip a failed/canceled job back to `queued` in place (no duplicate row,
/// url/quality/referer/output_path preserved so `--continue` resumes the `.part`).
pub fn apply_retry(jobs: &mut [DownloadJob], id: u64) -> bool {
    let job = match jobs.iter_mut().find(|j| j.id == id) {
        Some(j) => j,
        None => return false,
    };
    match retry_transition(&job.status) {
        Some(next) => {
            job.status = next.to_string();
            job.error = None;
            job.speed.clear();
            job.eta.clear();
            true
        }
        None => false,
    }
}

/// The single gate every automatic start consults: park when the global
/// pause-all is on unless this id was explicitly resumed.
pub fn should_park_autostart(paused_all: bool, explicit_resume: bool) -> bool {
    paused_all && !explicit_resume
}

/// `(program, args)` to hand a file to its OS default handler without a shell.
pub fn open_file_command(path: &str) -> (String, Vec<String>) {
    #[cfg(windows)]
    {
        ("explorer".to_string(), vec![path.to_string()])
    }
    #[cfg(not(windows))]
    {
        ("xdg-open".to_string(), vec![path.to_string()])
    }
}

/// argv for a forced process-tree kill on Windows (`taskkill /PID <pid> /T /F`).
#[cfg(windows)]
pub fn taskkill_args(pid: u32) -> Vec<String> {
    vec![
        "/PID".to_string(),
        pid.to_string(),
        "/T".to_string(),
        "/F".to_string(),
    ]
}

/// argv for a forced process-group kill on Unix (`kill -KILL -<pgid>`).
///
/// The negative pid targets the whole process group. `run_attempt` spawns
/// yt-dlp as its own group leader (`process_group(0)`), so this also takes down
/// yt-dlp's children (ffmpeg, fragment workers) — the Unix equivalent of
/// Windows' `taskkill /T /F`.
#[cfg(not(windows))]
pub fn kill_tree_args(pid: u32) -> Vec<String> {
    vec!["-KILL".to_string(), format!("-{pid}")]
}

/// Force-kill a process tree by pid. Never panics.
///
/// * Windows: `taskkill /PID <pid> /T /F`.
/// * Unix: `kill -KILL -<pgid>` against the child's own process group (see
///   [`kill_tree_args`]). A stale/non-leader pid is a harmless no-op (the
///   `kill` call simply reports "no such process group").
pub fn taskkill_tree(pid: u32) {
    #[cfg(windows)]
    {
        let mut cmd = Command::new("taskkill");
        cmd.args(taskkill_args(pid))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd.creation_flags(CREATE_NO_WINDOW);
        match cmd.status() {
            Ok(s) => {
                if !s.success() {
                    eprintln!("taskkill pid {pid} exited {s:?}");
                }
            }
            Err(e) => eprintln!("taskkill pid {pid} failed to spawn: {e}"),
        }
    }
    #[cfg(not(windows))]
    {
        let mut cmd = Command::new("kill");
        cmd.args(kill_tree_args(pid))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        match cmd.status() {
            Ok(s) => {
                if !s.success() {
                    eprintln!("kill pgid {pid} exited {s:?}");
                }
            }
            Err(e) => eprintln!("kill pgid {pid} failed to spawn: {e}"),
        }
    }
}

/// Pure classifier for one yt-dlp stdout line.
#[derive(Debug, Clone, PartialEq)]
pub enum OutputEvent {
    /// `__MHFP__<path>` — real post-move file path.
    FinalPath(String),
    /// `__MHDUR__<secs>` — expected duration (`None` for `NA`).
    ExpectedDuration(Option<f64>),
    /// `[download] Destination: <path>`.
    Destination(String),
    /// `[Merger] … into <path>` / `[FixupM3u8] … of <path>` / already-downloaded
    /// final file (non-`.part`).
    FinalFromLine(String),
    /// `[download] 14.2% of … at … ETA …`.
    Progress {
        pct: f64,
        speed: Option<String>,
        eta: Option<String>,
    },
    Ignore,
}

pub fn parse_output_line(line: &str) -> OutputEvent {
    if let Some(p) = line.strip_prefix(MH_FILEPATH_MARK) {
        return OutputEvent::FinalPath(p.trim().to_string());
    }
    if let Some(p) = line.strip_prefix(MH_DURATION_MARK) {
        return OutputEvent::ExpectedDuration(p.trim().parse::<f64>().ok());
    }
    if let Some(p) = line.strip_prefix("[download] Destination: ") {
        return OutputEvent::Destination(p.trim().to_string());
    }
    if let Some(rest) = line.strip_prefix("[Merger] Merging formats into ") {
        return OutputEvent::FinalFromLine(rest.trim().trim_matches('"').to_string());
    }
    if let Some(rest) = line.strip_prefix("[FixupM3u8] Fixing MPEG-TS in MP4 container of ") {
        return OutputEvent::FinalFromLine(rest.trim().trim_matches('"').to_string());
    }
    if let Some(p) = line.strip_prefix("[download] ") {
        let p = p.trim();
        if let Some(path) = p.strip_suffix(" has already been downloaded") {
            let path = path.trim();
            // Resumed concurrent-fragment runs emit this per FRAGMENT
            // ("...mp4.part-Frag30 ..."); those temp files are deleted at the end.
            if path.contains(".part") {
                return OutputEvent::Ignore;
            }
            return OutputEvent::FinalFromLine(path.to_string());
        }
        if let Some((pct, speed, eta)) = parse_progress(p) {
            return OutputEvent::Progress { pct, speed, eta };
        }
    }
    OutputEvent::Ignore
}

/// How one yt-dlp attempt ended.
#[derive(Debug, Clone, PartialEq)]
pub enum AttemptResult {
    /// yt-dlp exited 0 and the output file exists on disk.
    Done(String),
    /// Failed; `rate_limited` is true when the failure looks like HTTP 429.
    Failed { error: String, rate_limited: bool },
    /// Child deliberately killed for a pause.
    Paused,
    /// Child deliberately killed for a cancel.
    Canceled,
}

// ---------------------------------------------------------------------------
// Scheduler (slot bookkeeping)
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
pub struct Scheduler {
    active: HashSet<u64>,
    pending: VecDeque<u64>,
}

impl Scheduler {
    pub fn enqueue(&mut self, id: u64) {
        self.pending.push_back(id);
    }

    /// Mark a job finished (any outcome) so its slot is freed.
    pub fn complete(&mut self, id: u64) {
        self.active.remove(&id);
    }

    pub fn in_flight(&self) -> usize {
        self.active.len()
    }

    /// Move a still-pending id to the front; no-op when running/unknown.
    pub fn promote(&mut self, id: u64) {
        if let Some(pos) = self.pending.iter().position(|&x| x == id) {
            self.pending.remove(pos);
            self.pending.push_front(id);
        }
    }

    /// Pop up to `limit - in_flight` ids from the FIFO head and mark them active.
    pub fn take_runnable(&mut self, limit: usize) -> Vec<u64> {
        let limit = limit.max(1);
        let free = limit.saturating_sub(self.active.len());
        let mut out = Vec::new();
        for _ in 0..free {
            match self.pending.pop_front() {
                Some(id) => {
                    self.active.insert(id);
                    out.push(id);
                }
                None => break,
            }
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Cancellation / pause control for one in-flight child
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
pub struct JobControl {
    pid: AtomicU32,
    canceled: AtomicBool,
    paused: AtomicBool,
}

impl JobControl {
    pub fn new() -> Self {
        Self::default()
    }

    /// Request cancel and kill the child tree if it has a pid yet.
    pub fn cancel(&self) {
        self.canceled.store(true, Ordering::SeqCst);
        let p = self.pid.load(Ordering::SeqCst);
        if p != 0 {
            taskkill_tree(p);
        }
    }

    /// Request pause (kill-and-resume) and kill the child tree if it has a pid.
    pub fn pause(&self) {
        self.paused.store(true, Ordering::SeqCst);
        let p = self.pid.load(Ordering::SeqCst);
        if p != 0 {
            taskkill_tree(p);
        }
    }

    pub fn is_canceled(&self) -> bool {
        self.canceled.load(Ordering::SeqCst)
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }
}

// ---------------------------------------------------------------------------
// Process execution
// ---------------------------------------------------------------------------

/// Resolve the `ffprobe` executable used to verify a finished file's duration.
///
/// * Unix: a repo-local `tools/ffprobe` if present, else `ffprobe` on `PATH`,
///   else the bare name (the OS resolves it / fails honestly).
/// * Windows: the bundled `tools/ffprobe.exe` (Tauri parity) when present, else
///   `ffprobe` on `PATH`.
///
/// (yt-dlp itself locates `ffmpeg`/`ffprobe` on `PATH` for merging/remuxing; we
/// only shell out to ffprobe here for the truncation check.)
pub fn ffprobe_bin() -> PathBuf {
    #[cfg(windows)]
    {
        let bundled = crate::paths::repo_root().join("tools").join("ffprobe.exe");
        if bundled.is_file() {
            return bundled;
        }
        PathBuf::from("ffprobe")
    }
    #[cfg(not(windows))]
    {
        let local = crate::paths::repo_root().join("tools").join("ffprobe");
        if local.is_file() {
            return local;
        }
        crate::paths::which("ffprobe").unwrap_or_else(|| PathBuf::from("ffprobe"))
    }
}

/// Resolve the `ffmpeg` executable (bundled `tools/ffmpeg.exe` on Windows when
/// present, else `ffmpeg` on `PATH`). Kept for parity with [`ffprobe_bin`] and
/// future `--ffmpeg-location` use; yt-dlp currently finds ffmpeg on `PATH`.
pub fn ffmpeg_bin() -> PathBuf {
    #[cfg(windows)]
    {
        let bundled = crate::paths::repo_root().join("tools").join("ffmpeg.exe");
        if bundled.is_file() {
            return bundled;
        }
        PathBuf::from("ffmpeg")
    }
    #[cfg(not(windows))]
    {
        let local = crate::paths::repo_root().join("tools").join("ffmpeg");
        if local.is_file() {
            return local;
        }
        crate::paths::which("ffmpeg").unwrap_or_else(|| PathBuf::from("ffmpeg"))
    }
}

/// Best-effort media duration (seconds) via ffprobe. `None` = unknown.
pub fn ffprobe_duration(path: &str) -> Option<f64> {
    let program = ffprobe_bin();
    ffprobe_duration_with(program.to_string_lossy().as_ref(), path)
}

/// Same as [`ffprobe_duration`] with an injectable program (tests pass a stub).
pub fn ffprobe_duration_with(program: &str, path: &str) -> Option<f64> {
    let mut cmd = Command::new(program);
    cmd.args([
        "-v",
        "error",
        "-show_entries",
        "format=duration",
        "-of",
        "default=noprint_wrappers=1:nokey=1",
        path,
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout).trim().parse::<f64>().ok()
}

/// Spawn the prepared command (yt-dlp), stream its stdout for progress, and
/// classify the outcome. `cmd` carries its args; stdio is set here. Cancel and
/// pause arrive through `control` (from another thread).
pub fn run_attempt(
    cmd: &mut Command,
    control: &JobControl,
    mut on_progress: impl FnMut(f64, Option<String>, Option<String>),
) -> AttemptResult {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    // Unix: make yt-dlp its own process-group leader so a pause/cancel can take
    // down the whole tree (yt-dlp + its ffmpeg children) with one negative-pid
    // kill — the counterpart of Windows' `taskkill /T`.
    #[cfg(not(windows))]
    cmd.process_group(0);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return AttemptResult::Failed {
                error: format!("spawn yt-dlp: {e}"),
                rate_limited: false,
            }
        }
    };
    control.pid.store(child.id(), Ordering::SeqCst);

    // Re-check a cancel/pause that raced the spawn.
    if control.is_canceled() || control.is_paused() {
        taskkill_tree(child.id());
        let _ = child.wait();
        return if control.is_canceled() {
            AttemptResult::Canceled
        } else {
            AttemptResult::Paused
        };
    }

    let stdout = match child.stdout.take() {
        Some(s) => s,
        None => {
            taskkill_tree(child.id());
            let _ = child.wait();
            return AttemptResult::Failed {
                error: "yt-dlp stdout unavailable".into(),
                rate_limited: false,
            };
        }
    };

    // Drain stderr on its own thread so the pipe never fills and blocks yt-dlp.
    let stderr_join = child.stderr.take().map(|mut se| {
        std::thread::spawn(move || {
            let mut buf = String::new();
            let _ = se.read_to_string(&mut buf);
            buf
        })
    });

    let mut dest: Option<String> = None;
    let mut final_out: Option<String> = None;
    let mut expected_duration: Option<f64> = None;
    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
        match parse_output_line(&line) {
            OutputEvent::FinalPath(p) => final_out = Some(p),
            OutputEvent::ExpectedDuration(d) => expected_duration = d,
            OutputEvent::Destination(p) => dest = Some(p),
            OutputEvent::FinalFromLine(p) => final_out = Some(p),
            OutputEvent::Progress { pct, speed, eta } => on_progress(pct, speed, eta),
            OutputEvent::Ignore => {}
        }
    }

    let stderr_text = stderr_join
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    let exit_ok = child.wait().map(|s| s.success()).unwrap_or(false);

    if control.is_canceled() {
        return AttemptResult::Canceled;
    }
    if control.is_paused() {
        return AttemptResult::Paused;
    }

    // Prefer whichever recorded path exists on disk.
    let out = [final_out.clone(), dest.clone()]
        .into_iter()
        .flatten()
        .find(|p| Path::new(p).exists())
        .or(final_out)
        .or(dest);
    let exists = out
        .as_deref()
        .map(|p| Path::new(p).exists())
        .unwrap_or(false);

    if exit_ok && exists {
        let path = out.unwrap();
        if let Err(msg) = verify_duration(expected_duration, ffprobe_duration(&path)) {
            AttemptResult::Failed {
                error: msg,
                rate_limited: false,
            }
        } else {
            AttemptResult::Done(path)
        }
    } else {
        let error = last_error_line(&stderr_text)
            .unwrap_or_else(|| format!("yt-dlp exited unsuccessfully ({exit_ok})"));
        AttemptResult::Failed {
            error,
            rate_limited: looks_rate_limited(&stderr_text),
        }
    }
}

// ---------------------------------------------------------------------------
// Queue state machine
// ---------------------------------------------------------------------------

/// Thread-safe download queue. One instance lives in the app; the manager
/// thread (or a test) drives jobs through [`DownloadQueue::run_job`].
#[derive(Default)]
pub struct DownloadQueue {
    jobs: Mutex<Vec<DownloadJob>>,
    cancel: Mutex<HashSet<u64>>,
    pause: Mutex<HashSet<u64>>,
    paused_running: Mutex<HashSet<u64>>,
    resume_explicit: Mutex<HashSet<u64>>,
    prioritize: Mutex<HashSet<u64>>,
    paused_all: AtomicBool,
    controls: Mutex<HashMap<u64, Arc<JobControl>>>,
    next_id: AtomicU64,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Everything one runner needs besides the job id. `run_job` keeps the bare
/// signature (no extras, no disk guard); the manager calls `run_job_ctx`.
pub struct RunContext<'a> {
    pub ytdlp: &'a Path,
    pub downloads_dir: &'a Path,
    pub configured_fragments: u32,
    /// Extra yt-dlp args appended before the `--` terminator (SponsorBlock).
    pub extra_args: &'a [String],
    /// Live free bytes on the target volume; `None` skips the disk guard.
    pub free_bytes: Option<u64>,
}

impl DownloadQueue {
    pub fn new() -> Self {
        Self::default()
    }

    /// Enqueue a job. Rejects empty input and invalid quality tokens up front.
    /// A `data:` URL is materialised to a temp `.m3u8` (Windows argv limit).
    pub fn enqueue(
        &self,
        url: &str,
        referer: Option<&str>,
        title: Option<&str>,
        quality: Option<&str>,
    ) -> Result<u64, String> {
        let raw_url = url.trim().to_string();
        if raw_url.is_empty() {
            return Err("empty URL".into());
        }
        let quality = normalize_quality(quality)?;
        let url = materialize_data_url(&raw_url, referer)?;
        let title = title
            .filter(|t| !t.trim().is_empty())
            .map(|t| t.to_string())
            .unwrap_or_else(|| {
                if raw_url.starts_with("data:") {
                    "NEPU stream".to_string()
                } else {
                    label_from_url(&raw_url)
                }
            });
        let park = self.paused_all.load(Ordering::SeqCst);
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let job = DownloadJob {
            id,
            title,
            url,
            status: (if park { STATUS_PAUSED } else { STATUS_QUEUED }).to_string(),
            progress_percent: 0.0,
            speed: String::new(),
            eta: String::new(),
            error: None,
            output_path: None,
            referer: referer.map(|r| r.to_string()),
            quality,
        };
        lock(&self.jobs).push(job);
        if park {
            lock(&self.pause).insert(id);
        }
        Ok(id)
    }

    pub fn jobs(&self) -> Vec<DownloadJob> {
        lock(&self.jobs).clone()
    }

    pub fn job(&self, id: u64) -> Option<DownloadJob> {
        lock(&self.jobs).iter().find(|j| j.id == id).cloned()
    }

    /// Cancel a queued, paused or in-flight job. Kills the child tree and flips
    /// any non-terminal job to `canceled` so a stale flag never lingers.
    pub fn cancel(&self, id: u64) {
        lock(&self.cancel).insert(id);
        let ctl = lock(&self.controls).get(&id).cloned();
        if let Some(c) = ctl {
            c.cancel();
        }
        if let Some(j) = lock(&self.jobs).iter_mut().find(|j| j.id == id) {
            match j.status.as_str() {
                STATUS_QUEUED | STATUS_PAUSED | STATUS_FAILED => {
                    j.status = STATUS_CANCELED.into();
                    j.speed.clear();
                    j.eta.clear();
                }
                _ => {}
            }
        }
        lock(&self.pause).remove(&id);
        lock(&self.resume_explicit).remove(&id);
    }

    /// Pause a queued or in-flight job. Kill-and-resume: the child is killed,
    /// the job marked `paused`; resume re-launches with `--continue`.
    pub fn pause(&self, id: u64) {
        let pausable = lock(&self.jobs)
            .iter()
            .find(|j| j.id == id)
            .map(|j| j.status == STATUS_DOWNLOADING || j.status == STATUS_QUEUED)
            .unwrap_or(false);
        if !pausable {
            return;
        }
        lock(&self.pause).insert(id);
        let ctl = lock(&self.controls).get(&id).cloned();
        if let Some(c) = ctl {
            lock(&self.paused_running).insert(id);
            c.pause();
        }
        if let Some(j) = lock(&self.jobs).iter_mut().find(|j| j.id == id) {
            j.status = STATUS_PAUSED.into();
            j.speed.clear();
            j.eta.clear();
        }
    }

    /// Resume a paused job by re-queuing it (explicit action: honoured even
    /// while the global pause-all is on).
    pub fn resume(&self, id: u64) -> bool {
        let resumed = {
            let mut jobs = lock(&self.jobs);
            match jobs.iter_mut().find(|j| j.id == id) {
                Some(j) if j.status == STATUS_PAUSED => {
                    j.status = STATUS_QUEUED.into();
                    j.error = None;
                    true
                }
                _ => false,
            }
        };
        if resumed {
            lock(&self.pause).remove(&id);
            lock(&self.resume_explicit).insert(id);
            lock(&self.paused_running).remove(&id);
        }
        resumed
    }

    /// Re-queue a failed/canceled job in place (no duplicate row).
    pub fn retry(&self, id: u64) -> bool {
        let retried = apply_retry(&mut lock(&self.jobs), id);
        if retried {
            lock(&self.cancel).remove(&id);
            lock(&self.pause).remove(&id);
            lock(&self.resume_explicit).insert(id);
        }
        retried
    }

    /// Move a still-queued job to the front of the pending queue.
    pub fn prioritize(&self, id: u64) -> bool {
        let queued = lock(&self.jobs)
            .iter()
            .find(|j| j.id == id)
            .map(|j| j.status == STATUS_QUEUED)
            .unwrap_or(false);
        if queued {
            lock(&self.prioritize).insert(id);
        }
        queued
    }

    /// Drain "run next" requests (the manager promotes each in its `Scheduler`).
    pub fn take_prioritized(&self) -> Vec<u64> {
        lock(&self.prioritize).drain().collect()
    }

    pub fn set_paused_all(&self, paused: bool) {
        self.paused_all.store(paused, Ordering::SeqCst);
    }

    pub fn paused_all(&self) -> bool {
        self.paused_all.load(Ordering::SeqCst)
    }

    /// The global pause-all gate for an automatic start. Consumes the explicit
    /// resume flag; when parked the id joins the pause set and the job reads
    /// `paused`. Returns true when the start must be parked.
    pub fn park_gate(&self, id: u64) -> bool {
        let explicit = lock(&self.resume_explicit).remove(&id);
        let paused_all = self.paused_all.load(Ordering::SeqCst);
        if should_park_autostart(paused_all, explicit) {
            lock(&self.pause).insert(id);
            if let Some(j) = lock(&self.jobs).iter_mut().find(|j| j.id == id) {
                j.status = STATUS_PAUSED.into();
                j.speed.clear();
                j.eta.clear();
            }
            return true;
        }
        false
    }

    pub fn in_flight(&self) -> usize {
        lock(&self.controls).len()
    }

    /// Run one job to completion, reporting every state change through
    /// `on_change`. No-op when the id is missing. Never spawns when canceled,
    /// paused or parked while queued.
    pub fn run_job<F: FnMut(&DownloadJob)>(
        &self,
        id: u64,
        ytdlp: &Path,
        downloads_dir: &Path,
        configured_fragments: u32,
        on_change: &mut F,
    ) {
        let ctx = RunContext {
            ytdlp,
            downloads_dir,
            configured_fragments,
            extra_args: &[],
            free_bytes: None,
        };
        self.run_job_ctx(id, &ctx, on_change)
    }

    /// Run one job with the full runner context: disk-space guard, SponsorBlock
    /// extra args, concurrency budget. Used by the manager thread.
    pub fn run_job_ctx<F: FnMut(&DownloadJob)>(
        &self,
        id: u64,
        ctx: &RunContext<'_>,
        on_change: &mut F,
    ) {
        let ytdlp = ctx.ytdlp;
        let downloads_dir = ctx.downloads_dir;
        let configured_fragments = ctx.configured_fragments;
        let (url, referer, quality) = match self.job(id) {
            Some(j) => (j.url, j.referer, j.quality),
            None => return,
        };
        let notify = |cb: &mut F| {
            if let Some(j) = self.job(id) {
                cb(&j);
            }
        };
        let set = |f: &dyn Fn(&mut DownloadJob)| {
            if let Some(j) = lock(&self.jobs).iter_mut().find(|j| j.id == id) {
                f(j);
            }
        };

        // Canceled while queued?
        if lock(&self.cancel).remove(&id) {
            set(&|j| j.status = STATUS_CANCELED.into());
            notify(on_change);
            return;
        }
        // Global pause-all gate.
        if self.park_gate(id) {
            notify(on_change);
            return;
        }
        // Paused while queued?
        if lock(&self.pause).contains(&id) {
            set(&|j| j.status = STATUS_PAUSED.into());
            notify(on_change);
            return;
        }

        // Disk-space guard: refuse to start when the target volume is below the
        // safety floor rather than fill the drive. Fails the job honestly with
        // the clear message the UI shows.
        if let Some(free) = ctx.free_bytes {
            if let Err(msg) = check_disk_space(free, MIN_FREE_BYTES) {
                set(&|j| {
                    j.status = STATUS_FAILED.into();
                    j.error = Some(msg.clone());
                    j.speed.clear();
                    j.eta.clear();
                });
                notify(on_change);
                return;
            }
        }

        let dir = downloads_dir.to_string_lossy().replace('\\', "/");
        let out_template = format!("{dir}/%(title).180s.%(ext)s");
        let (selector, audio_only) = format_selector(&quality);

        let frags_this_job = fragments_for_job(configured_fragments, self.in_flight());
        let mut attempts: Vec<u32> = vec![frags_this_job];
        if frags_this_job != 1 {
            attempts.push(1);
        }

        for frags in attempts {
            // Re-check pause/cancel between attempts (no live child in the gap).
            if lock(&self.cancel).remove(&id) {
                set(&|j| {
                    j.status = STATUS_CANCELED.into();
                    j.speed.clear();
                    j.eta.clear();
                });
                notify(on_change);
                return;
            }
            if lock(&self.pause).contains(&id) {
                set(&|j| {
                    j.status = STATUS_PAUSED.into();
                    j.speed.clear();
                    j.eta.clear();
                });
                notify(on_change);
                return;
            }

            let input = if url.contains("://") {
                url.clone()
            } else {
                format!("file:///{}", url.replace('\\', "/"))
            };
            if let Err(e) = validate_ytdlp_input(&input) {
                set(&|j| {
                    j.status = STATUS_FAILED.into();
                    j.error = Some(e.clone());
                });
                notify(on_change);
                return;
            }

            // --enable-file-urls is granted only when `input` is genuinely local
            // (a NEPU manifest path / file:// URL) — see downloads::input_needs_file_urls.
            let mut args =
                build_download_args_for_input(&input, audio_only, &selector, frags, &out_template);
            args.extend(ctx.extra_args.iter().cloned());
            if let Some(r) = referer.as_deref() {
                args.push("--referer".into());
                args.push(r.to_string());
                args.push("--user-agent".into());
                args.push(BROWSER_UA.to_string());
            }
            args.push("--".into());
            args.push(input);

            let mut cmd = Command::new(ytdlp);
            cmd.args(&args);

            let control = Arc::new(JobControl::new());
            lock(&self.controls).insert(id, control.clone());
            set(&|j| j.status = STATUS_DOWNLOADING.into());
            notify(on_change);

            let result = run_attempt(&mut cmd, &control, |pct, speed, eta| {
                if let Some(j) = lock(&self.jobs).iter_mut().find(|j| j.id == id) {
                    j.progress_percent = pct;
                    if let Some(s) = speed {
                        j.speed = s;
                    }
                    if let Some(e) = eta {
                        j.eta = e;
                    }
                }
            });
            lock(&self.controls).remove(&id);
            lock(&self.paused_running).remove(&id);

            match result {
                AttemptResult::Done(path) => {
                    self.finalize_done(id, &path, &url);
                    notify(on_change);
                    return;
                }
                AttemptResult::Canceled => {
                    set(&|j| {
                        j.status = STATUS_CANCELED.into();
                        j.speed.clear();
                        j.eta.clear();
                    });
                    notify(on_change);
                    return;
                }
                AttemptResult::Paused => {
                    set(&|j| {
                        j.status = STATUS_PAUSED.into();
                        j.speed.clear();
                        j.eta.clear();
                    });
                    notify(on_change);
                    return;
                }
                AttemptResult::Failed {
                    error,
                    rate_limited,
                } => {
                    if rate_limited {
                        // The -N 1 fallback attempt (if any) runs next.
                        continue;
                    }
                    set(&|j| {
                        j.status = STATUS_FAILED.into();
                        j.error = Some(error.clone());
                        j.speed.clear();
                        j.eta.clear();
                    });
                    notify(on_change);
                    return;
                }
            }
        }
    }

    /// Force a job to `failed` with `msg` (the panic guard). Returns false when
    /// the id is unknown. Clears speed/eta so the UI shows no stale progress.
    pub fn fail_job(&self, id: u64, msg: &str) -> bool {
        match lock(&self.jobs).iter_mut().find(|j| j.id == id) {
            Some(j) => {
                j.status = STATUS_FAILED.into();
                j.error = Some(msg.to_string());
                j.speed.clear();
                j.eta.clear();
                true
            }
            None => false,
        }
    }

    /// Mark done, rename title from the output file, drop a materialised temp
    /// manifest. (Library upsert is a DB write — deferred to the writes milestone.)
    fn finalize_done(&self, id: u64, path: &str, url: &str) {
        let title = Path::new(path)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| label_from_url(url));
        if let Some(j) = lock(&self.jobs).iter_mut().find(|j| j.id == id) {
            j.status = STATUS_DONE.into();
            j.progress_percent = 100.0;
            j.speed.clear();
            j.eta.clear();
            j.output_path = Some(path.to_string());
            j.title = title;
        }
        cleanup_temp_manifest(url);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_job(id: u64, status: &str) -> DownloadJob {
        DownloadJob {
            id,
            url: "https://example/x".into(),
            title: "x".into(),
            status: status.into(),
            progress_percent: 42.0,
            speed: "1MiB/s".into(),
            eta: "00:10".into(),
            error: Some("boom".into()),
            output_path: None,
            referer: Some("https://nepu.us/".into()),
            quality: "720p".into(),
        }
    }

    #[test]
    fn pause_all_blocks_autostart_but_honours_explicit_resume() {
        assert!(should_park_autostart(true, false));
        assert!(!should_park_autostart(true, true));
        assert!(!should_park_autostart(false, false));
        assert!(!should_park_autostart(false, true));
    }

    #[test]
    fn scheduler_runs_two_jobs_concurrently() {
        let mut s = Scheduler::default();
        for id in 1..=3 {
            s.enqueue(id);
        }
        assert_eq!(s.take_runnable(2), vec![1, 2]);
        assert_eq!(s.in_flight(), 2);
        assert!(s.take_runnable(2).is_empty());
        assert_eq!(s.in_flight(), 2);
    }

    #[test]
    fn scheduler_frees_slot_when_a_job_is_paused_or_canceled() {
        let mut s = Scheduler::default();
        for id in 1..=3 {
            s.enqueue(id);
        }
        assert_eq!(s.take_runnable(2), vec![1, 2]);
        s.complete(1);
        assert_eq!(s.in_flight(), 1);
        assert_eq!(s.take_runnable(2), vec![3]);
        assert_eq!(s.in_flight(), 2);
        s.complete(99);
        assert_eq!(s.in_flight(), 2);
    }

    #[test]
    fn scheduler_respects_a_single_job_limit() {
        let mut s = Scheduler::default();
        for id in 1..=3 {
            s.enqueue(id);
        }
        assert_eq!(s.take_runnable(1), vec![1]);
        assert!(s.take_runnable(1).is_empty());
        s.complete(1);
        assert_eq!(s.take_runnable(1), vec![2]);
    }

    #[test]
    fn pause_all_parks_every_job_and_no_slot_is_wasted() {
        let mut s = Scheduler::default();
        for id in 1..=3 {
            s.enqueue(id);
        }
        let started = s.take_runnable(2);
        assert_eq!(started, vec![1, 2]);
        for id in started {
            assert!(should_park_autostart(true, false), "job {id} must park");
            s.complete(id);
        }
        assert_eq!(s.in_flight(), 0);
        let next = s.take_runnable(2);
        assert_eq!(next, vec![3]);
        for id in next {
            assert!(should_park_autostart(true, false));
            s.complete(id);
        }
        assert_eq!(s.in_flight(), 0);
    }

    #[test]
    fn scheduler_promote_moves_pending_id_to_front() {
        let mut s = Scheduler::default();
        for id in 1..=3 {
            s.enqueue(id);
        }
        s.promote(3);
        assert_eq!(s.take_runnable(1), vec![3], "promoted id must run next");
    }

    #[test]
    fn scheduler_promote_is_noop_for_a_running_or_unknown_id() {
        let mut s = Scheduler::default();
        for id in 1..=3 {
            s.enqueue(id);
        }
        assert_eq!(s.take_runnable(1), vec![1]);
        s.promote(1);
        assert_eq!(s.in_flight(), 1);
        assert_eq!(s.take_runnable(2), vec![2]);
        let mut s2 = Scheduler::default();
        s2.enqueue(5);
        s2.promote(123);
        assert_eq!(s2.take_runnable(1), vec![5]);
    }

    #[test]
    fn retry_transitions_only_failed_or_canceled() {
        assert_eq!(retry_transition("failed"), Some("queued"));
        assert_eq!(retry_transition("canceled"), Some("queued"));
        assert_eq!(retry_transition("downloading"), None);
        assert_eq!(retry_transition("queued"), None);
        assert_eq!(retry_transition("done"), None);
        assert_eq!(retry_transition("paused"), None);
    }

    #[test]
    fn retry_keeps_same_row_and_resumes_from_stored_job() {
        let mut jobs = vec![mk_job(7, "failed")];
        assert!(apply_retry(&mut jobs, 7));
        assert_eq!(jobs.len(), 1);
        let j = &jobs[0];
        assert_eq!(j.id, 7);
        assert_eq!(j.status, "queued");
        assert!(j.error.is_none());
        assert_eq!(j.url, "https://example/x");
        assert_eq!(j.referer.as_deref(), Some("https://nepu.us/"));
        assert_eq!(j.quality, "720p");

        let mut running = vec![mk_job(8, "downloading")];
        assert!(!apply_retry(&mut running, 8));
        assert_eq!(running[0].status, "downloading");

        let mut none = vec![mk_job(9, "failed")];
        assert!(!apply_retry(&mut none, 999));
        assert_eq!(none.len(), 1);
    }

    #[test]
    fn open_file_command_never_uses_a_shell() {
        let (program, args) = open_file_command("C:/dl/a&b|c^d.txt");
        #[cfg(windows)]
        assert_eq!(program, "explorer");
        #[cfg(not(windows))]
        assert_eq!(program, "xdg-open");
        assert_eq!(args, vec!["C:/dl/a&b|c^d.txt".to_string()]);
    }

    #[cfg(windows)]
    #[test]
    fn taskkill_args_kill_tree_forcefully() {
        assert_eq!(taskkill_args(4321), vec!["/PID", "4321", "/T", "/F"]);
    }

    #[cfg(not(windows))]
    #[test]
    fn kill_tree_args_target_the_process_group() {
        // Negative pid = whole process group (yt-dlp + its ffmpeg children).
        assert_eq!(kill_tree_args(4321), vec!["-KILL", "-4321"]);
    }

    #[test]
    fn ffprobe_bin_resolves_to_a_usable_program() {
        // A bare name (OS/PATH resolves it) or an existing file — never empty.
        let p = ffprobe_bin();
        assert!(!p.as_os_str().is_empty());
        #[cfg(not(windows))]
        assert!(
            p.file_name().map(|n| n.to_string_lossy().contains("ffprobe")).unwrap_or(false),
            "{}",
            p.display()
        );
    }

    #[test]
    fn parse_output_line_markers_and_progress() {
        assert_eq!(
            parse_output_line("__MHFP__D:/dl/Title [abc].mkv"),
            OutputEvent::FinalPath("D:/dl/Title [abc].mkv".into())
        );
        assert_eq!(
            parse_output_line("__MHDUR__1234.5"),
            OutputEvent::ExpectedDuration(Some(1234.5))
        );
        assert_eq!(
            parse_output_line("__MHDUR__NA"),
            OutputEvent::ExpectedDuration(None)
        );
        assert_eq!(
            parse_output_line("[download] Destination: D:/dl/a.f137.mp4"),
            OutputEvent::Destination("D:/dl/a.f137.mp4".into())
        );
        assert_eq!(
            parse_output_line("[Merger] Merging formats into \"D:/dl/a.mkv\""),
            OutputEvent::FinalFromLine("D:/dl/a.mkv".into())
        );
        assert_eq!(
            parse_output_line("[FixupM3u8] Fixing MPEG-TS in MP4 container of \"D:/dl/b.mp4\""),
            OutputEvent::FinalFromLine("D:/dl/b.mp4".into())
        );
        assert_eq!(
            parse_output_line("[download] D:/dl/c.mkv has already been downloaded"),
            OutputEvent::FinalFromLine("D:/dl/c.mkv".into())
        );
        assert_eq!(
            parse_output_line("[download] D:/dl/c.mp4.part-Frag30 has already been downloaded"),
            OutputEvent::Ignore
        );
        assert_eq!(
            parse_output_line("[download]  50.0% of 10.00MiB at 1.00MiB/s ETA 00:05"),
            OutputEvent::Progress {
                pct: 50.0,
                speed: Some("1.00MiB/s".into()),
                eta: Some("00:05".into())
            }
        );
        assert_eq!(parse_output_line("[youtube] Extracting URL: x"), OutputEvent::Ignore);
    }

    #[test]
    fn enqueue_validates_and_defaults() {
        let q = DownloadQueue::new();
        assert!(q.enqueue("   ", None, None, None).is_err());
        assert!(q.enqueue("https://e/x", None, None, Some("4k")).is_err());
        let id = q
            .enqueue("https://cdn.example/a/b.m3u8?x=1", None, None, Some("720p"))
            .unwrap();
        let j = q.job(id).unwrap();
        assert_eq!(j.status, STATUS_QUEUED);
        assert_eq!(j.title, "cdn.example");
        assert_eq!(j.quality, "720p");
        assert_eq!(j.progress_percent, 0.0);
        let id2 = q
            .enqueue("https://e/y", Some("https://nepu.us/"), Some("My Title"), None)
            .unwrap();
        let j2 = q.job(id2).unwrap();
        assert_eq!(j2.title, "My Title");
        assert_eq!(j2.quality, "best");
        assert_eq!(j2.referer.as_deref(), Some("https://nepu.us/"));
        assert_ne!(id, id2);
    }

    #[test]
    fn cancel_flips_nonterminal_jobs_and_leaves_done_alone() {
        let q = DownloadQueue::new();
        let id = q.enqueue("https://e/x", None, None, None).unwrap();
        q.pause(id);
        assert_eq!(q.job(id).unwrap().status, STATUS_PAUSED);
        q.cancel(id);
        let j = q.job(id).unwrap();
        assert_eq!(j.status, STATUS_CANCELED);
        assert!(j.speed.is_empty() && j.eta.is_empty());
        let id2 = q.enqueue("https://e/y", None, None, None).unwrap();
        lock(&q.jobs).iter_mut().find(|j| j.id == id2).unwrap().status = STATUS_DONE.into();
        q.cancel(id2);
        assert_eq!(q.job(id2).unwrap().status, STATUS_DONE);
    }

    #[test]
    fn pause_only_affects_queued_or_running_and_resume_is_explicit() {
        let q = DownloadQueue::new();
        let id = q.enqueue("https://e/x", None, None, None).unwrap();
        q.pause(id);
        assert_eq!(q.job(id).unwrap().status, STATUS_PAUSED);
        assert!(q.resume(id));
        assert_eq!(q.job(id).unwrap().status, STATUS_QUEUED);
        assert!(!q.resume(id), "double-resume is a no-op");

        q.set_paused_all(true);
        let id2 = q.enqueue("https://e/y", None, None, None).unwrap();
        assert_eq!(q.job(id2).unwrap().status, STATUS_PAUSED);
        assert!(q.park_gate(id2), "automatic start must park");
        assert!(q.resume(id2));
        assert!(!q.park_gate(id2), "explicit resume must not park");
        let id3 = q.enqueue("https://e/z", None, None, None).unwrap();
        assert!(q.park_gate(id3));
        assert_eq!(q.job(id3).unwrap().status, STATUS_PAUSED);
        q.set_paused_all(false);
        assert!(!q.park_gate(id3));
    }

    #[test]
    fn retry_and_prioritize_through_the_queue() {
        let q = DownloadQueue::new();
        let id = q.enqueue("https://e/x", None, None, Some("1080p")).unwrap();
        assert!(q.prioritize(id));
        assert_eq!(q.take_prioritized(), vec![id]);
        assert!(q.take_prioritized().is_empty());
        q.cancel(id);
        assert_eq!(q.job(id).unwrap().status, STATUS_CANCELED);
        assert!(q.retry(id));
        let j = q.job(id).unwrap();
        assert_eq!(j.status, STATUS_QUEUED);
        assert_eq!(j.quality, "1080p");
        assert!(!q.retry(id), "queued job is not retryable");
    }

    #[test]
    fn cancel_before_run_never_spawns_and_marks_canceled() {
        let q = DownloadQueue::new();
        let id = q.enqueue("https://e/x", None, None, None).unwrap();
        q.cancel(id);
        let mut seen = 0;
        q.run_job(
            id,
            Path::new("Z:/definitely/not/yt-dlp.exe"),
            Path::new("D:/dl"),
            8,
            &mut |_| seen += 1,
        );
        assert_eq!(q.job(id).unwrap().status, STATUS_CANCELED);
        assert!(seen >= 1);
        assert_eq!(q.in_flight(), 0);
    }

    #[test]
    fn run_job_parks_under_pause_all_without_spawning() {
        let q = DownloadQueue::new();
        q.set_paused_all(true);
        let id = q.enqueue("https://e/x", None, None, None).unwrap();
        q.run_job(
            id,
            Path::new("Z:/definitely/not/yt-dlp.exe"),
            Path::new("D:/dl"),
            8,
            &mut |_| {},
        );
        assert_eq!(q.job(id).unwrap().status, STATUS_PAUSED);
        assert_eq!(q.in_flight(), 0);
    }

    #[test]
    fn missing_binary_fails_honestly() {
        let q = DownloadQueue::new();
        q.set_paused_all(false);
        let id = q.enqueue("file:///D:/no/such/file.mp4", None, None, None).unwrap();
        q.run_job(
            id,
            Path::new("Z:/definitely/not/yt-dlp.exe"),
            Path::new("D:/dl"),
            8,
            &mut |_| {},
        );
        let j = q.job(id).unwrap();
        assert_eq!(j.status, STATUS_FAILED);
        assert!(j.error.unwrap_or_default().contains("spawn yt-dlp"));
        assert_eq!(q.in_flight(), 0);
    }

    #[cfg(windows)]
    fn stub(script: &str) -> Command {
        let mut c = Command::new("cmd");
        c.args(["/C", script]);
        c
    }

    #[cfg(windows)]
    #[test]
    fn run_attempt_reports_progress_and_done_from_markers() {
        let dir = std::env::temp_dir().join(format!("galahub-attempt-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let out = dir.join("clip.mkv");
        std::fs::write(&out, b"x").unwrap();
        let out_fwd = out.to_string_lossy().replace('\\', "/");
        let script = format!(
            "echo [download] Destination: D:/dl/clip.f137.mp4 & echo [download]  50.0%% of 10.00MiB at 1.00MiB/s ETA 00:05 & echo __MHDUR__NA & echo __MHFP__{out_fwd}"
        );
        let ctl = JobControl::new();
        let mut prog = Vec::new();
        let res = run_attempt(&mut stub(&script), &ctl, |pct, speed, eta| {
            prog.push((pct, speed, eta))
        });
        assert_eq!(prog.len(), 1);
        assert_eq!(prog[0].0, 50.0);
        assert_eq!(prog[0].1.as_deref(), Some("1.00MiB/s"));
        assert_eq!(prog[0].2.as_deref(), Some("00:05"));
        assert_eq!(res, AttemptResult::Done(out_fwd.clone()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn run_attempt_classifies_failures_and_rate_limits() {
        let res = run_attempt(
            &mut stub("echo ERROR: HTTP Error 429: Too Many Requests 1>&2 & exit /b 1"),
            &JobControl::new(),
            |_, _, _| {},
        );
        match res {
            AttemptResult::Failed {
                error,
                rate_limited,
            } => {
                assert!(error.contains("429"), "error: {error}");
                assert!(rate_limited, "429 must flag rate_limited");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        let res = run_attempt(
            &mut stub("echo ERROR: Video unavailable 1>&2 & exit /b 1"),
            &JobControl::new(),
            |_, _, _| {},
        );
        match res {
            AttemptResult::Failed {
                error,
                rate_limited,
            } => {
                assert_eq!(error, "Video unavailable");
                assert!(!rate_limited);
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        // Exit 0 with no file on disk is still an honest failure.
        let res = run_attempt(
            &mut stub("echo __MHFP__Z:/no/such/file.mkv"),
            &JobControl::new(),
            |_, _, _| {},
        );
        assert!(matches!(res, AttemptResult::Failed { .. }));
    }

    #[cfg(windows)]
    #[test]
    fn run_attempt_honours_cancel_that_raced_the_spawn() {
        let ctl = JobControl::new();
        ctl.cancel();
        let res = run_attempt(&mut stub("ping -n 30 127.0.0.1 > nul"), &ctl, |_, _, _| {});
        assert_eq!(res, AttemptResult::Canceled);
    }

    /// Live end-to-end (NOT in the gate): the real manager thread spawns the
    /// real `tools/yt-dlp.exe` against a small public-domain clip, streams real
    /// progress/speed, remuxes via ffmpeg, and the finished file must land on
    /// disk. Proves job start → runner → parse → finalize and the >=1080p
    /// selector + no `--limit-rate` argv path actually run. Requires network and
    /// `ffmpeg` on PATH; run with `cargo test -p galahub-core -- --ignored
    /// --nocapture live_downloads_runner`.
    #[test]
    #[ignore = "live network + ffmpeg on PATH: run with --ignored"]
    fn live_downloads_runner_downloads_a_real_clip() {
        use crate::downloads_glue::{spawn_manager, ManagerConfig};
        use crate::paths;
        use std::time::{Duration, Instant};

        let ytdlp = paths::ytdlp_bin();
        if !ytdlp.is_file() {
            eprintln!("skip: yt-dlp not found at {}", ytdlp.display());
            return;
        }
        let dir = std::env::temp_dir().join(format!("galahub-live-dl-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);

        let q = Arc::new(DownloadQueue::new());
        let seen: Arc<Mutex<Vec<(String, f64, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_cb = seen.clone();
        let cfg = ManagerConfig::new(
            ytdlp,
            dir.clone(),
            8,
            || 1,
            Vec::new,
            Arc::new(move |j: &DownloadJob| {
                seen_cb
                    .lock()
                    .unwrap()
                    .push((j.status.clone(), j.progress_percent, j.speed.clone()));
            }),
        );
        let mgr = spawn_manager(q.clone(), cfg);
        let id = q
            .enqueue(
                "https://samplelib.com/lib/preview/mp4/sample-5s.mp4",
                None,
                Some("Sample clip (live probe)"),
                None,
            )
            .unwrap();
        mgr.notify(id);

        let start = Instant::now();
        let terminal = |s: &str| matches!(s, STATUS_DONE | STATUS_FAILED | STATUS_CANCELED);
        // Sample the live job state (progress_percent / speed are written by the
        // runner's per-line callback) — the same values the UI poll reads.
        let mut samples: Vec<(f64, String)> = Vec::new();
        while start.elapsed() < Duration::from_secs(180) {
            if let Some(j) = q.job(id) {
                if terminal(&j.status) {
                    break;
                }
                samples.push((j.progress_percent, j.speed.clone()));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let job = q.job(id).unwrap();
        let log: Vec<String> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|(s, p, sp)| format!("{s} {p:.1}% {sp}"))
            .collect();
        let live: Vec<String> = samples
            .iter()
            .filter(|(p, _)| *p > 0.0)
            .map(|(p, sp)| format!("{p:.1}% {sp}"))
            .collect();
        eprintln!("live runner events for job {id}: {}", log.join(" | "));
        eprintln!("live progress samples: {}", live.join(" | "));
        mgr.stop();

        assert_eq!(job.status, STATUS_DONE, "job did not finish: {job:?}");
        assert!(
            seen.lock().unwrap().iter().any(|(_, p, _)| *p > 0.0),
            "expected real progress > 0%: {log:?}"
        );
        let path = job.output_path.expect("done job must record an output path");
        let meta = std::fs::metadata(&path).expect("downloaded file must exist on disk");
        eprintln!("downloaded {} bytes to {path}", meta.len());
        assert!(meta.len() > 0, "downloaded file is empty");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
