//! Downloads runner glue — the parts of `E:/MediaHub/src-tauri/src/downloads.rs`
//! that sat around the runner: SponsorBlock download flags, the notification
//! no-spam rules, `catch_unwind` runner isolation and the manager thread loop.
//!
//! Tauri-free: "send a notification" is a callback; window focus is a
//! predicate; the concurrency limit and the SponsorBlock args are closures the
//! app wires to its settings cache / hub.db.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rusqlite::Connection;

use crate::db;
use crate::downloads_runner::{
    DownloadJob, DownloadQueue, RunContext, Scheduler, STATUS_DONE, STATUS_FAILED,
};
use crate::system;

/// Message set on a job whose runner thread panicked.
pub const PANIC_MSG: &str = "download runner panicked";

// ---------------------------------------------------------------------------
// SponsorBlock download flags (parity with E:/MediaHub sponsorblock.rs)
// ---------------------------------------------------------------------------

/// hub.db `settings` keys (frozen contract).
pub const SB_SETTING_ENABLED: &str = "sb_enabled";
pub const SB_SETTING_CATEGORIES: &str = "sb_categories";

/// The six the SponsorBlock extension offers (default when categories are
/// absent or blank).
pub const SB_DEFAULT_CATEGORIES: [&str; 6] = [
    "sponsor",
    "intro",
    "outro",
    "selfpromo",
    "interaction",
    "music_offtopic",
];

/// The app's boolean setting convention: `1`, `true` or `on`.
pub fn setting_on(value: Option<&str>) -> bool {
    matches!(value, Some("1") | Some("true") | Some("on"))
}

/// Parse a raw comma-separated category setting. Absent or blank falls back to
/// the documented default set (same as the reference).
pub fn sponsorblock_categories(raw: Option<&str>) -> Vec<String> {
    match raw {
        Some(v) if !v.trim().is_empty() => v
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        _ => SB_DEFAULT_CATEGORIES.iter().map(|s| s.to_string()).collect(),
    }
}

/// yt-dlp args SponsorBlock contributes: `--sponsorblock-mark all` and, when a
/// category list is configured, `--sponsorblock-remove <cats>`. Empty when off.
pub fn sponsorblock_flags(enabled: bool, categories_raw: Option<&str>) -> Vec<String> {
    if !enabled {
        return Vec::new();
    }
    let mut flags = vec!["--sponsorblock-mark".to_string(), "all".to_string()];
    let cats = sponsorblock_categories(categories_raw);
    if !cats.is_empty() {
        flags.push("--sponsorblock-remove".to_string());
        flags.push(cats.join(","));
    }
    flags
}

/// Read the live SponsorBlock settings from a caller-owned hub.db connection.
pub fn sponsorblock_flags_for(conn: &Connection) -> Vec<String> {
    let enabled = db::settings_get(conn, SB_SETTING_ENABLED).ok().flatten();
    let cats = db::settings_get(conn, SB_SETTING_CATEGORIES).ok().flatten();
    sponsorblock_flags(setting_on(enabled.as_deref()), cats.as_deref())
}

// ---------------------------------------------------------------------------
// Notifications — no-spam rules (pure)
// ---------------------------------------------------------------------------

/// How long the notifier waits for further events before flushing a batch.
pub const NOTIFY_DEBOUNCE: Duration = Duration::from_secs(3);
/// The longest a batch may be held while events keep arriving — 3+ completions
/// within this window collapse into a single summary notification.
pub const NOTIFY_WINDOW: Duration = Duration::from_secs(60);

/// A terminal download event handed to the notifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotifMsg {
    /// A job reached `done` (carrying its display name / filename).
    Done(String),
    /// A job reached `failed` (carrying its display name + the REAL error text).
    Failed { name: String, error: String },
}

/// What the OS should show (the app maps this to its notification backend).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notification {
    pub title: String,
    pub body: String,
}

/// A notification should fire only on a REAL transition: a job ENTERING `done`
/// or `failed` (never one that was already terminal, and never for
/// queued/downloading/paused/canceled).
pub fn is_notifiable_transition(prev: Option<&str>, new: &str) -> bool {
    matches!(new, STATUS_DONE | STATUS_FAILED) && prev != Some(new)
}

/// 3 or more completions accumulate into one summary notification.
pub fn should_summarize(count: usize) -> bool {
    count >= 3
}

/// A short "a, b, c (+N more)" sample of finished names for a summary body.
pub fn summarize_names(names: &[String]) -> String {
    let shown: Vec<String> = names.iter().take(3).cloned().collect();
    let mut s = shown.join(", ");
    if names.len() > shown.len() {
        s.push_str(&format!(", +{} more", names.len() - shown.len()));
    }
    s
}

/// Fold a received event into the pending batch.
pub fn collect_notif(m: NotifMsg, dones: &mut Vec<String>, fails: &mut Vec<(String, String)>) {
    match m {
        NotifMsg::Done(n) => dones.push(n),
        NotifMsg::Failed { name, error } => fails.push((name, error)),
    }
}

/// The notifications to fire for one flushed batch. Honours the toggle and the
/// focus rule (no OS notification while the user is looking at the app); each
/// failure carries its REAL error text; 3+ completions collapse to a summary.
pub fn flush_plan(
    notify_enabled: bool,
    focused: bool,
    dones: &[String],
    fails: &[(String, String)],
) -> Vec<Notification> {
    if !notify_enabled || focused {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (name, error) in fails {
        let body = if name.trim().is_empty() {
            error.clone()
        } else {
            format!("{name} — {error}")
        };
        out.push(Notification {
            title: "GalaHub — download failed".to_string(),
            body,
        });
    }
    if dones.is_empty() {
        return out;
    }
    if should_summarize(dones.len()) {
        let n = dones.len();
        out.push(Notification {
            title: "GalaHub — downloads finished".to_string(),
            body: format!(
                "{n} downloads finished — added to your library ({})",
                summarize_names(dones)
            ),
        });
    } else {
        for name in dones {
            out.push(Notification {
                title: "GalaHub — download finished".to_string(),
                body: format!("{name} — added to your library"),
            });
        }
    }
    out
}

/// Emits one terminal event per job id, only on a real not-yet-announced
/// transition (the same id's terminal outcome is announced exactly once).
#[derive(Default)]
pub struct Announcer {
    announced: Mutex<HashSet<u64>>,
}

impl Announcer {
    pub fn new() -> Self {
        Self::default()
    }

    /// `prev` is the status read BEFORE the transition; `error` is the real
    /// error text for a failure (a blank one becomes "download failed").
    pub fn announce(
        &self,
        id: u64,
        name: &str,
        new_status: &str,
        error: Option<&str>,
        prev: Option<&str>,
    ) -> Option<NotifMsg> {
        if !is_notifiable_transition(prev, new_status) {
            return None;
        }
        if !self
            .announced
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id)
        {
            return None;
        }
        match new_status {
            STATUS_DONE => Some(NotifMsg::Done(name.to_string())),
            STATUS_FAILED => Some(NotifMsg::Failed {
                name: name.to_string(),
                error: error
                    .filter(|e| !e.trim().is_empty())
                    .unwrap_or("download failed")
                    .to_string(),
            }),
            _ => None,
        }
    }
}

/// Drain events into one batch: the first event starts it, then keep draining
/// for `debounce` after the last event, bounded by `window`. `None` when the
/// sender was dropped (app closing).
pub fn next_batch(
    rx: &Receiver<NotifMsg>,
    window: Duration,
    debounce: Duration,
) -> Option<(Vec<String>, Vec<(String, String)>)> {
    let first = rx.recv().ok()?;
    let start = Instant::now();
    let mut last = start;
    let mut dones: Vec<String> = Vec::new();
    let mut fails: Vec<(String, String)> = Vec::new();
    collect_notif(first, &mut dones, &mut fails);
    loop {
        let now = Instant::now();
        if now.duration_since(start) >= window {
            break;
        }
        let wait = debounce
            .saturating_sub(now.duration_since(last))
            .min(window.saturating_sub(now.duration_since(start)));
        match rx.recv_timeout(wait) {
            Ok(m) => {
                collect_notif(m, &mut dones, &mut fails);
                last = Instant::now();
            }
            Err(_) => break,
        }
    }
    Some((dones, fails))
}

/// Notifier loop: batches events with [`next_batch`] and emits via `send`.
/// Returns when the sender is dropped.
pub fn notifier_loop(
    rx: Receiver<NotifMsg>,
    notify_enabled: impl Fn() -> bool,
    focused: impl Fn() -> bool,
    mut send: impl FnMut(Notification),
    window: Duration,
    debounce: Duration,
) {
    while let Some((dones, fails)) = next_batch(&rx, window, debounce) {
        for n in flush_plan(notify_enabled(), focused(), &dones, &fails) {
            send(n);
        }
    }
}

/// Spawn the notifier thread with the production window/debounce.
pub fn spawn_notifier(
    rx: Receiver<NotifMsg>,
    notify_enabled: impl Fn() -> bool + Send + 'static,
    focused: impl Fn() -> bool + Send + 'static,
    send: impl FnMut(Notification) + Send + 'static,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        notifier_loop(rx, notify_enabled, focused, send, NOTIFY_WINDOW, NOTIFY_DEBOUNCE)
    })
}

// ---------------------------------------------------------------------------
// Runner isolation
// ---------------------------------------------------------------------------

/// Spawn a job runner thread with panic isolation: `run` executes inside
/// `catch_unwind`; if it panics, `on_panic` runs (the job is marked `failed`)
/// and `done_tx` ALWAYS receives `id` so the scheduler slot is freed and the
/// queue can never wedge.
pub fn spawn_isolated(
    id: u64,
    done_tx: Sender<u64>,
    run: impl FnOnce() + Send + 'static,
    on_panic: impl FnOnce() + Send + 'static,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run));
        if result.is_err() {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(on_panic));
        }
        let _ = done_tx.send(id);
    })
}

// ---------------------------------------------------------------------------
// Manager thread loop
// ---------------------------------------------------------------------------

/// Configuration for the manager thread. Closures are re-read live so a
/// settings change takes effect on the next tick.
pub struct ManagerConfig {
    pub ytdlp: PathBuf,
    pub downloads_dir: PathBuf,
    pub configured_fragments: u32,
    /// Max concurrent jobs (coerced to at least 1).
    pub concurrency: Box<dyn Fn() -> usize + Send + Sync>,
    /// Extra yt-dlp args per job (SponsorBlock flags); empty when off.
    pub extra_args: Box<dyn Fn() -> Vec<String> + Send + Sync>,
    /// State-change callback (the app fans this out to the UI).
    pub on_change: Arc<dyn Fn(&DownloadJob) + Send + Sync>,
    /// How long the loop blocks waiting for a completion when idle (100 ms).
    pub tick: Duration,
}

impl ManagerConfig {
    /// Defaults for everything except the paths and closures; tick = 100 ms.
    pub fn new<E, C>(
        ytdlp: PathBuf,
        downloads_dir: PathBuf,
        configured_fragments: u32,
        concurrency: C,
        extra_args: E,
        on_change: Arc<dyn Fn(&DownloadJob) + Send + Sync>,
    ) -> Self
    where
        C: Fn() -> usize + Send + Sync + 'static,
        E: Fn() -> Vec<String> + Send + Sync + 'static,
    {
        Self {
            ytdlp,
            downloads_dir,
            configured_fragments,
            concurrency: Box::new(concurrency),
            extra_args: Box::new(extra_args),
            on_change,
            tick: Duration::from_millis(100),
        }
    }
}

/// Handle to a running manager thread. Drop without [`ManagerHandle::stop`]
/// leaves the thread waiting for jobs until the process exits.
pub struct ManagerHandle {
    tx: Sender<u64>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl ManagerHandle {
    /// Tell the manager a job id was enqueued (wakes the loop immediately).
    pub fn notify(&self, id: u64) {
        let _ = self.tx.send(id);
    }

    /// Ask the thread to finish and wait for it (at most one tick).
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

/// Spawn the manager thread: owns the [`Scheduler`], dispatches runnable jobs to
/// runner threads up to the live concurrency limit, reaps every completion
/// (done, failed, paused or canceled) so a slot is never held, and honours
/// priority promotions. Same algorithm as the reference `manager_loop`, with a
/// 100 ms `recv_timeout` tick instead of a blocking recv so a stop request and
/// a concurrency change are always noticed.
pub fn spawn_manager(queue: Arc<DownloadQueue>, config: ManagerConfig) -> ManagerHandle {
    let (tx, rx) = channel::<u64>();
    let (done_tx, done_rx) = channel::<u64>();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = stop.clone();

    let join = std::thread::spawn(move || {
        let mut sched = Scheduler::default();
        loop {
            if stop_thread.load(Ordering::SeqCst) {
                break;
            }
            // 1. Reap finished runners, drain newly-enqueued ids, apply "run
            //    next" requests before picking runnable jobs.
            while let Ok(id) = done_rx.try_recv() {
                sched.complete(id);
            }
            while let Ok(id) = rx.try_recv() {
                sched.enqueue(id);
            }
            for id in queue.take_prioritized() {
                sched.promote(id);
            }

            // 2. Start jobs into every free slot.
            let limit = (config.concurrency)().max(1);
            for id in sched.take_runnable(limit) {
                let q = queue.clone();
                let ytdlp = config.ytdlp.clone();
                let dir = config.downloads_dir.clone();
                let frags = config.configured_fragments;
                let extra_args = (config.extra_args)();
                let free_bytes = system::free_bytes_for(&dir);
                let cb = config.on_change.clone();

                let q_panic = q.clone();
                let cb_panic = cb.clone();
                spawn_isolated(
                    id,
                    done_tx.clone(),
                    move || {
                        let ctx = RunContext {
                            ytdlp: &ytdlp,
                            downloads_dir: &dir,
                            configured_fragments: frags,
                            extra_args: &extra_args,
                            free_bytes,
                        };
                        let mut on_change = |j: &DownloadJob| cb(j);
                        q.run_job_ctx(id, &ctx, &mut on_change);
                    },
                    move || {
                        if q_panic.fail_job(id, PANIC_MSG) {
                            if let Some(j) = q_panic.job(id) {
                                cb_panic(&j);
                            }
                        }
                    },
                );
            }

            // 3. Wait for the next completion (or tick) and loop. A completion
            //    that arrives here MUST be folded in (it was popped from the
            //    channel — the try_recv reap above would never see it again).
            if let Ok(id) = done_rx.recv_timeout(config.tick) {
                sched.complete(id);
            }
        }
    });

    ManagerHandle {
        tx,
        stop,
        join: Some(join),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::downloads_runner::STATUS_PAUSED;

    fn mem_db() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
            .unwrap();
        c
    }

    fn short() -> Duration {
        Duration::from_millis(20)
    }

    // ---- SponsorBlock -----------------------------------------------------

    #[test]
    fn sponsorblock_off_produces_no_flags() {
        assert!(sponsorblock_flags(false, None).is_empty());
        assert!(sponsorblock_flags(false, Some("sponsor")).is_empty());
    }

    #[test]
    fn sponsorblock_enabled_defaults_to_mark_all_and_remove_the_six() {
        assert_eq!(
            sponsorblock_flags(true, None),
            vec![
                "--sponsorblock-mark",
                "all",
                "--sponsorblock-remove",
                "sponsor,intro,outro,selfpromo,interaction,music_offtopic"
            ]
        );
        assert_eq!(
            sponsorblock_flags(true, Some("   ")),
            sponsorblock_flags(true, None),
            "blank categories fall back to the default set"
        );
    }

    #[test]
    fn sponsorblock_categories_are_trimmed_and_empties_dropped() {
        assert_eq!(
            sponsorblock_flags(true, Some(" sponsor , ,intro,")),
            vec![
                "--sponsorblock-mark",
                "all",
                "--sponsorblock-remove",
                "sponsor,intro"
            ]
        );
    }

    #[test]
    fn sponsorblock_flags_for_reads_the_settings_table() {
        let c = mem_db();
        assert!(sponsorblock_flags_for(&c).is_empty(), "absent rows = off");
        c.execute(
            "INSERT INTO settings (key, value) VALUES ('sb_enabled', '1')",
            [],
        )
        .unwrap();
        assert_eq!(sponsorblock_flags_for(&c), sponsorblock_flags(true, None));
        c.execute(
            "INSERT INTO settings (key, value) VALUES ('sb_categories', 'sponsor,selfpromo')",
            [],
        )
        .unwrap();
        assert_eq!(
            sponsorblock_flags_for(&c),
            vec![
                "--sponsorblock-mark",
                "all",
                "--sponsorblock-remove",
                "sponsor,selfpromo"
            ]
        );
        c.execute("UPDATE settings SET value = '0' WHERE key = 'sb_enabled'", [])
            .unwrap();
        assert!(sponsorblock_flags_for(&c).is_empty());
        assert!(setting_on(Some("true")) && setting_on(Some("on")) && !setting_on(Some("yes")));
    }

    // ---- notification rules (ported from the reference) -------------------

    #[test]
    fn notifications_only_on_real_terminal_transitions() {
        assert!(is_notifiable_transition(Some("downloading"), "done"));
        assert!(is_notifiable_transition(Some("downloading"), "failed"));
        assert!(is_notifiable_transition(Some("queued"), "failed"));
        assert!(is_notifiable_transition(None, "failed"));
        assert!(!is_notifiable_transition(Some("done"), "done"));
        assert!(!is_notifiable_transition(Some("failed"), "failed"));
        // A job never legitimately moves done -> failed, but the rule is purely
        // "entering done/failed from anything else", same as the reference.
        assert!(is_notifiable_transition(Some("done"), "failed"));
        assert!(!is_notifiable_transition(Some("downloading"), "paused"));
        assert!(!is_notifiable_transition(Some("queued"), "canceled"));
        assert!(!is_notifiable_transition(Some("downloading"), "downloading"));
        assert!(!should_summarize(1));
        assert!(!should_summarize(2));
        assert!(should_summarize(3));
        assert!(should_summarize(5));
    }

    #[test]
    fn announcer_emits_each_terminal_outcome_once() {
        let a = Announcer::new();
        assert_eq!(
            a.announce(1, "Clip", "paused", None, Some("downloading")),
            None
        );
        assert_eq!(
            a.announce(1, "Clip", "done", None, Some("downloading")),
            Some(NotifMsg::Done("Clip".into()))
        );
        assert_eq!(
            a.announce(1, "Clip", "done", None, Some("downloading")),
            None,
            "same id's terminal outcome announced exactly once"
        );
        assert_eq!(
            a.announce(2, "Other", "failed", Some("HTTP Error 429"), Some("downloading")),
            Some(NotifMsg::Failed {
                name: "Other".into(),
                error: "HTTP Error 429".into()
            })
        );
        assert_eq!(
            a.announce(3, "", "failed", Some("   "), Some("queued")),
            Some(NotifMsg::Failed {
                name: String::new(),
                error: "download failed".into()
            })
        );
        assert_eq!(a.announce(2, "Other", "failed", None, Some("done")), None);
    }

    #[test]
    fn flush_plan_honours_toggle_focus_and_summary_rules() {
        let dones = vec![
            "A".to_string(),
            "B".to_string(),
            "C".to_string(),
            "D".to_string(),
        ];
        let one = vec!["A".to_string()];
        let fails = vec![
            ("Broken".to_string(), "HTTP Error 403".to_string()),
            (String::new(), "disk full".to_string()),
        ];

        assert!(flush_plan(false, false, &dones, &fails).is_empty());
        assert!(flush_plan(true, true, &dones, &fails).is_empty());

        let plan = flush_plan(true, false, &one, &fails);
        assert_eq!(plan.len(), 3);
        assert_eq!(plan[0].body, "Broken — HTTP Error 403");
        assert_eq!(plan[1].body, "disk full", "blank name -> error only");
        assert_eq!(plan[2].title, "GalaHub — download finished");
        assert_eq!(plan[2].body, "A — added to your library");

        let plan = flush_plan(true, false, &dones, &[]);
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].title, "GalaHub — downloads finished");
        assert!(
            plan[0].body.contains("4 downloads finished")
                && plan[0].body.contains("A, B, C, +1 more"),
            "body: {}",
            plan[0].body
        );
        let plan = flush_plan(true, false, &[], &fails);
        assert_eq!(plan.len(), 2, "failures only: one each, no empty summary");
        assert!(flush_plan(true, false, &[], &[]).is_empty());
    }

    #[test]
    fn notifier_batches_a_burst_into_one_summary_and_drains_to_end() {
        let (tx, rx) = channel::<NotifMsg>();
        for n in ["A", "B", "C"] {
            tx.send(NotifMsg::Done(n.to_string())).unwrap();
        }
        drop(tx);
        let mut sent: Vec<Notification> = Vec::new();
        notifier_loop(
            rx,
            || true,
            || false,
            |n| sent.push(n),
            Duration::from_secs(1),
            short(),
        );
        assert_eq!(sent.len(), 1, "3 completions -> one summary");
        assert!(sent[0].body.contains("3 downloads finished"));
    }

    #[test]
    fn notifier_loop_suppresses_while_focused() {
        let (tx, rx) = channel::<NotifMsg>();
        tx.send(NotifMsg::Done("A".into())).unwrap();
        drop(tx);
        let mut sent = 0;
        notifier_loop(
            rx,
            || true,
            || true,
            |_| sent += 1,
            Duration::from_millis(50),
            short(),
        );
        assert_eq!(sent, 0);
    }

    // ---- runner isolation -------------------------------------------------

    #[test]
    fn spawn_isolated_frees_the_slot_and_runs_on_panic_after_a_panic() {
        let (done_tx, done_rx) = channel::<u64>();
        let fired = Arc::new(AtomicBool::new(false));
        let fired2 = fired.clone();
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let h = spawn_isolated(
            7,
            done_tx,
            || panic!("boom"),
            move || fired2.store(true, Ordering::SeqCst),
        );
        let _ = h.join();
        std::panic::set_hook(prev_hook);
        assert!(fired.load(Ordering::SeqCst), "on_panic must run");
        assert_eq!(
            done_rx.recv_timeout(Duration::from_secs(5)),
            Ok(7),
            "the manager must always be told the slot is free"
        );
    }

    #[test]
    fn spawn_isolated_does_not_call_on_panic_on_success() {
        let (done_tx, done_rx) = channel::<u64>();
        let fired = Arc::new(AtomicBool::new(false));
        let fired2 = fired.clone();
        let h = spawn_isolated(9, done_tx, || {}, move || fired2.store(true, Ordering::SeqCst));
        let _ = h.join();
        assert!(!fired.load(Ordering::SeqCst));
        assert_eq!(done_rx.recv_timeout(Duration::from_secs(5)), Ok(9));
    }

    // ---- manager loop -----------------------------------------------------

    fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if cond() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        cond()
    }

    /// A missing yt-dlp makes every job fail honestly and fast — enough to
    /// exercise dispatch, slot reaping and FIFO ordering end to end.
    #[test]
    fn manager_dispatches_every_queued_job_and_frees_slots() {
        let q = Arc::new(DownloadQueue::new());
        let dir = std::env::temp_dir().join(format!("galahub-mgr-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let cfg = ManagerConfig::new(
            PathBuf::from("Z:/definitely/not/yt-dlp.exe"),
            dir.clone(),
            8,
            || 1,
            Vec::new,
            Arc::new(|_| {}),
        );
        let mgr = spawn_manager(q.clone(), cfg);
        let ids: Vec<u64> = (0..3)
            .map(|i| {
                let id = q
                    .enqueue(&format!("https://e/{i}"), None, None, None)
                    .unwrap();
                mgr.notify(id);
                id
            })
            .collect();
        assert!(
            wait_until(Duration::from_secs(20), || ids.iter().all(|&id| q
                .job(id)
                .map(|j| j.status == STATUS_FAILED)
                .unwrap_or(false))),
            "every job must reach failed: {:?}",
            q.jobs()
        );
        for id in &ids {
            let j = q.job(*id).unwrap();
            assert!(j.error.unwrap_or_default().contains("spawn yt-dlp"));
        }
        assert_eq!(q.in_flight(), 0);
        mgr.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn manager_under_pause_all_parks_jobs_instead_of_running_them() {
        let q = Arc::new(DownloadQueue::new());
        q.set_paused_all(true);
        let dir = std::env::temp_dir().join(format!("galahub-mgrp-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let cfg = ManagerConfig::new(
            PathBuf::from("Z:/definitely/not/yt-dlp.exe"),
            dir.clone(),
            8,
            || 2,
            Vec::new,
            Arc::new(|_| {}),
        );
        let mgr = spawn_manager(q.clone(), cfg);
        let id = q.enqueue("https://e/parked", None, None, None).unwrap();
        assert_eq!(q.job(id).unwrap().status, STATUS_PAUSED, "enqueued paused");
        mgr.notify(id);
        std::thread::sleep(Duration::from_millis(300));
        let j = q.job(id).unwrap();
        assert_eq!(j.status, STATUS_PAUSED, "parked job must never spawn");
        assert!(j.error.is_none(), "and must not fail: {:?}", j.error);
        assert_eq!(q.in_flight(), 0);
        mgr.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn manager_runs_a_prioritized_job_before_earlier_queued_ones() {
        let q = Arc::new(DownloadQueue::new());
        let dir = std::env::temp_dir().join(format!("galahub-mgrq-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        // Observe the order jobs START via the change callback.
        let started: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
        let started_cb = started.clone();
        let cfg = ManagerConfig::new(
            PathBuf::from("Z:/definitely/not/yt-dlp.exe"),
            dir.clone(),
            8,
            || 1,
            Vec::new,
            Arc::new(move |j: &DownloadJob| {
                if j.status == "downloading" {
                    let mut v = started_cb.lock().unwrap();
                    if !v.contains(&j.id) {
                        v.push(j.id);
                    }
                }
            }),
        );
        let a = q.enqueue("https://e/a", None, None, None).unwrap();
        let mgr = spawn_manager(q.clone(), cfg);
        mgr.notify(a);
        let b = q.enqueue("https://e/b", None, None, None).unwrap();
        let c = q.enqueue("https://e/c", None, None, None).unwrap();
        q.prioritize(c);
        mgr.notify(b);
        mgr.notify(c);
        assert!(wait_until(Duration::from_secs(20), || {
            q.jobs().iter().all(|j| j.status == STATUS_FAILED)
        }));
        let order = started.lock().unwrap().clone();
        let pos = |id: u64| order.iter().position(|&x| x == id);
        assert_eq!(order.len(), 3, "every job started once: {order:?}");
        assert!(
            pos(c) < pos(b),
            "promoted job c must start before b (order: {order:?})"
        );
        mgr.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
