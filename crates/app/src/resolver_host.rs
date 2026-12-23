//! `resolver_host` — W2-D: the page-host abstraction and the resolver
//! orchestration that connects the GPUI WebView host to the ported NEPU / Movy /
//! Cinejoy resolvers.
//!
//! ## What this module is
//!
//! The core crate (`galahub-core`) owns three *pure* source resolvers, each with
//! its own transport seam:
//!
//! * [`galahub_core::nepu`] drives an embedded browser page through
//!   [`nepu::ResolverHost`] (`navigate` + `eval(js, timeout)`).
//! * [`galahub_core::movy`] drives a page through [`movy::SeedProvider`]
//!   (`eval_js` / `navigate` / `page_title`) plus a [`movy::LaneFetcher`] whose
//!   live implementation is *also* a page fetch (`fetch_via_page`).
//! * [`galahub_core::cinejoy`] is HTTP-only (`resolve_query`) — it needs no page.
//!
//! This module supplies the real page transport over [`crate::webview::WebviewHost`]
//! ([`WebviewPageHost`]) behind a single small, object-safe [`PageHost`] trait,
//! adapts that trait to the two core seams ([`NepuHost`], [`MovySeed`] /
//! [`MovyLaneFetcher`]), and adds [`ResolverService`] — the high-level,
//! **async-free** orchestration that attempts Cinejoy, then Movy, then NEPU,
//! collects *every* candidate and ranks them with
//! [`galahub_core::arbitration::rank_candidates`] (quality first, never below
//! 1080p, NEPU always last, fastest lane within the top bucket).
//!
//! ## Transports (two page hosts for Movy, by design)
//!
//! `movy::resolve_title` needs a [`movy::SeedProvider`] and a
//! [`movy::LaneFetcher`] *at the same time* (both `&mut`). The lane fetcher is
//! itself page-backed, so the two seams cannot share one `PageHost`. The shell
//! therefore supplies **two** Movy page hosts (`movy_seed_host` /
//! `movy_lane_host`) — in practice two WebView2 child hosts on `movy.sc`, or two
//! independent page stacks. NEPU gets its own host (`nepu_host`). Cinejoy needs
//! none.
//!
//! ## Main-thread constraint (WebView2)
//!
//! [`crate::webview::WebviewHost`] wraps a single-owner `wry::WebView`, which on
//! Windows is `!Send`/`!Sync` and **must be created on the GPUI main thread**
//! (it shares the window message pump). [`WebviewPageHost::eval`] returns a JS
//! value by injecting a wrapper that `window.ipc.postMessage(...)`es the result
//! back and draining an [`IpcInbox`] the shell wired into `WebviewOpts::ipc`.
//! Because the WebView2 IPC callback is delivered on the message pump, the eval
//! wait can only make progress while that pump runs — drive resolvers from a
//! context where the pump is serviced (never block the pump loop itself). The
//! wait is bounded by the caller's `timeout` and returns an honest error on
//! timeout. This one piece is **untested-live** (there is no WebView2 in tests).
//!
//! ## Speed recording seam
//!
//! `arbitration`'s `source_speed` table lives behind `rusqlite::Connection`, but
//! `galahub-gpui` does **not** depend on `rusqlite`, so this module cannot name
//! `&Connection`. [`SpeedDb`] is the object-safe seam that mirrors the three
//! `arbitration` functions the resolver needs (`load_all` / `upsert_sample` /
//! `mark_failure`); the shell implements it for its SQLite connection once that
//! dependency is added, and tests use [`NoSpeeds`] (empty priors). With no DB (or
//! an empty table) the ranking falls back to the seeded priors
//! (`arbitration::prior_mib_s`).

#![allow(dead_code)] // API completed ahead of its shell caller (W2 shell batch).

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use galahub_core::arbitration::{self, Candidate, Quality, SourceKind, SourceSpeed};
use galahub_core::cinejoy;
use galahub_core::movy::{self, LaneError, LaneFetcher, MovyRequest, MovySource, MovySubtitle, SeedProvider};
use galahub_core::nepu::{self, ResolverHost, Timeouts};

// ---------------------------------------------------------------------------
// PageHost — the small object-safe transport seam
// ---------------------------------------------------------------------------

/// The minimal browser-page transport the resolvers need: navigate the hidden
/// resolver page and evaluate JS in it. Object-safe so the [`ResolverService`]
/// can hold `Box<dyn PageHost>`.
pub trait PageHost {
    /// Navigate the hosted page to `url` (a no-op is acceptable when already
    /// there, so a re-resolve never reloads onto a Cloudflare challenge).
    fn navigate(&mut self, url: &str) -> Result<(), String>;

    /// Evaluate `js` in the page and return its **JSON-serialized** result (the
    /// contract [`ResolverHost::eval`] / [`movy::SeedProvider::eval_js`] expect).
    fn eval(&mut self, js: &str, timeout: Duration) -> Result<String, String>;

    /// The current page title. Default reads `document.title` through [`eval`].
    fn title(&mut self) -> Result<String, String> {
        let raw = self.eval("document.title", Duration::from_secs(5))?;
        Ok(decode_json_string(&raw))
    }
}

/// Decode a JSON-serialized string (`"Movy"` -> `Movy`), falling back to the
/// trimmed literal when the input is not JSON.
fn decode_json_string(raw: &str) -> String {
    serde_json::from_str::<String>(raw).unwrap_or_else(|_| raw.trim_matches('"').to_string())
}

// ---------------------------------------------------------------------------
// IpcInbox + WebviewPageHost — the real WebView2 transport
// ---------------------------------------------------------------------------

/// Shared channel from the page back to the host. The shell wires
/// [`IpcInbox::handler`] into [`crate::webview::WebviewOpts::ipc`];
/// [`WebviewPageHost::eval`] tags each eval and drains the matching reply here.
#[derive(Clone, Default)]
pub struct IpcInbox {
    queue: Rc<RefCell<VecDeque<String>>>,
}

/// Hard cap on queued page→host messages. Beyond this the **oldest** entries are
/// dropped, so a chatty page — or a flood of `window.ipc` chatter that is never
/// consumed — cannot grow the queue without bound over a long session (A2-05).
pub const IPC_INBOX_CAP: usize = 256;

impl IpcInbox {
    pub fn new() -> Self {
        Self::default()
    }

    /// The page->host message handler to pass as `WebviewOpts::ipc`
    /// (`Box::new(inbox.handler())`). Capped at [`IPC_INBOX_CAP`]: the oldest
    /// message is dropped when the cap is exceeded (A2-05).
    pub fn handler(&self) -> impl Fn(String) + 'static {
        let queue = self.queue.clone();
        move |msg: String| {
            let mut q = queue.borrow_mut();
            q.push_back(msg);
            while q.len() > IPC_INBOX_CAP {
                q.pop_front();
            }
        }
    }

    /// Remove and return the first queued message whose JSON `r` field equals
    /// `tag` (the eval-correlation id). Non-matching / non-JSON messages stay
    /// queued.
    fn take_matching(&self, tag: &str) -> Option<String> {
        let mut queue = self.queue.borrow_mut();
        let pos = queue.iter().position(|m| tag_of(m).as_deref() == Some(tag))?;
        queue.remove(pos)
    }

    /// Drop every queued message whose JSON `r` tag != `keep` (and anything that
    /// is not a tagged reply at all). Called at the **start** of each eval: a
    /// reply for a previous eval that already returned or timed out, plus any
    /// untagged page chatter, would otherwise sit in the queue forever (A2-05).
    /// Because evals are strictly sequential (one blocking eval at a time), every
    /// message present when a new eval begins is by definition stale.
    fn prune_stale(&self, keep: &str) {
        self.queue
            .borrow_mut()
            .retain(|m| tag_of(m).as_deref() == Some(keep));
    }

    /// Number of currently queued messages (test/observability surface).
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.queue.borrow().len()
    }
}

/// The JSON `r` (correlation) tag of a queued message, if it is a tagged reply.
fn tag_of(msg: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(msg)
        .ok()
        .and_then(|v| v.get("r").and_then(|r| r.as_str()).map(|s| s.to_string()))
}

/// A [`PageHost`] over the real GPUI WebView2 child host. Thin; **untested-live**
/// (there is no WebView2 in tests). See the module note on the main-thread /
/// message-pump constraint.
///
/// The host is held behind an [`Rc`] so the shell can keep one long-lived,
/// hidden WebView2 per resolver while building a fresh [`ResolverService`] (and
/// thus a fresh [`WebviewPageHost`]) on every resolve.
pub struct WebviewPageHost {
    host: Rc<crate::webview::WebviewHost>,
    inbox: IpcInbox,
    seq: Cell<u64>,
    /// Poll interval while waiting for an eval reply.
    poll: Duration,
    /// The webview's own child HWND, captured at construction. The eval message
    /// pump is restricted to this window tree so it never steals GPUI's own
    /// queued input/paint (A2-02). `0` = no webview HWND (pump is then a no-op).
    pump_hwnd: isize,
}

impl WebviewPageHost {
    /// Wrap a built WebView host plus the inbox its IPC handler feeds. The shell
    /// must have passed `Box::new(inbox.handler())` to `WebviewOpts::ipc` when it
    /// built `host`.
    pub fn new(host: crate::webview::WebviewHost, inbox: IpcInbox) -> Self {
        Self::shared(Rc::new(host), inbox)
    }

    /// Wrap a host already held behind an [`Rc`] (the shell's long-lived, hidden
    /// resolver host) plus its inbox.
    pub fn shared(host: Rc<crate::webview::WebviewHost>, inbox: IpcInbox) -> Self {
        let pump_hwnd = host.child_hwnd();
        Self {
            host,
            inbox,
            seq: Cell::new(0),
            poll: Duration::from_millis(20),
            pump_hwnd,
        }
    }
}

/// Deliver pending messages for **only the resolver webview's window tree**
/// (A2-02). This is a bounded implied-pump, not a general message loop.
///
/// ## Why it exists
/// WebView2 delivers its IPC callback on the thread's message loop, so when a
/// resolver blocks the GPUI main thread on [`WebviewPageHost::eval`] the reply
/// cannot arrive unless the loop is pumped here.
///
/// ## Why it is restricted (A2-02)
/// The original pump used `PeekMessageW(hwnd = 0)` — the **whole thread queue** —
/// and dispatched those messages mid-resolve, stealing GPUI's own queued input
/// and paint messages (and risking re-entry into GPUI's window proc). This
/// version pumps only `root` (the webview's own child HWND from
/// [`crate::webview::WebviewHost::child_hwnd`]) and that window's descendants,
/// enumerated with `EnumChildWindows`. A message for any HWND outside that set —
/// in particular GPUI's own top-level window — is never peeked or dispatched, so
/// it stays queued for GPUI. Bounded by both a message count and `deadline` so a
/// stuck resize loop cannot spin; a no-op off Windows.
///
/// **Untested-live** (no WebView2 in tests): if WebView2 turns out to route the
/// IPC reply through a window outside this tree (e.g. a message-only window),
/// the reply will time out honestly rather than be lost silently, and the fix is
/// to add that HWND to [`webview_hwnds`].
#[cfg(target_os = "windows")]
fn pump_messages(root: isize, deadline: Instant) {
    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
    }
    #[repr(C)]
    struct Msg {
        hwnd: isize,
        message: u32,
        w_param: usize,
        l_param: isize,
        time: u32,
        pt: Point,
        private: u32,
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn PeekMessageW(msg: *mut Msg, hwnd: isize, min: u32, max: u32, remove: u32) -> i32;
        fn TranslateMessage(msg: *const Msg) -> i32;
        fn DispatchMessageW(msg: *const Msg) -> isize;
    }
    const PM_REMOVE: u32 = 0x0001;
    // Never pump the whole thread queue: without a concrete webview HWND there
    // is no safe filter, so pump nothing rather than steal GPUI's messages.
    if root == 0 {
        return;
    }
    let mut msg: Msg = unsafe { std::mem::zeroed() };
    for hwnd in webview_hwnds(root) {
        let mut guard = 0;
        while guard < 256
            && Instant::now() < deadline
            && unsafe { PeekMessageW(&mut msg, hwnd, 0, 0, PM_REMOVE) } != 0
        {
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            guard += 1;
        }
    }
}

/// The webview's own child HWND plus every descendant HWND
/// (`EnumChildWindows` recursively enumerates descendants). This is the set of
/// windows whose messages the resolver pump is allowed to consume (A2-02).
#[cfg(target_os = "windows")]
fn webview_hwnds(root: isize) -> Vec<isize> {
    unsafe extern "system" fn collect(hwnd: isize, lparam: isize) -> i32 {
        // SAFETY: `lparam` is the `&mut Vec<isize>` we passed in below.
        let out = unsafe { &mut *(lparam as *mut Vec<isize>) };
        out.push(hwnd);
        1 // continue enumeration
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn EnumChildWindows(
            hwnd_parent: isize,
            cb: Option<unsafe extern "system" fn(isize, isize) -> i32>,
            lparam: isize,
        ) -> i32;
    }
    let mut hwnds = vec![root];
    unsafe {
        EnumChildWindows(root, Some(collect), &mut hwnds as *mut Vec<isize> as isize);
    }
    hwnds
}

#[cfg(not(target_os = "windows"))]
fn pump_messages(_root: isize, _deadline: Instant) {}

impl PageHost for WebviewPageHost {
    fn navigate(&mut self, url: &str) -> Result<(), String> {
        self.host.load_url(url)
    }

    fn eval(&mut self, js: &str, timeout: Duration) -> Result<String, String> {
        let tag = format!("__rh{}", self.seq.get().wrapping_add(1));
        self.seq.set(self.seq.get().wrapping_add(1));
        // Drop any reply left over from a previous eval that already returned or
        // timed out (plus untagged page chatter) before a new one starts — the
        // queue can only hold stale messages at this point (A2-05).
        self.inbox.prune_stale(&tag);
        let tag_lit = serde_json::to_string(&tag).unwrap_or_else(|_| "\"\"".to_string());
        // Wrap the expression so the value (or the thrown error) rides back over
        // the page->host IPC channel, tagged for correlation.
        let wrapped = format!(
            "(function(){{try{{var __v=({js});window.ipc.postMessage(JSON.stringify({{r:{tag_lit},v:__v}}));}}\
catch(__e){{try{{window.ipc.postMessage(JSON.stringify({{r:{tag_lit},e:String(__e)}}));}}catch(__x){{}}}}}})()"
        );
        self.host.eval(&wrapped)?;

        let start = Instant::now();
        loop {
            if let Some(msg) = self.inbox.take_matching(&tag) {
                let v: serde_json::Value =
                    serde_json::from_str(&msg).map_err(|e| format!("eval reply not JSON: {e}"))?;
                if let Some(err) = v.get("e").and_then(|e| e.as_str()) {
                    return Err(err.to_string());
                }
                let value = v.get("v").cloned().unwrap_or(serde_json::Value::Null);
                return serde_json::to_string(&value).map_err(|e| format!("eval encode: {e}"));
            }
            if start.elapsed() >= timeout {
                return Err(format!(
                    "webview eval timed out after {}ms (no IPC reply — message pump did not deliver it)",
                    timeout.as_millis()
                ));
            }
            // Pump ONLY this webview's window tree so the WebView2 IPC reply can
            // arrive, then yield the CPU briefly. Never GPUI's own messages (A2-02).
            let deadline = start + timeout;
            pump_messages(self.pump_hwnd, deadline);
            std::thread::sleep(self.poll);
        }
    }
}

// ---------------------------------------------------------------------------
// Core seam adapters
// ---------------------------------------------------------------------------

/// Adapts a [`PageHost`] to [`nepu::ResolverHost`].
pub struct NepuHost<'a, H: PageHost + ?Sized> {
    host: &'a mut H,
}

impl<'a, H: PageHost + ?Sized> NepuHost<'a, H> {
    pub fn new(host: &'a mut H) -> Self {
        Self { host }
    }
}

impl<H: PageHost + ?Sized> ResolverHost for NepuHost<'_, H> {
    fn navigate(&mut self, url: &str) -> Result<(), String> {
        self.host.navigate(url)
    }

    fn eval(&mut self, js: &str, timeout: Duration) -> Result<String, String> {
        self.host.eval(js, timeout)
    }
}

/// Default timeout for a single ad-hoc page eval (the `SeedProvider` seam has no
/// per-eval timeout argument).
const PAGE_EVAL_TIMEOUT: Duration = Duration::from_secs(10);

/// Adapts a [`PageHost`] to [`movy::SeedProvider`].
pub struct MovySeed<'a, H: PageHost + ?Sized> {
    host: &'a mut H,
}

impl<'a, H: PageHost + ?Sized> MovySeed<'a, H> {
    pub fn new(host: &'a mut H) -> Self {
        Self { host }
    }
}

impl<H: PageHost + ?Sized> SeedProvider for MovySeed<'_, H> {
    fn eval_js(&mut self, js: &str) -> Result<String, String> {
        self.host.eval(js, PAGE_EVAL_TIMEOUT)
    }

    fn navigate(&mut self, url: &str) -> Result<(), String> {
        self.host.navigate(url)
    }

    fn page_title(&mut self) -> Result<String, String> {
        self.host.title()
    }
}

/// A [`movy::LaneFetcher`] over a page transport ([`movy::SeedProvider`]). The
/// lane body is a base64 `mvm1` ciphertext, so it is decrypted with
/// [`movy::decrypt_mvm1`] using the same `seed` + `mediaId`.
pub struct MovyLaneFetcher<'a> {
    sp: &'a mut dyn SeedProvider,
}

impl<'a> MovyLaneFetcher<'a> {
    pub fn new(sp: &'a mut dyn SeedProvider) -> Self {
        Self { sp }
    }
}

impl LaneFetcher for MovyLaneFetcher<'_> {
    fn fetch_seed(&mut self, media_id: i64) -> Result<String, String> {
        let seed = movy::fetch_seed_via(self.sp, media_id)?;
        Ok(seed.value().to_string())
    }

    fn fetch_lane(
        &mut self,
        lane: &str,
        req: &MovyRequest,
        seed: &str,
    ) -> Result<Option<(Vec<MovySource>, Vec<MovySubtitle>)>, LaneError> {
        let url = movy::lane_url(lane, req, seed);
        let (status, body) = match movy::fetch_via_page(self.sp, &url, movy::REQ_TIMEOUT) {
            Ok(v) => v,
            Err(e) => return Err(LaneError::new(None, e)),
        };
        if status != 200 {
            return Err(LaneError::new(Some(status), format!("{lane}: HTTP {status}")));
        }
        let plain = movy::decrypt_mvm1(&body, seed, req.tmdb_id as u32)
            .map_err(|e| LaneError::new(None, format!("{lane}: {e}")))?;
        let (sources, subtitles) =
            movy::parse_sources(&plain).map_err(|e| LaneError::new(None, format!("{lane}: {e}")))?;
        if sources.is_empty() {
            Ok(None)
        } else {
            Ok(Some((sources, subtitles)))
        }
    }
}

// ---------------------------------------------------------------------------
// Speed recording seam
// ---------------------------------------------------------------------------

/// The `source_speed` operations the resolver needs, abstracted so this crate
/// does not have to name `rusqlite::Connection`. The shell implements it over its
/// SQLite connection by delegating to [`arbitration::load_all`] /
/// [`arbitration::upsert_sample`] / [`arbitration::mark_failure`].
pub trait SpeedDb {
    fn load_speeds(&self) -> Result<Vec<SourceSpeed>, String>;
    fn upsert_sample(&self, source: &str, lane: &str, measured_mib_s: f64, now: i64) -> Result<f64, String>;
    fn mark_failure(&self, source: &str, lane: &str, now: i64) -> Result<(), String>;
}

/// A [`SpeedDb`] with no history: an empty table (ranking falls back to priors)
/// and no-op writes. Suitable for tests and for a run before a DB exists.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoSpeeds;

impl SpeedDb for NoSpeeds {
    fn load_speeds(&self) -> Result<Vec<SourceSpeed>, String> {
        Ok(Vec::new())
    }
    fn upsert_sample(&self, _source: &str, _lane: &str, measured_mib_s: f64, _now: i64) -> Result<f64, String> {
        Ok(measured_mib_s)
    }
    fn mark_failure(&self, _source: &str, _lane: &str, _now: i64) -> Result<(), String> {
        Ok(())
    }
}

/// A [`SpeedDb`] over the real `%APPDATA%/media-hub/hub.db` `source_speed` table.
///
/// `galahub-gpui` has **no `rusqlite` dependency**, so this cannot hold a
/// `rusqlite::Connection` field. Instead each read opens the real hub.db through
/// [`galahub_core::db::open_read_only`] (type-inferred, so no `rusqlite` name is
/// needed) and delegates to [`arbitration::load_all`]. A read-only connection
/// cannot run `load_all`'s `ensure_schema` `CREATE TABLE`, so a missing/older
/// table falls back to the read-only-safe [`galahub_core::db::source_speeds`]
/// reader (empty = honest "not measured yet"). Ranking then uses the real
/// measured rows when present, else the seeded priors.
///
/// The two write paths ([`SpeedDb::upsert_sample`] / [`SpeedDb::mark_failure`])
/// honestly error: this shell holds hub.db read-only and has no write path for
/// the `source_speed` table (only `writes::history_upsert` / the gate, which do
/// not cover speeds). No measurement is ever silently dropped.
#[derive(Debug, Default, Clone, Copy)]
pub struct HubDbSpeeds;

impl HubDbSpeeds {
    pub fn new() -> Self {
        Self
    }
}

impl SpeedDb for HubDbSpeeds {
    fn load_speeds(&self) -> Result<Vec<SourceSpeed>, String> {
        let path = galahub_core::paths::default_db_path().map_err(|e| e.to_string())?;
        let conn = galahub_core::db::open_read_only(&path).map_err(|e| e.to_string())?;
        match arbitration::load_all(&conn) {
            Ok(rows) => Ok(rows),
            Err(_) => {
                // ensure_schema cannot CREATE on a read-only db; use the
                // read-only-safe reader (empty when the table is absent).
                let rows = galahub_core::db::source_speeds(&conn).map_err(|e| e.to_string())?;
                Ok(rows
                    .into_iter()
                    .map(|r| SourceSpeed {
                        source: r.source,
                        lane: r.lane,
                        ewma_mib_s: r.ewma_mib_s,
                        samples: r.samples,
                        last_probe: r.last_probe,
                        fail_until: r.fail_until,
                    })
                    .collect())
            }
        }
    }

    fn upsert_sample(&self, _source: &str, _lane: &str, _measured_mib_s: f64, _now: i64) -> Result<f64, String> {
        Err("speed recording is unavailable: galahub-gpui holds hub.db read-only and has no write path for source_speed".to_string())
    }

    fn mark_failure(&self, _source: &str, _lane: &str, _now: i64) -> Result<(), String> {
        Err("speed penalty is unavailable: galahub-gpui holds hub.db read-only and has no write path for source_speed".to_string())
    }
}

// ---------------------------------------------------------------------------
// Outcome + gathered candidate
// ---------------------------------------------------------------------------

/// The result of a resolve: the chosen playable manifest, or an honest list of
/// every source's failure.
#[derive(Debug, Clone, PartialEq)]
pub enum ResolveOutcome {
    Playable {
        url: String,
        headers: String,
        source: SourceKind,
        quality: Quality,
        /// Which source/lane served the winning candidate, e.g. `"cinejoy/polaris"`.
        resolved_from: String,
    },
    Failed {
        /// `(source, error)` for every attempted source, in attempt order,
        /// followed by any arbitration error.
        attempts: Vec<(String, String)>,
    },
}

/// One collected candidate plus the mpv header string that plays it.
#[derive(Debug, Clone, PartialEq)]
struct Gathered {
    candidate: Candidate,
    headers: String,
}

fn gathered(source: SourceKind, lane: &str, quality: Quality, url: &str, headers: &str) -> Gathered {
    Gathered {
        candidate: Candidate {
            source,
            lane: lane.to_string(),
            quality,
            url: url.to_string(),
            size_hint: None,
        },
        headers: headers.to_string(),
    }
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Parse a TMDB id from a caller-supplied identifier (numeric only, > 0).
fn parse_tmdb(id: Option<&str>) -> Option<i64> {
    id.and_then(|s| s.trim().parse::<i64>().ok()).filter(|n| *n > 0)
}

fn is_imdb(id: Option<&str>) -> bool {
    id.map(|s| s.trim().starts_with("tt")).unwrap_or(false)
}

// ---------------------------------------------------------------------------
// ResolverService
// ---------------------------------------------------------------------------

/// The high-level, async-free resolver orchestration. All methods are blocking;
/// drive them from a worker thread (Cinejoy is blocking HTTP) or the GPUI pump
/// context (the page hosts need the WebView2 message pump).
///
/// # KNOWN LIMITATION — the resolve freezes the GPUI UI (A2-01, assessed: not
/// fixable inside this module)
///
/// `shell.rs::resolve_and_play` calls [`ResolverService::resolve_movie`] /
/// [`resolve_episode`] **synchronously from a GPUI click/Enter listener**, on the
/// main thread. Every page step is a blocking [`PageHost::eval`] whose wait loop
/// is `pump_messages(...)` + `std::thread::sleep(20ms)`; the whole orchestration
/// therefore holds the main thread for the entire resolve. GPUI cannot repaint or
/// process input until it returns.
///
/// ## Why an off-thread resolve is not implemented here
/// `PageHost` implementations wrap `wry::WebView`, which is `!Send`/`!Sync` (it
/// shares the window message pump), so a host cannot be moved to a worker thread
/// — `ResolverService` and its `Box<dyn PageHost>` fields are correspondingly
/// `!Send`. The eval wait cannot be driven "across frames" from inside this module
/// either: [`orchestrate`](ResolverService::orchestrate) is a straight-line
/// synchronous function that consumes a `Result` from each step, and the caller
/// (shell) also blocks on a single `Result`. There is no safe, non-faked
/// off-thread path that fits entirely inside `resolver_host.rs` / `webview.rs`
/// with the current public signatures.
///
/// ## Measured / reasoned eval count per resolve
/// Code-derived (no WebView2 in tests, so **not** live-measured): Cinejoy is
/// HTTP-only = **0 page evals**. Movy runs a `navigate` plus a **poll loop** of
/// `window.__movyPoll` evals that repeats until the seed/JSON is ready, plus one
/// eval per lane walked (each capped at `REQ_TIMEOUT`). NEPU runs `navigate` +
/// a readiness poll loop + `browse` + `resolve` evals, each capped by the NEPU
/// `Timeouts`. A Cinejoy→Movy→NEPU resolve is therefore on the order of **dozens
/// of blocking evals**, each up to `PAGE_EVAL_TIMEOUT` (10 s), before the
/// arbitration winner is even ranked and played.
///
/// ## Recommended fix (requires a shell change — not in this module's allowlist)
/// Move the HTTP-bound stages (Cinejoy `resolve_query`, and the Movy/NEPU page
/// steps that do not touch the WebView) to `cx.background_spawn`, and drive the
/// WebView2-only evals as a small state machine stepped from a GPUI timer so the
/// main thread returns between evals. Lowering `PAGE_EVAL_TIMEOUT` and surfacing
/// the existing `resolving` flag as a busy state are the cheap interim mitigations
/// (shell-side). Tracked here so the freeze is documented rather than hidden.
pub struct ResolverService {
    /// A page host for NEPU (its `ResolverHost`). `None` disables NEPU.
    pub nepu_host: Option<Box<dyn PageHost>>,
    /// The `SeedProvider` page host for Movy.
    pub movy_seed_host: Option<Box<dyn PageHost>>,
    /// The `LaneFetcher` page host for Movy (must be independent of the seed
    /// host — see the module note).
    pub movy_lane_host: Option<Box<dyn PageHost>>,
    /// NEPU base URL (`scheme://host`); defaults to [`nepu::DEFAULT_DOMAIN`].
    pub nepu_base: String,
    /// NEPU resolve/browse timeouts.
    pub timeouts: Timeouts,
    /// Optional wall-clock budget for a Movy lane walk (`None` = Movy default).
    pub movy_budget: Option<Duration>,
    /// Optional measured-speed store for arbitration.
    pub speeds: Option<Box<dyn SpeedDb>>,
}

impl Default for ResolverService {
    fn default() -> Self {
        Self {
            nepu_host: None,
            movy_seed_host: None,
            movy_lane_host: None,
            nepu_base: nepu::DEFAULT_DOMAIN.to_string(),
            timeouts: Timeouts::default(),
            movy_budget: None,
            speeds: None,
        }
    }
}

impl ResolverService {
    /// Resolve a movie by title. Tries Cinejoy, then Movy, then NEPU, collecting
    /// every candidate and ranking them.
    ///
    /// `tmdb_or_imdb` is a numeric TMDB id or an `tt...` IMDb id. Movy requires a
    /// numeric TMDB id — an IMDb-only (or `None`) identifier yields an honest
    /// Movy-attempt error.
    pub fn resolve_movie(&mut self, query: &str, tmdb_or_imdb: Option<&str>) -> ResolveOutcome {
        let q = query.to_string();
        let id = tmdb_or_imdb.map(|s| s.to_string());
        self.orchestrate(
            |s| s.try_cinejoy_movie(&q, id.as_deref()),
            |s| s.try_movy_movie(&q, id.as_deref()),
            |s| s.try_nepu_movie(&q),
        )
    }

    /// Resolve a TV episode. Tries Cinejoy (series), then Movy, then NEPU.
    ///
    /// Movy needs a numeric TMDB id, which this signature does not carry, so the
    /// Movy attempt reports an honest "needs a tmdb id" error.
    pub fn resolve_episode(&mut self, show: &str, season: u32, episode: u32) -> ResolveOutcome {
        let s = show.to_string();
        self.orchestrate(
            |svc| svc.try_cinejoy_episode(&s, season, episode),
            |svc| svc.try_movy_episode(&s, season, episode),
            |svc| svc.try_nepu_episode(&s, season, episode),
        )
    }

    /// Probe the given candidate and record the outcome through the speed store
    /// (a measured sample on success, a 10-minute penalty on failure). Mirrors
    /// [`arbitration::probe_and_record`] over the [`SpeedDb`] seam.
    ///
    /// A **successful** probe is always `Ok(measured)` — a speed store that
    /// cannot persist (e.g. the read-only [`HubDbSpeeds`]) must never turn a good
    /// measurement into a probe failure (A2-04). Because this signature cannot
    /// also carry the persist note, the persist failure is dropped here; use
    /// [`ResolverService::probe_top_recorded`] to observe it.
    pub fn probe_top(
        &self,
        fetcher: &dyn arbitration::RangeFetcher,
        candidate: &Candidate,
        now: i64,
        max_bytes: usize,
    ) -> Result<f64, String> {
        self.probe_top_recorded(fetcher, candidate, now, max_bytes).0
    }

    /// Like [`ResolverService::probe_top`] but also returns a best-effort
    /// *recording* note as the second tuple element, so a persist failure is
    /// surfaced without being confused with a probe failure (A2-04).
    ///
    /// * First element — the probe outcome: `Ok(speed)` for a successful probe
    ///   **regardless of whether the measurement could be recorded**, `Err(msg)`
    ///   for a genuinely failed probe.
    /// * Second element — `Some(note)` when the speed write (sample or failure
    ///   penalty) errored, else `None`.
    ///
    /// `probe_top` keeps the original `Result<f64, String>` signature and drops
    /// this note, since it cannot carry it.
    pub fn probe_top_recorded(
        &self,
        fetcher: &dyn arbitration::RangeFetcher,
        candidate: &Candidate,
        now: i64,
        max_bytes: usize,
    ) -> (Result<f64, String>, Option<String>) {
        match arbitration::probe_speed(fetcher, &candidate.url, max_bytes) {
            Ok(speed) => {
                let note = match &self.speeds {
                    Some(db) => db
                        .upsert_sample(candidate.source.as_str(), &candidate.lane, speed, now)
                        .err()
                        .map(|e| {
                            format!("measured {speed:.3} MiB/s but could not record it: {e}")
                        }),
                    None => None,
                };
                (Ok(speed), note)
            }
            Err(e) => {
                let note = match &self.speeds {
                    Some(db) => db
                        .mark_failure(candidate.source.as_str(), &candidate.lane, now)
                        .err()
                        .map(|m| {
                            format!(
                                "the probe failed and its failure penalty could not be recorded: {m}"
                            )
                        }),
                    None => None,
                };
                // Report the real probe error, never the persist error (A2-04).
                (Err(e), note)
            }
        }
    }

    /// Build a [`Candidate`] for the winning playable of `outcome`, so a caller
    /// can hand it straight to [`ResolverService::probe_top`].
    pub fn top_candidate(outcome: &ResolveOutcome) -> Option<Candidate> {
        match outcome {
            ResolveOutcome::Playable { url, source, quality, resolved_from, .. } => {
                let lane = resolved_from
                    .split_once('/')
                    .map(|(_, l)| l.to_string())
                    .unwrap_or_default();
                Some(Candidate {
                    source: source.clone(),
                    lane,
                    quality: *quality,
                    url: url.clone(),
                    size_hint: None,
                })
            }
            ResolveOutcome::Failed { .. } => None,
        }
    }

    // -- orchestration ------------------------------------------------------

    /// Run the three source closures **in order** (Cinejoy -> Movy -> NEPU),
    /// collect every candidate and rank. Kept generic so it is directly testable
    /// with scripted sources and observable call order.
    fn orchestrate<FA, FB, FC>(&mut self, cinejoy: FA, movy: FB, nepu: FC) -> ResolveOutcome
    where
        FA: FnOnce(&mut Self) -> Result<Vec<Gathered>, String>,
        FB: FnOnce(&mut Self) -> Result<Vec<Gathered>, String>,
        FC: FnOnce(&mut Self) -> Result<Vec<Gathered>, String>,
    {
        let mut gathered: Vec<Gathered> = Vec::new();
        let mut attempts: Vec<(String, String)> = Vec::new();

        match cinejoy(&mut *self) {
            Ok(v) => gathered.extend(v),
            Err(e) => attempts.push(("cinejoy".to_string(), e)),
        }
        match movy(&mut *self) {
            Ok(v) => gathered.extend(v),
            Err(e) => attempts.push(("movy".to_string(), e)),
        }
        match nepu(&mut *self) {
            Ok(v) => gathered.extend(v),
            Err(e) => attempts.push(("nepu".to_string(), e)),
        }

        self.rank(gathered, attempts)
    }

    /// Rank the gathered candidates (quality first, >=1080p floor, NEPU last,
    /// fastest lane within a bucket) and pick the winner, or report every
    /// attempted source's error plus any arbitration error.
    fn rank(&self, gathered: Vec<Gathered>, mut attempts: Vec<(String, String)>) -> ResolveOutcome {
        if gathered.is_empty() {
            return ResolveOutcome::Failed { attempts };
        }
        let candidates: Vec<Candidate> = gathered.iter().map(|g| g.candidate.clone()).collect();
        let speeds = self.speeds_for(&candidates, &mut attempts);
        match arbitration::rank_candidates(&candidates, &speeds, now_secs()) {
            Ok(ranked) => {
                // No non-test `expect`: a core change that returned an empty
                // ranking (or a candidate not among the gathered set) must be an
                // honest `Failed`, never a panic on a UI path (A2-03).
                let Some(top) = ranked.into_iter().next() else {
                    attempts.push((
                        "arbitration".to_string(),
                        "rank_candidates returned Ok with no candidate".to_string(),
                    ));
                    return ResolveOutcome::Failed { attempts };
                };
                match gathered.iter().find(|g| g.candidate == top) {
                    Some(g) => ResolveOutcome::Playable {
                        url: g.candidate.url.clone(),
                        headers: g.headers.clone(),
                        source: g.candidate.source.clone(),
                        quality: g.candidate.quality,
                        resolved_from: format!("{}/{}", g.candidate.source.as_str(), g.candidate.lane),
                    },
                    None => {
                        attempts.push((
                            "arbitration".to_string(),
                            "rank_candidates chose a candidate that was not among the gathered set"
                                .to_string(),
                        ));
                        ResolveOutcome::Failed { attempts }
                    }
                }
            }
            Err(e) => {
                attempts.push(("arbitration".to_string(), e.to_string()));
                ResolveOutcome::Failed { attempts }
            }
        }
    }

    /// The speed rows to rank with: the measured table when the store has data,
    /// else the seeded priors ([`arbitration::prior_mib_s`]) for each candidate.
    fn speeds_for(&self, candidates: &[Candidate], attempts: &mut Vec<(String, String)>) -> Vec<SourceSpeed> {
        if let Some(db) = &self.speeds {
            match db.load_speeds() {
                Ok(rows) if !rows.is_empty() => return rows,
                Ok(_) => {}
                Err(e) => attempts.push(("speeds".to_string(), e)),
            }
        }
        prior_rows(candidates)
    }

    // -- Cinejoy (HTTP-only) ------------------------------------------------

    fn try_cinejoy_movie(&mut self, query: &str, id: Option<&str>) -> Result<Vec<Gathered>, String> {
        let q = cinejoy::CinejoyQuery {
            title: query.to_string(),
            media_type: "movie".to_string(),
            tmdb: if parse_tmdb(id).is_some() {
                id.unwrap_or("").trim().to_string()
            } else {
                String::new()
            },
            imdb: if is_imdb(id) { id.unwrap_or("").trim().to_string() } else { String::new() },
            ..Default::default()
        };
        let r = cinejoy::resolve_query(&q)?;
        Ok(vec![cinejoy_gathered(&r)])
    }

    fn try_cinejoy_episode(&mut self, show: &str, season: u32, episode: u32) -> Result<Vec<Gathered>, String> {
        let q = cinejoy::CinejoyQuery {
            title: show.to_string(),
            media_type: "series".to_string(),
            season: season.to_string(),
            episode: episode.to_string(),
            ..Default::default()
        };
        let r = cinejoy::resolve_query(&q)?;
        Ok(vec![cinejoy_gathered(&r)])
    }

    // -- Movy (page transport) ----------------------------------------------

    fn try_movy_movie(&mut self, query: &str, id: Option<&str>) -> Result<Vec<Gathered>, String> {
        let tmdb = parse_tmdb(id).ok_or_else(|| "movy: a numeric tmdb id is required".to_string())?;
        let req = MovyRequest {
            tmdb_id: tmdb,
            media_type: Some("movie".to_string()),
            title: Some(query.to_string()),
            imdb_id: if is_imdb(id) { id.map(|s| s.trim().to_string()) } else { None },
            ..Default::default()
        };
        self.movy_resolve(&req)
    }

    fn try_movy_episode(&mut self, show: &str, season: u32, episode: u32) -> Result<Vec<Gathered>, String> {
        let req = MovyRequest {
            tmdb_id: 0,
            media_type: Some("tv".to_string()),
            title: Some(show.to_string()),
            season: Some(season as i64),
            episode: Some(episode as i64),
            ..Default::default()
        };
        if req.tmdb_id <= 0 {
            return Err("movy: an episode resolve needs a numeric tmdb id; none was provided".to_string());
        }
        self.movy_resolve(&req)
    }

    fn movy_resolve(&mut self, req: &MovyRequest) -> Result<Vec<Gathered>, String> {
        let budget = self.movy_budget;
        let (seed_host, lane_host) = match (self.movy_seed_host.as_mut(), self.movy_lane_host.as_mut()) {
            (Some(a), Some(b)) => (a, b),
            _ => return Err("movy: no page host configured".to_string()),
        };
        let mut lane_seed = MovySeed::new(lane_host.as_mut());
        let mut lf = MovyLaneFetcher::new(&mut lane_seed);
        let mut sp = MovySeed::new(seed_host.as_mut());
        let p = movy::resolve_title(&mut sp, &mut lf, req, budget)?;
        let quality = Quality::from_label(&p.quality).unwrap_or(Quality::Hd1080);
        Ok(vec![gathered(SourceKind::Movy, &p.resolved.lane, quality, &p.url, &p.headers)])
    }

    // -- NEPU (page transport) ----------------------------------------------

    fn try_nepu_movie(&mut self, query: &str) -> Result<Vec<Gathered>, String> {
        let base = self.nepu_base.clone();
        let to = self.timeouts.clone();
        let host = self
            .nepu_host
            .as_mut()
            .ok_or_else(|| "nepu: no page host configured".to_string())?;
        let mut nh = NepuHost::new(host.as_mut());

        let listing = nepu::search_with(&mut nh, query, &base, &to)?;
        let item = listing
            .items
            .first()
            .ok_or_else(|| format!("nepu: search for '{query}' returned no items"))?;
        let page_url = item.href.clone();
        let detail = nepu::browse_with(&mut nh, &page_url, &to)?;
        let stream = detail
            .streams
            .first()
            .ok_or_else(|| format!("nepu: detail page {page_url} exposed no stream"))?;
        let stream_id = stream.stream_id.clone();
        let label = stream.label.clone();

        let resolved = nepu::resolve_with(&mut nh, &stream_id, &page_url, &to)?;
        let quality = Quality::from_label(&label).unwrap_or(Quality::Hd1080);
        let headers = nepu::mpv_header_fields(&resolved.referer);
        Ok(vec![gathered(
            SourceKind::Nepu,
            nepu::RESOLVER_LABEL,
            quality,
            &resolved.m3u8_url,
            &headers,
        )])
    }

    fn try_nepu_episode(&mut self, show: &str, season: u32, episode: u32) -> Result<Vec<Gathered>, String> {
        let base = self.nepu_base.clone();
        let to = self.timeouts.clone();
        let host = self
            .nepu_host
            .as_mut()
            .ok_or_else(|| "nepu: no page host configured".to_string())?;
        let mut nh = NepuHost::new(host.as_mut());

        let listing = nepu::search_with(&mut nh, show, &base, &to)?;
        let item = listing
            .items
            .first()
            .ok_or_else(|| format!("nepu: search for '{show}' returned no items"))?;
        let series_url = item.href.clone();
        let series = nepu::browse_with(&mut nh, &series_url, &to)?;

        let season_page = series
            .seasons
            .iter()
            .find(|s| s.number == season)
            .ok_or_else(|| format!("nepu: {series_url} has no season {season}"))?;
        let ep = season_page
            .episodes
            .iter()
            .find(|e| e.episode == episode)
            .ok_or_else(|| format!("nepu: season {season} has no episode {episode}"))?;
        let ep_url = if ep.href.is_empty() { series_url.clone() } else { ep.href.clone() };

        let ep_page = nepu::browse_with(&mut nh, &ep_url, &to)?;
        let stream = ep_page
            .streams
            .first()
            .or_else(|| series.streams.first())
            .ok_or_else(|| format!("nepu: episode page {ep_url} exposed no stream"))?;
        let stream_id = stream.stream_id.clone();
        let label = stream.label.clone();

        let resolved = nepu::resolve_with(&mut nh, &stream_id, &ep_url, &to)?;
        let quality = Quality::from_label(&label).unwrap_or(Quality::Hd1080);
        let headers = nepu::mpv_header_fields(&resolved.referer);
        Ok(vec![gathered(
            SourceKind::Nepu,
            nepu::RESOLVER_LABEL,
            quality,
            &resolved.m3u8_url,
            &headers,
        )])
    }
}

/// Build a candidate from a Cinejoy resolve. Cinejoy does not report an explicit
/// quality, so it is parsed from the playlist URL (e.g. `.../1080p.m3u8`) and
/// defaults to 1080p — the tier the CDN serves.
fn cinejoy_gathered(r: &cinejoy::CinejoyResolved) -> Gathered {
    let quality = Quality::from_label(&r.playlist).unwrap_or(Quality::Hd1080);
    gathered(
        SourceKind::Cinejoy,
        &r.server,
        quality,
        &r.playlist,
        &cinejoy::mpv_header_fields(),
    )
}

/// Synthetic prior speed rows (one per candidate lane) used when no measured
/// history exists.
fn prior_rows(candidates: &[Candidate]) -> Vec<SourceSpeed> {
    candidates
        .iter()
        .map(|c| SourceSpeed {
            source: c.source.as_str().to_string(),
            lane: c.lane.clone(),
            ewma_mib_s: arbitration::prior_mib_s(&c.source),
            samples: 1,
            last_probe: 0,
            fail_until: 0,
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Tests — pure; fake page hosts / scripted sources; never the network.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// A scripted [`PageHost`]: records navigations + evals and replays queued
    /// eval results in order.
    struct FakeHost {
        navigated: Vec<String>,
        evals: Vec<String>,
        replies: VecDeque<Result<String, String>>,
        title: String,
    }

    impl FakeHost {
        fn new() -> Self {
            Self {
                navigated: Vec::new(),
                evals: Vec::new(),
                replies: VecDeque::new(),
                title: "Fake".to_string(),
            }
        }
        fn reply(mut self, r: Result<String, String>) -> Self {
            self.replies.push_back(r);
            self
        }
    }

    impl PageHost for FakeHost {
        fn navigate(&mut self, url: &str) -> Result<(), String> {
            self.navigated.push(url.to_string());
            Ok(())
        }
        fn eval(&mut self, js: &str, _timeout: Duration) -> Result<String, String> {
            self.evals.push(js.to_string());
            self.replies.pop_front().unwrap_or(Ok("null".to_string()))
        }
        fn title(&mut self) -> Result<String, String> {
            Ok(self.title.clone())
        }
    }

    fn cand(source: SourceKind, lane: &str, quality: Quality, url: &str) -> Candidate {
        Candidate {
            source,
            lane: lane.to_string(),
            quality,
            url: url.to_string(),
            size_hint: None,
        }
    }

    fn g(c: Candidate, headers: &str) -> Gathered {
        Gathered {
            candidate: c,
            headers: headers.to_string(),
        }
    }

    // ---- trait adapters ---------------------------------------------------

    #[test]
    fn nepu_host_forwards_navigate_and_eval() {
        let mut host = FakeHost::new().reply(Ok("2".to_string()));
        let mut nh = NepuHost::new(&mut host);
        ResolverHost::navigate(&mut nh, "https://nepu.us/movies").unwrap();
        let out = ResolverHost::eval(&mut nh, "1+1", Duration::from_secs(1)).unwrap();
        assert_eq!(out, "2");
        assert_eq!(host.navigated, vec!["https://nepu.us/movies"]);
        assert_eq!(host.evals, vec!["1+1"]);
    }

    #[test]
    fn movy_seed_forwards_all_three_methods() {
        let mut host = FakeHost::new().reply(Ok("\"ok\"".to_string()));
        host.title = "Movy".to_string();
        let mut sp = MovySeed::new(&mut host);
        sp.navigate("https://www.movy.sc").unwrap();
        assert_eq!(sp.eval_js("window.__movyReady()").unwrap(), "\"ok\"");
        assert_eq!(sp.page_title().unwrap(), "Movy");
        assert_eq!(host.navigated, vec!["https://www.movy.sc"]);
        assert_eq!(host.evals, vec!["window.__movyReady()"]);
    }

    // ---- orchestration / ranking ------------------------------------------

    /// Record the order the three sources were attempted.
    fn order_of(svc: &mut ResolverService) -> (ResolveOutcome, Vec<String>) {
        let order = RefCell::new(Vec::new());
        let out = svc.orchestrate(
            |_s| {
                order.borrow_mut().push("cinejoy".to_string());
                Ok(vec![])
            },
            |_s| {
                order.borrow_mut().push("movy".to_string());
                Ok(vec![])
            },
            |_s| {
                order.borrow_mut().push("nepu".to_string());
                Ok(vec![])
            },
        );
        (out, order.into_inner())
    }

    #[test]
    fn attempts_run_cinejoy_then_movy_then_nepu() {
        let mut svc = ResolverService::default();
        let (_out, order) = order_of(&mut svc);
        assert_eq!(order, vec!["cinejoy", "movy", "nepu"]);
    }

    #[test]
    fn ordering_is_preserved_even_when_the_first_source_errors() {
        let mut svc = ResolverService::default();
        let order = RefCell::new(Vec::new());
        let _ = svc.orchestrate(
            |_s| {
                order.borrow_mut().push("cinejoy".to_string());
                Err("cinejoy down".to_string())
            },
            |_s| {
                order.borrow_mut().push("movy".to_string());
                Err("movy blocked".to_string())
            },
            |_s| {
                order.borrow_mut().push("nepu".to_string());
                Err("nepu challenge".to_string())
            },
        );
        assert_eq!(*order.borrow(), vec!["cinejoy", "movy", "nepu"]);
    }

    #[test]
    fn all_fail_reports_every_attempt_error_in_order() {
        let mut svc = ResolverService::default();
        let out = svc.orchestrate(
            |_s| Err("cinejoy: HTTP 502".to_string()),
            |_s| Err("movy: needs tmdb id".to_string()),
            |_s| Err("nepu: cf challenge".to_string()),
        );
        match out {
            ResolveOutcome::Failed { attempts } => {
                assert_eq!(
                    attempts,
                    vec![
                        ("cinejoy".to_string(), "cinejoy: HTTP 502".to_string()),
                        ("movy".to_string(), "movy: needs tmdb id".to_string()),
                        ("nepu".to_string(), "nepu: cf challenge".to_string()),
                    ]
                );
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn quality_first_beats_a_faster_lower_bucket() {
        let mut svc = ResolverService::default();
        let out = svc.orchestrate(
            |_s| Ok(vec![g(cand(SourceKind::Cinejoy, "polaris", Quality::Hd1080, "hls://hd"), "ref")]),
            |_s| Ok(vec![g(cand(SourceKind::Movy, "miami", Quality::Uhd2160, "hls://4k"), "ref4k")]),
            |_s| Err("nepu skipped".to_string()),
        );
        match out {
            ResolveOutcome::Playable { url, source, quality, headers, .. } => {
                assert_eq!(url, "hls://4k");
                assert_eq!(source, SourceKind::Movy);
                assert_eq!(quality, Quality::Uhd2160);
                assert_eq!(headers, "ref4k");
            }
            other => panic!("expected Playable, got {other:?}"),
        }
    }

    #[test]
    fn nepu_is_last_within_a_quality_bucket() {
        let mut svc = ResolverService::default();
        // NEPU prior (0.57) is far slower than cinejoy (4.8); also it is NEPU.
        // Source order in the closures is NEPU then Cinejoy; ranking must still
        // put Cinejoy first (NEPU never outranks a non-NEPU in-bucket).
        let out = svc.orchestrate(
            |_s| Ok(vec![g(cand(SourceKind::Nepu, nepu::RESOLVER_LABEL, Quality::Hd1080, "hls://n"), "nref")]),
            |_s| Err("movy skipped".to_string()),
            |_s| Ok(vec![g(cand(SourceKind::Cinejoy, "polaris", Quality::Hd1080, "hls://c"), "cref")]),
        );
        match out {
            ResolveOutcome::Playable { source, url, .. } => {
                assert_eq!(source, SourceKind::Cinejoy);
                assert_eq!(url, "hls://c");
            }
            other => panic!("expected Playable, got {other:?}"),
        }
    }

    #[test]
    fn nepu_only_fallback_returns_playable_with_nepu_last() {
        let mut svc = ResolverService::default();
        let out = svc.orchestrate(
            |_s| Err("cinejoy: sealed scheme rotated".to_string()),
            |_s| Err("movy: no lane returned sources".to_string()),
            |_s| Ok(vec![g(cand(SourceKind::Nepu, nepu::RESOLVER_LABEL, Quality::Hd1080, "hls://nepu"), "nepuref")]),
        );
        match out {
            ResolveOutcome::Playable { source, url, headers, resolved_from, quality } => {
                assert_eq!(source, SourceKind::Nepu);
                assert_eq!(url, "hls://nepu");
                assert_eq!(headers, "nepuref");
                assert_eq!(quality, Quality::Hd1080);
                assert_eq!(resolved_from, "nepu/nepu-resolver");
            }
            other => panic!("expected Playable, got {other:?}"),
        }
    }

    #[test]
    fn below_1080p_only_fails_with_arbitration_error() {
        let mut svc = ResolverService::default();
        let out = svc.orchestrate(
            |_s| Ok(vec![g(cand(SourceKind::Cinejoy, "polaris", Quality::Hd720, "hls://720"), "ref")]),
            |_s| Ok(vec![g(cand(SourceKind::Movy, "miami", Quality::Sd, "hls://480"), "ref2")]),
            |_s| Err("nepu skipped".to_string()),
        );
        match out {
            ResolveOutcome::Failed { attempts } => {
                assert!(attempts.iter().any(|(s, _)| s == "nepu"));
                let (s, msg) = attempts
                    .iter()
                    .find(|(s, _)| s == "arbitration")
                    .expect("arbitration error present");
                assert_eq!(s, "arbitration");
                assert!(msg.contains("no 1080p source found"), "{msg}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn headers_and_url_map_from_the_winning_candidate() {
        let mut svc = ResolverService::default();
        let out = svc.orchestrate(
            |_s| Ok(vec![g(cand(SourceKind::Cinejoy, "light", Quality::Hd1080, "hls://cinejoy"), "hdr-cinejoy")]),
            |_s| Ok(vec![g(cand(SourceKind::Movy, "miami", Quality::Hd1080, "hls://movy"), "hdr-movy")]),
            |_s| Err("nepu skipped".to_string()),
        );
        // Cinejoy prior (4.8) > Movy prior (4.7): Cinejoy wins.
        match out {
            ResolveOutcome::Playable { url, headers, source, resolved_from, .. } => {
                assert_eq!(url, "hls://cinejoy");
                assert_eq!(headers, "hdr-cinejoy");
                assert_eq!(source, SourceKind::Cinejoy);
                assert_eq!(resolved_from, "cinejoy/light");
            }
            other => panic!("expected Playable, got {other:?}"),
        }
    }

    #[test]
    fn top_candidate_reconstructs_the_playable() {
        let out = ResolveOutcome::Playable {
            url: "hls://x".to_string(),
            headers: "hdr".to_string(),
            source: SourceKind::Cinejoy,
            quality: Quality::Hd1080,
            resolved_from: "cinejoy/light".to_string(),
        };
        let c = ResolverService::top_candidate(&out).unwrap();
        assert_eq!(c.source, SourceKind::Cinejoy);
        assert_eq!(c.lane, "light");
        assert_eq!(c.url, "hls://x");
    }

    // ---- speed store seam -------------------------------------------------

    #[derive(Default)]
    struct FakeSpeeds {
        rows: Vec<SourceSpeed>,
        upserts: RefCell<Vec<(String, String, f64)>>,
        failures: RefCell<Vec<(String, String)>>,
        load_err: Option<String>,
    }

    impl SpeedDb for FakeSpeeds {
        fn load_speeds(&self) -> Result<Vec<SourceSpeed>, String> {
            match &self.load_err {
                Some(e) => Err(e.clone()),
                None => Ok(self.rows.clone()),
            }
        }
        fn upsert_sample(&self, source: &str, lane: &str, measured_mib_s: f64, _now: i64) -> Result<f64, String> {
            self.upserts
                .borrow_mut()
                .push((source.to_string(), lane.to_string(), measured_mib_s));
            Ok(measured_mib_s)
        }
        fn mark_failure(&self, source: &str, lane: &str, _now: i64) -> Result<(), String> {
            self.failures
                .borrow_mut()
                .push((source.to_string(), lane.to_string()));
            Ok(())
        }
    }

    fn speed_row(source: &str, lane: &str, ewma: f64) -> SourceSpeed {
        SourceSpeed {
            source: source.to_string(),
            lane: lane.to_string(),
            ewma_mib_s: ewma,
            samples: 5,
            last_probe: 1,
            fail_until: 0,
        }
    }

    #[test]
    fn measured_speeds_can_flip_the_prior_order() {
        let mut svc = ResolverService::default();
        svc.speeds = Some(Box::new(FakeSpeeds {
            rows: vec![speed_row("cinejoy", "polaris", 1.0), speed_row("movy", "miami", 9.0)],
            ..Default::default()
        }));
        let out = svc.orchestrate(
            |_s| Ok(vec![g(cand(SourceKind::Cinejoy, "polaris", Quality::Hd1080, "hls://c"), "cref")]),
            |_s| Ok(vec![g(cand(SourceKind::Movy, "miami", Quality::Hd1080, "hls://m"), "mref")]),
            |_s| Err("nepu skipped".to_string()),
        );
        match out {
            ResolveOutcome::Playable { source, url, .. } => {
                assert_eq!(source, SourceKind::Movy);
                assert_eq!(url, "hls://m");
            }
            other => panic!("expected Playable, got {other:?}"),
        }
    }

    #[test]
    fn speeds_load_error_falls_back_to_priors() {
        let mut svc = ResolverService::default();
        svc.speeds = Some(Box::new(FakeSpeeds {
            load_err: Some("db locked".to_string()),
            ..Default::default()
        }));
        let out = svc.orchestrate(
            |_s| Ok(vec![g(cand(SourceKind::Cinejoy, "polaris", Quality::Hd1080, "hls://c"), "cref")]),
            |_s| Err("movy skipped".to_string()),
            |_s| Err("nepu skipped".to_string()),
        );
        // Still resolves (priors); the load error is not fatal.
        assert!(matches!(out, ResolveOutcome::Playable { .. }));
    }

    struct OkFetcher;
    impl arbitration::RangeFetcher for OkFetcher {
        fn fetch_range(&self, _url: &str, max_bytes: usize) -> Result<arbitration::Probe, String> {
            Ok(arbitration::Probe {
                bytes: max_bytes as u64,
                elapsed: Duration::from_secs(1),
            })
        }
    }

    struct BadFetcher;
    impl arbitration::RangeFetcher for BadFetcher {
        fn fetch_range(&self, _url: &str, _max: usize) -> Result<arbitration::Probe, String> {
            Err("HTTP 429".to_string())
        }
    }

    /// A [`SpeedDb`] that shares its records with the test via an `Rc`.
    struct SharedSpeeds(Rc<FakeSpeeds>);
    impl SpeedDb for SharedSpeeds {
        fn load_speeds(&self) -> Result<Vec<SourceSpeed>, String> {
            self.0.load_speeds()
        }
        fn upsert_sample(&self, s: &str, l: &str, m: f64, n: i64) -> Result<f64, String> {
            self.0.upsert_sample(s, l, m, n)
        }
        fn mark_failure(&self, s: &str, l: &str, n: i64) -> Result<(), String> {
            self.0.mark_failure(s, l, n)
        }
    }

    #[test]
    fn probe_top_records_success_through_the_speed_store() {
        let shared = Rc::new(FakeSpeeds::default());
        let mut svc = ResolverService::default();
        svc.speeds = Some(Box::new(SharedSpeeds(shared.clone())));
        let cd = cand(SourceKind::Movy, "miami", Quality::Hd1080, "hls://m");
        let s = svc.probe_top(&OkFetcher, &cd, 100, arbitration::PROBE_BYTES).unwrap();
        assert!(s > 0.0);
        assert_eq!(shared.upserts.borrow().len(), 1);
        assert_eq!(shared.upserts.borrow()[0].0, "movy");
        assert_eq!(shared.upserts.borrow()[0].1, "miami");
    }

    #[test]
    fn probe_top_penalises_on_failure() {
        let shared = Rc::new(FakeSpeeds::default());
        let mut svc = ResolverService::default();
        svc.speeds = Some(Box::new(SharedSpeeds(shared.clone())));
        let cd = cand(SourceKind::Movy, "miami", Quality::Hd1080, "hls://m");
        assert!(svc.probe_top(&BadFetcher, &cd, 100, arbitration::PROBE_BYTES).is_err());
        assert_eq!(shared.failures.borrow().len(), 1);
        assert_eq!(shared.failures.borrow()[0], ("movy".to_string(), "miami".to_string()));
    }

    // ---- IPC inbox --------------------------------------------------------

    #[test]
    fn ipc_inbox_matches_by_tag_and_ignores_others() {
        let inbox = IpcInbox::new();
        let handler = inbox.handler();
        handler("not json".to_string());
        handler(r#"{"r":"__rh9","v":"other"}"#.to_string());
        handler(r#"{"r":"__rh1","v":"hello"}"#.to_string());
        assert_eq!(inbox.take_matching("__rh1"), Some(r#"{"r":"__rh1","v":"hello"}"#.to_string()));
        assert_eq!(inbox.take_matching("__rh9"), Some(r#"{"r":"__rh9","v":"other"}"#.to_string()));
        assert_eq!(inbox.take_matching("__rh2"), None);
    }

    #[test]
    fn decode_json_string_unwraps_and_tolerates_plain() {
        assert_eq!(decode_json_string("\"Movy - watch\""), "Movy - watch");
        assert_eq!(decode_json_string("bare"), "bare");
        assert_eq!(decode_json_string("\"\""), "");
    }

    // ---- IPC inbox bounding / stale drain (A2-05) -------------------------

    #[test]
    fn ipc_inbox_drops_the_oldest_when_over_cap() {
        let inbox = IpcInbox::new();
        let handler = inbox.handler();
        for i in 0..(IPC_INBOX_CAP + 44) {
            handler(format!("{{\"r\":\"__rh{i}\",\"v\":{i}}}"));
        }
        assert_eq!(inbox.len(), IPC_INBOX_CAP, "queue is capped, never unbounded");
        // The oldest 44 were dropped; the newest survive.
        assert_eq!(inbox.take_matching("__rh0"), None);
        assert!(inbox.take_matching(&format!("__rh{}", IPC_INBOX_CAP + 43)).is_some());
        assert_eq!(inbox.len(), IPC_INBOX_CAP - 1);
    }

    #[test]
    fn ipc_inbox_prune_stale_drains_everything_at_eval_start() {
        let inbox = IpcInbox::new();
        let handler = inbox.handler();
        handler(r#"{"r":"__rh1","v":"late reply from a timed-out eval"}"#.to_string());
        handler("untagged window.ipc chatter".to_string());
        // The fresh tag of the eval about to start matches nothing queued, so
        // every pre-existing message is stale and must be dropped.
        inbox.prune_stale("__rh2");
        assert_eq!(inbox.len(), 0, "stale reply + chatter drained before the new eval");
    }

    #[test]
    fn ipc_inbox_prune_stale_keeps_only_the_named_tag() {
        let inbox = IpcInbox::new();
        let handler = inbox.handler();
        handler(r#"{"r":"__rh1","v":1}"#.to_string());
        handler(r#"{"r":"__rh2","v":2}"#.to_string());
        handler("not json".to_string());
        inbox.prune_stale("__rh2");
        assert_eq!(inbox.len(), 1);
        assert!(inbox.take_matching("__rh2").is_some());
        assert_eq!(inbox.take_matching("__rh1"), None);
    }

    // ---- probe_top persist handling (A2-04) -------------------------------

    #[test]
    fn probe_top_reports_success_even_when_persist_fails() {
        let mut svc = ResolverService::default();
        // HubDbSpeeds is read-only: upsert_sample always errors.
        svc.speeds = Some(Box::new(HubDbSpeeds::new()));
        let cd = cand(SourceKind::Movy, "miami", Quality::Hd1080, "hls://m");
        let (res, note) = svc.probe_top_recorded(&OkFetcher, &cd, 100, arbitration::PROBE_BYTES);
        assert!(res.is_ok(), "a good measurement must not look like a failed probe: {res:?}");
        assert!(res.unwrap() > 0.0);
        let note = note.expect("the persist failure must be surfaced as a note");
        assert!(note.contains("could not record"), "{note}");
        // The signature-compatible API still returns Ok for the same success.
        assert!(svc.probe_top(&OkFetcher, &cd, 100, arbitration::PROBE_BYTES).is_ok());
    }

    #[test]
    fn probe_top_reports_the_probe_error_even_when_penalty_persist_fails() {
        let mut svc = ResolverService::default();
        svc.speeds = Some(Box::new(HubDbSpeeds::new()));
        let cd = cand(SourceKind::Movy, "miami", Quality::Hd1080, "hls://m");
        let (res, note) = svc.probe_top_recorded(&BadFetcher, &cd, 100, arbitration::PROBE_BYTES);
        let e = res.expect_err("the probe genuinely failed");
        assert!(e.contains("429"), "the real probe error must survive, got {e}");
        assert!(note.unwrap().contains("could not be recorded"));
    }

    // ---- rank invariant without panics (A2-03) ----------------------------

    #[test]
    fn rank_of_an_empty_gather_is_failed_not_a_panic() {
        let svc = ResolverService::default();
        let out = svc.rank(vec![], vec![("cinejoy".to_string(), "down".to_string())]);
        match out {
            ResolveOutcome::Failed { attempts } => {
                assert_eq!(attempts[0], ("cinejoy".to_string(), "down".to_string()));
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }
}
