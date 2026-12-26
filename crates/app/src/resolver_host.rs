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
//! ([`PageBridge`] + [`ResolverPump`]) behind a single small, object-safe
//! [`PageHost`] trait,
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
//! ## Threading — the UI thread never blocks (A2-01/A2-02)
//!
//! [`crate::webview::WebviewHost`] wraps a single-owner `wry::WebView`, which on
//! Windows is `!Send`/`!Sync` and **must be created on the GPUI main thread**.
//! Rather than block that thread while a page eval waits (the old design froze
//! the window for the whole resolve), the transport is split in two:
//!
//! * [`ResolverPump`] owns the hidden hosts on the main thread and drains a
//!   request queue **without blocking**, issuing each eval through
//!   [`crate::webview::WebviewHost::eval_with_callback`] (WebView2's async
//!   `evaluate_script_with_callback`). WebView2 invokes the reply closure on that
//!   same thread when its message loop next dispatches.
//! * [`PageBridge`] is the `Send` half a resolver **worker thread** drives: it
//!   sends a request to the pump and blocks *the worker* (never the UI) on a
//!   one-shot reply channel, bounded by the caller's `timeout` (an honest error
//!   on timeout).
//!
//! The shell drains the pump from a short GPUI timer while a resolve is in flight,
//! so the main thread keeps repainting and processing input throughout. The
//! `evaluate_script_with_callback` reply path is **untested-live** (there is no
//! WebView2 in tests); the bridge/pump queueing, timeout and tag logic are unit
//! tested with a fake pump.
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

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use galahub_core::arbitration::{self, Candidate, Quality, SourceKind, SourceSpeed};
use galahub_core::cinejoy;
use galahub_core::movy::{self, LaneError, LaneFetcher, MovyRequest, MovySource, MovySubtitle, SeedProvider};
use galahub_core::nepu::{self, ResolverHost, Timeouts};

// ---------------------------------------------------------------------------
// Domain-override rewrites (prefs `sources.<name>.domain`)
// ---------------------------------------------------------------------------

/// The build's default host (no scheme) for each source with a real domain.
/// Mirrors the shell's [`crate::shell::source_default_domain`] and the core base
/// constants ([`nepu::DEFAULT_DOMAIN`], [`movy::SITE`]). Kept here so the
/// resolver can rewrite a just-built URL without depending on the shell.
pub const NEPU_DEFAULT_HOST: &str = "nepu.us";
pub const MOVY_DEFAULT_HOST: &str = "www.movy.sc";
pub const CINEJOY_DEFAULT_HOST: &str = "cinejoy.pk";

/// Rewrite a URL whose host is `default_host` (no scheme) to `override_host`,
/// preserving the scheme, path and query. Only the *known* default host is
/// rewritten, and only at a host boundary (`://nepu.us` is rewritten, but
/// `://nepu.us.example.com` and any other host are left untouched). A missing,
/// blank or whitespace-only override returns `url` unchanged, and a trailing
/// slash (plus a redundant scheme) on the override is normalised away. Pure.
pub fn rewrite_host(url: &str, default_host: &str, override_host: Option<&str>) -> String {
    let host = match override_host.map(str::trim).filter(|h| !h.is_empty()) {
        Some(h) => {
            let h = h.trim_end_matches('/');
            h.strip_prefix("https://")
                .or_else(|| h.strip_prefix("http://"))
                .unwrap_or(h)
        }
        None => return url.to_string(),
    };
    let marker = format!("://{default_host}");
    match url.find(&marker) {
        Some(i) => {
            let head = &url[..i + 3]; // through "scheme://"
            let tail = &url[i + 3 + default_host.len()..];
            // Only swap at a real host boundary: end of string, a path, port or
            // query. `://nepu.us.evil` (tail ".evil") is a different host.
            if tail.is_empty() || tail.starts_with('/') || tail.starts_with(':') || tail.starts_with('?') {
                format!("{head}{host}{tail}")
            } else {
                url.to_string()
            }
        }
        None => url.to_string(),
    }
}

/// Load the prefs file once and normalise the three override values (trimmed,
/// empty -> `None`). Pure over a [`crate::prefs::Prefs`].
fn prefs_override(prefs: &crate::prefs::Prefs, name: &str) -> Option<String> {
    prefs
        .source_domain(name)
        .map(|d| d.trim().to_string())
        .filter(|d| !d.is_empty())
}

/// The per-source domain overrides a resolve honours. Empty means "use the
/// build default". Prefs (`gpui-prefs.json` `sources.<name>.domain`) win; for
/// NEPU only, the legacy hub.db setting `nepu_domain_override` is the fallback
/// when prefs carries none (the shell holds hub.db read-only, so this is a
/// read).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DomainOverrides {
    pub nepu: Option<String>,
    pub movy: Option<String>,
    pub cinejoy: Option<String>,
}

impl DomainOverrides {
    /// No overrides — every source keeps its build default.
    pub fn none() -> Self {
        Self::default()
    }

    /// Build from the GPUI prefs (and the hub.db NEPU fallback). Reads the
    /// prefs file fresh, so it always reflects the newest autofetch/manual save
    /// — the resolver service is built per resolve, so a saved override is
    /// picked up on the very next one.
    pub fn load() -> Self {
        let prefs = crate::prefs::Prefs::load();
        let nepu = prefs_override(&prefs, "nepu").or_else(hub_db_nepu_override);
        Self {
            nepu,
            movy: prefs_override(&prefs, "movy"),
            cinejoy: prefs_override(&prefs, "cinejoy"),
        }
    }

    /// The NEPU base URL to resolve against: rewrite the build default base when
    /// an override is set.
    pub fn nepu_base(&self, build_base: &str) -> String {
        rewrite_host(build_base, NEPU_DEFAULT_HOST, self.nepu.as_deref())
    }

    /// The Movy site URL to prepare the page host at.
    pub fn movy_site(&self) -> String {
        rewrite_host(movy::SITE, MOVY_DEFAULT_HOST, self.movy.as_deref())
    }

    /// Rewrite any NEPU URL (a href from a browsed page, an episode link) onto
    /// the override host when one is set.
    pub fn nepu_url(&self, url: &str) -> String {
        rewrite_host(url, NEPU_DEFAULT_HOST, self.nepu.as_deref())
    }
}

/// The legacy hub.db `nepu_domain_override` setting, normalised to a bare host,
/// or `None` when unset (or hub.db is unreadable). Read-only.
fn hub_db_nepu_override() -> Option<String> {
    let path = galahub_core::paths::default_db_path().ok()?;
    let conn = galahub_core::db::open_read_only(&path).ok()?;
    let raw = galahub_core::db::settings_get(&conn, "nepu_domain_override").ok().flatten()?;
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    // A stored value may carry a scheme; keep only the host.
    Some(
        raw.trim_end_matches('/')
            .strip_prefix("https://")
            .or_else(|| raw.trim_end_matches('/').strip_prefix("http://"))
            .unwrap_or(raw.trim_end_matches('/'))
            .to_string(),
    )
}


// ---------------------------------------------------------------------------
// PageHost — the small object-safe transport seam
// ---------------------------------------------------------------------------

/// The minimal browser-page transport the resolvers need: navigate the hidden
/// resolver page and evaluate JS in it. Object-safe so the [`ResolverService`]
/// can hold `Box<dyn PageHost>`.
pub trait PageHost: Send {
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
// IpcInbox — retained page→host message collector
// ---------------------------------------------------------------------------

/// Shared channel for page→host messages sent by a page with
/// `window.ipc.postMessage(...)`. The shell wires [`IpcInbox::handler`] into
/// [`crate::webview::WebviewOpts::ipc`]. It is **no longer on the eval path**
/// (evals reply through [`ResolverPump`]'s `evaluate_script_with_callback`
/// closure, not IPC); it remains as a bounded collector for any page-initiated
/// IPC and for its tests.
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

// ---------------------------------------------------------------------------
// PageBridge + ResolverPump — the non-blocking transport (A2-01/A2-02)
// ---------------------------------------------------------------------------

/// Which hidden resolver page a request targets. NEPU gets two hosts (one for
/// the Discover catalog + resolves, one dedicated to the Anime catalog so the two
/// catalog tabs never serialize on a single shared page); Movy needs two (seed +
/// lane) by design; Cinejoy needs none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostId {
    Nepu,
    /// A second NEPU page host dedicated to the Anime catalog tab. It shares the
    /// same browser process (and thus Cloudflare clearance) as [`HostId::Nepu`],
    /// but is its own tab, so an Anime browse runs in parallel with a Discover
    /// browse/resolve instead of being rejected by the shared gate.
    NepuAnime,
    MovySeed,
    MovyLane,
}

/// A request from a resolver worker thread to the main-thread [`ResolverPump`].
/// The `reply` sender is a one-shot channel that carries the page result back to
/// the (blocked) worker; the pump never blocks on it.
pub(crate) enum HostRequest {
    Navigate {
        host: HostId,
        url: String,
        reply: Sender<Result<(), String>>,
    },
    Eval {
        host: HostId,
        tag: u64,
        js: String,
        reply: Sender<EvalReply>,
    },
}

/// A tagged eval reply. The tag correlates a reply with the request that made
/// it (a mismatched reply is an honest error, never a wrong value).
#[derive(Debug, Clone)]
pub struct EvalReply {
    pub tag: u64,
    pub result: Result<String, String>,
}

/// The `Send` half of the page transport (A2-01): the resolvers drive this from
/// a worker thread, which blocks on a one-shot reply channel — **never the UI
/// thread**. Built from a [`ResolverPump`]; holds only channel senders plus a tag
/// counter, so `Box<dyn PageHost>` (= `Box<PageBridge>`) is `Send`.
pub struct PageBridge {
    host: HostId,
    tx: Sender<HostRequest>,
    seq: AtomicU64,
    /// Timeout for a `navigate` (there is no per-call timeout on that seam).
    nav_timeout: Duration,
}

impl PageBridge {
    /// A bridge over `tx` targeting `host`.
    pub fn new(host: HostId, tx: Sender<HostRequest>) -> Self {
        Self {
            host,
            tx,
            seq: AtomicU64::new(1),
            nav_timeout: Duration::from_secs(15),
        }
    }

    /// The host this bridge drives.
    pub fn host(&self) -> HostId {
        self.host
    }
}

impl PageHost for PageBridge {
    fn navigate(&mut self, url: &str) -> Result<(), String> {
        let (rtx, rrx) = mpsc::channel();
        self.tx
            .send(HostRequest::Navigate {
                host: self.host,
                url: url.to_string(),
                reply: rtx,
            })
            .map_err(|_| "resolver pump is not running".to_string())?;
        match rrx.recv_timeout(self.nav_timeout) {
            Ok(r) => r,
            Err(mpsc::RecvTimeoutError::Timeout) => Err(format!(
                "resolver navigate timed out after {}ms",
                self.nav_timeout.as_millis()
            )),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err("resolver pump dropped the navigate request".to_string())
            }
        }
    }

    fn eval(&mut self, js: &str, timeout: Duration) -> Result<String, String> {
        let tag = self.seq.fetch_add(1, Ordering::Relaxed);
        let (rtx, rrx) = mpsc::channel();
        self.tx
            .send(HostRequest::Eval {
                host: self.host,
                tag,
                js: js.to_string(),
                reply: rtx,
            })
            .map_err(|_| "resolver pump is not running".to_string())?;
        match rrx.recv_timeout(timeout) {
            Ok(reply) if reply.tag == tag => reply.result,
            Ok(_) => Err("resolver eval reply tag mismatch".to_string()),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(format!(
                "resolver eval timed out after {}ms (no reply delivered)",
                timeout.as_millis()
            )),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err("resolver pump dropped the eval request".to_string())
            }
        }
    }
}

/// The main-thread pump that owns the hidden resolver WebView2 hosts and
/// drains the [`HostRequest`] queue **without blocking** (A2-01/A2-02).
///
/// The shell calls [`ResolverPump::drain`] from a short GPUI timer while a
/// resolve is in flight. Each eval is issued with
/// [`crate::webview::WebviewHost::eval_with_callback`]; WebView2 invokes the
/// reply closure on this same thread when its message loop next dispatches, and
/// the closure forwards the parsed result to the waiting worker. Because the
/// pump never waits, GPUI keeps repainting and processing input throughout.
///
/// `!Send` (owns `Rc<WebviewHost>`): keep it in the main-thread view and reach it
/// only through `cx`/`this.update`.
pub struct ResolverPump {
    nepu: Rc<crate::webview::WebviewHost>,
    nepu_anime: Rc<crate::webview::WebviewHost>,
    movy_seed: Rc<crate::webview::WebviewHost>,
    movy_lane: Rc<crate::webview::WebviewHost>,
    // Kept alive so the page→host IPC handlers (wired into `WebviewOpts::ipc`)
    // stay valid; not otherwise used by the eval path.
    _nepu_inbox: IpcInbox,
    _nepu_anime_inbox: IpcInbox,
    _movy_seed_inbox: IpcInbox,
    _movy_lane_inbox: IpcInbox,
    tx: Sender<HostRequest>,
    rx: Receiver<HostRequest>,
}

impl ResolverPump {
    /// Assemble the pump from the hidden hosts (plus their IPC inboxes).
    pub fn new(
        nepu: Rc<crate::webview::WebviewHost>,
        nepu_anime: Rc<crate::webview::WebviewHost>,
        movy_seed: Rc<crate::webview::WebviewHost>,
        movy_lane: Rc<crate::webview::WebviewHost>,
        nepu_inbox: IpcInbox,
        nepu_anime_inbox: IpcInbox,
        movy_seed_inbox: IpcInbox,
        movy_lane_inbox: IpcInbox,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            nepu,
            nepu_anime,
            movy_seed,
            movy_lane,
            _nepu_inbox: nepu_inbox,
            _nepu_anime_inbox: nepu_anime_inbox,
            _movy_seed_inbox: movy_seed_inbox,
            _movy_lane_inbox: movy_lane_inbox,
            tx,
            rx,
        }
    }

    /// A fresh [`PageBridge`] for `host`, to hand to a [`ResolverService`] on a
    /// worker thread.
    pub fn bridge(&self, host: HostId) -> PageBridge {
        PageBridge::new(host, self.tx.clone())
    }

    fn host(&self, id: HostId) -> &Rc<crate::webview::WebviewHost> {
        match id {
            HostId::Nepu => &self.nepu,
            HostId::NepuAnime => &self.nepu_anime,
            HostId::MovySeed => &self.movy_seed,
            HostId::MovyLane => &self.movy_lane,
        }
    }

    /// Handle every queued request **without blocking**, returning how many were
    /// serviced. An eval is *issued* here; its reply arrives later through the
    /// WebView2 callback (on this thread), which forwards it to the worker.
    pub fn drain(&self) -> usize {
        let mut handled = 0;
        loop {
            match self.rx.try_recv() {
                Ok(req) => {
                    self.handle(req);
                    handled += 1;
                }
                Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
            }
        }
        handled
    }

    fn handle(&self, req: HostRequest) {
        match req {
            HostRequest::Navigate { host, url, reply } => {
                let _ = reply.send(self.host(host).load_url(&url));
            }
            HostRequest::Eval { host, tag, js, reply } => {
                // Keep a second sender so a *synchronous* queueing failure can be
                // surfaced immediately (the callback would otherwise never fire).
                let fail = reply.clone();
                let wrapped = eval_wrapper(&js);
                let result = self.host(host).eval_with_callback(&wrapped, move |raw| {
                    let _ = reply.send(EvalReply {
                        tag,
                        result: decode_eval_reply(&raw),
                    });
                });
                if let Err(e) = result {
                    let _ = fail.send(EvalReply { tag, result: Err(e) });
                }
            }
        }
    }
}

/// Wrap a JS expression so it **returns** (never throws past the webview) a
/// `{v}` value or `{e}` error object. WebView2's async eval serializes the return
/// value to JSON; a `try/catch` keeps a thrown exception as a real payload even
/// on WebView2 versions that drop exceptions.
fn eval_wrapper(js: &str) -> String {
    format!("(function(){{try{{return {{v:({js})}};}}catch(__e){{return {{e:String(__e)}};}}}})()")
}

/// Turn the JSON the webview returns for an [`eval_wrapper`] result into the
/// `ResolverHost::eval` contract: the JSON of the value, or an honest error. An
/// empty string means the webview produced no result (an exception it swallowed,
/// or a page that was not ready) — reported honestly, never as `null`.
fn decode_eval_reply(raw: &str) -> Result<String, String> {
    match serde_json::from_str::<serde_json::Value>(raw) {
        Ok(v) => {
            if let Some(err) = v.get("e").and_then(|e| e.as_str()) {
                return Err(err.to_string());
            }
            let value = v.get("v").cloned().unwrap_or(serde_json::Value::Null);
            serde_json::to_string(&value).map_err(|e| format!("eval encode: {e}"))
        }
        Err(_) if raw.is_empty() => Err(
            "eval produced no result (the webview swallowed a page error, or the page was not ready)"
                .to_string(),
        ),
        Err(_) => Err(format!("eval reply not JSON: {raw}")),
    }
}

/// One-resolve-at-a-time gate: the "a second click must not start a duplicate
/// resolve" guard, pulled out of the UI listener so it is unit-testable. Pure.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ResolveGate {
    running: bool,
}

impl ResolveGate {
    pub fn new() -> Self {
        Self::default()
    }

    /// `true` and marks running on the first call; `false` while a resolve is
    /// already in flight (the caller must then do nothing).
    pub fn begin(&mut self) -> bool {
        if self.running {
            false
        } else {
            self.running = true;
            true
        }
    }

    /// Clear the gate when a resolve finishes (success or failure).
    pub fn finish(&mut self) {
        self.running = false;
    }

    pub fn is_running(&self) -> bool {
        self.running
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

/// Navigate a Movy lane host off `about:blank` to the live site
/// ([`movy::SITE`]) and wait for the Cloudflare interstitial to clear, so the
/// host's subsequent lane `fetch()` runs from the `movy.sc` origin instead of
/// `about:blank`. Parity with the live-verified probe (`crates/probe`
/// `probe_movy`), which prepares both the seed and lane hosts; the seed host is
/// prepared inside [`movy::resolve_title`]. Pure over the [`PageHost`] seam.
fn prepare_movy_lane_host(host: &mut dyn PageHost, site: &str) -> Result<(), String> {
    let mut sp = MovySeed::new(host);
    movy::prepare_site(&mut sp, site, movy::READY_TIMEOUT)
}

/// Collapse a duplicated NEPU stream label to one half. NEPU's `__nepuBrowse`
/// builds `label` from the button's `Source:`/`Available:` text joined with the
/// JS separator `" · "`, so when both fields read the same value the app shows
/// the doubled text (`"Full HD · Full HD"`). When the label is exactly two
/// halves that match after trimming, the half is returned once; otherwise the
/// trimmed label is returned unchanged. Pure; core `nepu.rs` (the JS + parser)
/// is out of scope.
pub fn dedupe_stream_label(label: &str) -> String {
    let parts: Vec<&str> = label.split('·').map(str::trim).collect();
    if parts.len() == 2 && !parts[0].is_empty() && parts[0] == parts[1] {
        parts[0].to_string()
    } else {
        label.trim().to_string()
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

/// The high-level, async-free resolver orchestration. All methods are blocking —
/// but they now block a **worker thread**, never the UI thread.
///
/// # Threading model — the UI thread never blocks (A2-01/A2-02)
///
/// Each page host is a [`PageBridge`]: on a call it sends a request to the
/// main-thread [`ResolverPump`] and blocks *this* (worker) thread on a one-shot
/// reply channel with a timeout. The pump is drained from a short GPUI timer on
/// the main thread and issues each eval through
/// [`crate::webview::WebviewHost::eval_with_callback`]; WebView2 delivers the
/// reply on the main thread when its message loop next runs, and the pump
/// forwards it to the blocked worker. So [`ResolverService::resolve_movie`] /
/// [`resolve_episode`] are driven from `cx.background_spawn` (Cinejoy's blocking
/// HTTP included) and the window keeps repainting and answering input throughout.
///
/// ## Eval count per resolve (code-derived; not live-measured)
/// Cinejoy is HTTP-only = **0 page evals**. Movy runs a `navigate` plus a poll
/// loop of evals until the seed is ready, plus one eval per lane walked (each
/// capped at `REQ_TIMEOUT`). NEPU runs `navigate` + a readiness poll + `browse` +
/// `resolve` evals. A Cinejoy→Movy→NEPU resolve is therefore on the order of
/// dozens of evals — but each now blocks only the worker, bounded by the caller's
/// `timeout` (an honest error on timeout), never the UI.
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
    /// Per-source domain overrides (prefs `sources.<name>.domain`, plus the
    /// hub.db NEPU fallback). Empty = build defaults. Applied at the start of
    /// every resolve so a saved autofetch/manual override is honoured on the
    /// next one.
    pub overrides: DomainOverrides,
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
            overrides: DomainOverrides::none(),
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
        self.resolve_episode_with_id(show, season, episode, None)
    }

    /// [`ResolverService::resolve_episode`] plus an optional numeric TMDB (or
    /// `tt…` IMDb) id, so Movy can resolve the episode too instead of reporting
    /// "needs a numeric tmdb id".
    pub fn resolve_episode_with_id(
        &mut self,
        show: &str,
        season: u32,
        episode: u32,
        tmdb_or_imdb: Option<&str>,
    ) -> ResolveOutcome {
        let s = show.to_string();
        let id = tmdb_or_imdb.map(|x| x.to_string());
        self.orchestrate(
            |svc| svc.try_cinejoy_episode(&s, season, episode),
            |svc| svc.try_movy_episode(&s, season, episode, id.as_deref()),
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
        let r = cinejoy::resolve_query_with_origin(&q, self.overrides.cinejoy.as_deref())?;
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
        let r = cinejoy::resolve_query_with_origin(&q, self.overrides.cinejoy.as_deref())?;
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

    fn try_movy_episode(
        &mut self,
        show: &str,
        season: u32,
        episode: u32,
        id: Option<&str>,
    ) -> Result<Vec<Gathered>, String> {
        let tmdb = parse_tmdb(id).ok_or_else(|| {
            "movy: an episode resolve needs a numeric tmdb id; none was provided".to_string()
        })?;
        let req = MovyRequest {
            tmdb_id: tmdb,
            media_type: Some("tv".to_string()),
            title: Some(show.to_string()),
            season: Some(season as i64),
            episode: Some(episode as i64),
            imdb_id: if is_imdb(id) { id.map(|s| s.trim().to_string()) } else { None },
            ..Default::default()
        };
        self.movy_resolve(&req)
    }

    fn movy_resolve(&mut self, req: &MovyRequest) -> Result<Vec<Gathered>, String> {
        let budget = self.movy_budget;
        let (seed_host, lane_host) = match (self.movy_seed_host.as_mut(), self.movy_lane_host.as_mut()) {
            (Some(a), Some(b)) => (a, b),
            _ => return Err("movy: no page host configured".to_string()),
        };
        // Navigate the lane host off `about:blank` to the live site first: a lane
        // fetch runs from the lane host's origin, so an unprepared host would
        // `fetch()` from `about:blank`. This mirrors the live-verified probe
        // (`crates/probe` `probe_movy`), which prepares both hosts; the seed host
        // is prepared inside `movy::resolve_title`.
        let site = self.overrides.movy_site();
        eprintln!("[resolve] movy site host: {site}");
        prepare_movy_lane_host(lane_host.as_mut(), &site)?;
        let mut lane_seed = MovySeed::new(lane_host.as_mut());
        let mut lf = MovyLaneFetcher::new(&mut lane_seed);
        let mut sp = MovySeed::new(seed_host.as_mut());
        let p = movy::resolve_title_with_site(&mut sp, &mut lf, req, budget, &site)?;
        let quality = Quality::from_label(&p.quality).unwrap_or(Quality::Hd1080);
        Ok(vec![gathered(SourceKind::Movy, &p.resolved.lane, quality, &p.url, &p.headers)])
    }

    // -- NEPU (page transport) ----------------------------------------------

    fn try_nepu_movie(&mut self, query: &str) -> Result<Vec<Gathered>, String> {
        let base = self.overrides.nepu_base(&self.nepu_base);
        eprintln!("[resolve] nepu base host: {base}");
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
        let page_url = self.overrides.nepu_url(&item.href);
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
        let base = self.overrides.nepu_base(&self.nepu_base);
        eprintln!("[resolve] nepu base host: {base}");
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
        let series_url = self.overrides.nepu_url(&item.href);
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
        let ep_url = if ep.href.is_empty() {
            series_url.clone()
        } else {
            self.overrides.nepu_url(&ep.href)
        };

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

    // -- NEPU catalog browse / play-from-page (TV & Anime tabs) --------------

    /// Browse a NEPU listing or detail page through the NEPU page host — the
    /// same off-screen WebView2 host the movie resolver uses. Used by the
    /// TV/Anime catalog tabs to load `/shows` or `/anime`. Blocking; drive it
    /// from `cx.background_spawn` over a [`PageBridge`].
    pub fn nepu_browse(&mut self, url: &str) -> Result<nepu::NepuPage, String> {
        let url = self.overrides.nepu_url(url);
        eprintln!("[resolve] nepu browse host: {url}");
        let to = self.timeouts.clone();
        let host = self
            .nepu_host
            .as_mut()
            .ok_or_else(|| "nepu: no page host configured".to_string())?;
        let mut nh = NepuHost::new(host.as_mut());
        let t0 = std::time::Instant::now();
        let r = nepu::browse_with(&mut nh, &url, &to);
        eprintln!(
            "[resolve] nepu browse {} in {:.2}s",
            if r.is_ok() { "ok" } else { "failed" },
            t0.elapsed().as_secs_f64()
        );
        r
    }

    /// Resolve a playable NEPU stream starting from a known page URL (a catalog
    /// card's href): browse the page; if it exposes a stream, resolve the first;
    /// if it is a SERIES page, descend to the first episode's own page and
    /// resolve there. Returns the fresh manifest + the mpv header string, or an
    /// honest error. Blocking; drive it from `cx.background_spawn`.
    pub fn nepu_play_from_page(&mut self, page_url: &str) -> Result<NepuPlayable, String> {
        let page_url = self.overrides.nepu_url(page_url);
        let to = self.timeouts.clone();
        let host = self
            .nepu_host
            .as_mut()
            .ok_or_else(|| "nepu: no page host configured".to_string())?;
        let mut nh = NepuHost::new(host.as_mut());

        let page = nepu::browse_with(&mut nh, &page_url, &to)?;
        let page_title = page.title.clone();

        // A detail page exposing a stream id: resolve it directly.
        if let Some(stream) = page.streams.first() {
            let sid = stream.stream_id.clone();
            let label = dedupe_stream_label(&stream.label);
            let resolved = nepu::resolve_with(&mut nh, &sid, &page_url, &to)?;
            return Ok(NepuPlayable {
                url: resolved.m3u8_url,
                headers: nepu::mpv_header_fields(&resolved.referer),
                label,
                page_title,
            });
        }

        // A series page: descend to the first episode that has its own page.
        let ep = page
            .seasons
            .iter()
            .flat_map(|s| s.episodes.iter())
            .find(|e| !e.href.trim().is_empty())
            .cloned()
            .ok_or_else(|| format!("nepu: {page_url} exposed no stream and no episodes"))?;
        let ep_url = self.overrides.nepu_url(&ep.href);
        let ep_page = nepu::browse_with(&mut nh, &ep_url, &to)?;
        let stream = ep_page
            .streams
            .first()
            .or_else(|| page.streams.first())
            .ok_or_else(|| format!("nepu: episode page {ep_url} exposed no stream"))?;
        let sid = stream.stream_id.clone();
        let label = if stream.label.is_empty() {
            ep.title.clone()
        } else {
            dedupe_stream_label(&stream.label)
        };
        let resolved = nepu::resolve_with(&mut nh, &sid, &ep_url, &to)?;
        Ok(NepuPlayable {
            url: resolved.m3u8_url,
            headers: nepu::mpv_header_fields(&resolved.referer),
            label,
            page_title,
        })
    }

    /// Search the NEPU catalog by query (`GET /search/<query>`) through the NEPU
    /// page host — the same host the catalog browse uses. The page's cards are
    /// parsed in Rust ([`nepu::search_page_with`], with the page's own structured
    /// `__nepuBrowse()` parser as a fallback). Blocking; drive from
    /// `cx.background_spawn`.
    pub fn nepu_search(&mut self, query: &str, base: &str) -> Result<nepu::NepuPage, String> {
        let base = self.overrides.nepu_base(base);
        eprintln!("[resolve] nepu search base host: {base}");
        let to = self.timeouts.clone();
        let host = self
            .nepu_host
            .as_mut()
            .ok_or_else(|| "nepu: no page host configured".to_string())?;
        let mut nh = NepuHost::new(host.as_mut());
        nepu::search_page_with(&mut nh, query, &base, &to)
    }

    /// Resolve a specific NEPU stream id (a detail page's "Streams" entry) into a
    /// fresh playable manifest. Blocking; drive it from `cx.background_spawn`.
    pub fn nepu_play_stream(
        &mut self,
        stream_id: &str,
        page_url: &str,
        label: &str,
    ) -> Result<NepuPlayable, String> {
        let page_url = self.overrides.nepu_url(page_url);
        let to = self.timeouts.clone();
        let host = self
            .nepu_host
            .as_mut()
            .ok_or_else(|| "nepu: no page host configured".to_string())?;
        let mut nh = NepuHost::new(host.as_mut());
        let resolved = nepu::resolve_with(&mut nh, stream_id, &page_url, &to)?;
        Ok(NepuPlayable {
            url: resolved.m3u8_url,
            headers: nepu::mpv_header_fields(&resolved.referer),
            label: if label.trim().is_empty() {
                stream_id.to_string()
            } else {
                dedupe_stream_label(label)
            },
            page_title: String::new(),
        })
    }
}

/// A playable NEPU stream resolved straight from a catalog/detail page URL
/// (see [`ResolverService::nepu_play_from_page`]).
#[derive(Debug, Clone, PartialEq)]
pub struct NepuPlayable {
    /// The fresh, signed manifest URL to hand mpv.
    pub url: String,
    /// The mpv `http-header-fields` string ([`nepu::mpv_header_fields`]).
    pub headers: String,
    /// The stream's own label (e.g. `Full HD`).
    pub label: String,
    /// The browsed page's own title (for the now-playing label).
    pub page_title: String,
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
        &cinejoy::mpv_header_fields_for(&r.referer),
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
    fn nepu_search_parses_the_search_page_html() {
        let html = r#"<div class="list-movie"><a class="list-media" href="/movie/a">A</a><div class="list-caption"><a class="list-title" href="/movie/a">Alpha</a><div class="list-year">2020</div></div><div class="list-media-attr"><div class="quality">HD</div><div class="imdb"><span>7.1</span></div></div></div>"#;
        let host = FakeHost::new()
            .reply(Ok(r#"{"ready":true,"blocked":false,"kind":"","title":"","href":""}"#.to_string()))
            .reply(Ok(serde_json::to_string(html).unwrap()));
        let mut svc = ResolverService::default();
        svc.nepu_host = Some(Box::new(host));
        let page = svc.nepu_search("alpha", nepu::DEFAULT_DOMAIN).unwrap();
        assert_eq!(page.kind, "listing");
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].title, "Alpha");
        assert_eq!(page.items[0].href, "https://nepu.us/movie/a");
        assert_eq!(page.title, "Search: alpha");
    }

    #[test]
    fn nepu_play_stream_resolves_a_specific_stream() {
        let out = serde_json::json!({"m3u8_url":"https://nepu.us/ajax/hls?relay=1&id=9","manifest":"#EXTM3U\n","referer":"https://nepu.us/movie/x","stream_id":"9"}).to_string();
        let host = FakeHost::new()
            .reply(Ok(r#"{"ready":true,"blocked":false,"kind":"","title":"","href":""}"#.to_string()))
            .reply(Ok("{\"started\":true}".to_string()))
            .reply(Ok(serde_json::json!({"state":"done","out":out}).to_string()));
        let mut svc = ResolverService::default();
        svc.nepu_host = Some(Box::new(host));
        let p = svc.nepu_play_stream("9", "https://nepu.us/movie/x", "Full HD").unwrap();
        assert!(p.url.contains("/ajax/hls"), "{}", p.url);
        assert!(p.headers.contains("Referer: https://nepu.us/"), "{}", p.headers);
        assert_eq!(p.label, "Full HD");
        assert_eq!(p.page_title, "");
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

    #[test]
    fn prepare_movy_lane_host_navigates_off_about_blank() {
        // The probe prepares the lane host; the app must too, or its lane
        // fetch() would run from about:blank.
        let mut host = FakeHost::new().reply(Ok(r#"{"ready":true}"#.to_string()));
        prepare_movy_lane_host(&mut host, movy::SITE).unwrap();
        assert_eq!(host.navigated, vec![movy::SITE.to_string()]);
    }

    #[test]
    fn prepare_movy_lane_host_uses_the_given_site() {
        // An override site is navigated to verbatim.
        let mut host = FakeHost::new().reply(Ok("{\"ready\":true}".to_string()));
        prepare_movy_lane_host(&mut host, "https://movy.to").unwrap();
        assert_eq!(host.navigated, vec!["https://movy.to".to_string()]);
    }

    // ---- domain-override rewrites -----------------------------------------

    #[test]
    fn rewrite_host_swaps_only_the_default_host_preserving_path_and_query() {
        assert_eq!(
            rewrite_host("https://nepu.us/movies?filter=[]&page=2", "nepu.us", Some("nepu.to")),
            "https://nepu.to/movies?filter=[]&page=2"
        );
        // Bare host (no path) swaps too.
        assert_eq!(
            rewrite_host("https://nepu.us", "nepu.us", Some("nepu.to")),
            "https://nepu.to"
        );
        // A different known host is left untouched.
        assert_eq!(
            rewrite_host("https://movy.sc/x", "nepu.us", Some("nepu.to")),
            "https://movy.sc/x"
        );
    }

    #[test]
    fn rewrite_host_leaves_other_and_lookalike_hosts_untouched() {
        // A host that merely starts with the default host is a different host.
        assert_eq!(
            rewrite_host("https://nepu.us.example.com/x", "nepu.us", Some("nepu.to")),
            "https://nepu.us.example.com/x"
        );
        // A relative href is untouched.
        assert_eq!(
            rewrite_host("/movie/abc", "nepu.us", Some("nepu.to")),
            "/movie/abc"
        );
        // A port still counts as a host boundary.
        assert_eq!(
            rewrite_host("https://nepu.us:8443/x", "nepu.us", Some("nepu.to")),
            "https://nepu.to:8443/x"
        );
    }

    #[test]
    fn rewrite_host_blank_override_keeps_the_default() {
        assert_eq!(rewrite_host("https://nepu.us/x", "nepu.us", None), "https://nepu.us/x");
        assert_eq!(rewrite_host("https://nepu.us/x", "nepu.us", Some("")), "https://nepu.us/x");
        assert_eq!(
            rewrite_host("https://nepu.us/x", "nepu.us", Some("   ")),
            "https://nepu.us/x"
        );
    }

    #[test]
    fn rewrite_host_normalises_the_override() {
        // Trailing slash and a redundant scheme are trimmed.
        assert_eq!(
            rewrite_host("https://nepu.us/x", "nepu.us", Some("  nepu.to/  ")),
            "https://nepu.to/x"
        );
        assert_eq!(
            rewrite_host("https://nepu.us/x", "nepu.us", Some("https://nepu.to/")),
            "https://nepu.to/x"
        );
    }

    #[test]
    fn domain_overrides_resolve_urls() {
        let o = DomainOverrides {
            nepu: Some("nepu.to".to_string()),
            movy: Some("movy.to".to_string()),
            cinejoy: Some("cinejoy.to".to_string()),
        };
        assert_eq!(o.nepu_base(nepu::DEFAULT_DOMAIN), "https://nepu.to");
        assert_eq!(o.movy_site(), "https://movy.to");
        assert_eq!(o.nepu_url("https://nepu.us/movie/x"), "https://nepu.to/movie/x");
        assert_eq!(o.nepu_url("https://vr-m.net/movie/x"), "https://vr-m.net/movie/x");
        // Empty overrides keep the build defaults.
        let none = DomainOverrides::none();
        assert_eq!(none.nepu_base(nepu::DEFAULT_DOMAIN), "https://nepu.us");
        assert_eq!(none.movy_site(), movy::SITE);
        assert_eq!(none.nepu_url("https://nepu.us/movie/x"), "https://nepu.us/movie/x");
    }

    #[test]
    fn dedupe_stream_label_collapses_identical_halves() {
        assert_eq!(dedupe_stream_label("Full HD · Full HD"), "Full HD");
        assert_eq!(dedupe_stream_label("Full HD·Full HD"), "Full HD");
        // Distinct halves are preserved (trimmed only).
        assert_eq!(dedupe_stream_label("Full HD · 720p"), "Full HD · 720p");
        // A single label passes through, trimmed.
        assert_eq!(dedupe_stream_label("  Full HD  "), "Full HD");
        assert_eq!(dedupe_stream_label(""), "");
        // Three parts are not collapsed.
        assert_eq!(dedupe_stream_label("a · b · c"), "a · b · c");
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

    // ---- PageBridge / ResolverPump queueing (A2-01) ------------------------

    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;

    /// A "fake pump": a thread that reads `HostRequest`s and answers them with
    /// `policy`. It stands in for the main-thread [`ResolverPump`] so the bridge
    /// queueing, timeout and tag logic can be exercised without a WebView2.
    fn spawn_fake_pump(
        rx: Receiver<HostRequest>,
        policy: impl Fn(HostRequest) + Send + 'static,
    ) -> JoinHandle<()> {
        std::thread::spawn(move || {
            while let Ok(req) = rx.recv() {
                policy(req);
            }
        })
    }

    #[test]
    fn bridge_eval_routes_the_pump_reply_back_to_the_worker() {
        let (tx, rx) = mpsc::channel();
        let pump = spawn_fake_pump(rx, |req| {
            if let HostRequest::Eval { tag, reply, js, .. } = req {
                assert_eq!(js, "1+1", "the expression reaches the pump unchanged");
                reply.send(EvalReply { tag, result: Ok("2".to_string()) }).unwrap();
            }
        });
        let mut b = PageBridge::new(HostId::Nepu, tx);
        assert_eq!(b.eval("1+1", Duration::from_secs(2)).unwrap(), "2");
        drop(b); // closes the queue so the fake pump ends
        let _ = pump.join();
    }

    #[test]
    fn bridge_eval_times_out_when_the_pump_never_replies() {
        let (tx, rx) = mpsc::channel();
        // Hold every request (so its reply sender stays open) but never answer.
        let held: Arc<Mutex<Vec<HostRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let held2 = held.clone();
        let pump = spawn_fake_pump(rx, move |req| held2.lock().unwrap().push(req));
        let mut b = PageBridge::new(HostId::MovySeed, tx);
        let err = b.eval("never", Duration::from_millis(40)).unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        assert!(held.lock().unwrap().len() >= 1, "the request did reach the pump");
        drop(b);
        drop(held);
        let _ = pump.join();
    }

    #[test]
    fn bridge_eval_rejects_a_mismatched_tag() {
        let (tx, rx) = mpsc::channel();
        let pump = spawn_fake_pump(rx, |req| {
            if let HostRequest::Eval { tag, reply, .. } = req {
                // Answer with the WRONG correlation tag: a wrong value must
                // never be returned as if it were this eval's reply.
                reply.send(EvalReply { tag: tag.wrapping_add(999), result: Ok("wrong".into()) }).unwrap();
            }
        });
        let mut b = PageBridge::new(HostId::Nepu, tx);
        let err = b.eval("x", Duration::from_secs(2)).unwrap_err();
        assert!(err.contains("tag mismatch"), "{err}");
        drop(b);
        let _ = pump.join();
    }

    #[test]
    fn bridge_navigate_returns_the_pump_result() {
        let (tx, rx) = mpsc::channel();
        let pump = spawn_fake_pump(rx, |req| {
            if let HostRequest::Navigate { url, reply, host } = req {
                assert_eq!(url, "https://nepu.us/movies");
                assert_eq!(host, HostId::Nepu);
                reply.send(Ok(())).unwrap();
            }
        });
        let mut b = PageBridge::new(HostId::Nepu, tx);
        b.navigate("https://nepu.us/movies").unwrap();
        drop(b);
        let _ = pump.join();
    }

    #[test]
    fn bridge_reports_an_honest_error_when_the_pump_is_gone() {
        let (tx, rx) = mpsc::channel::<HostRequest>();
        drop(rx); // the pump exited / was never started
        let mut b = PageBridge::new(HostId::Nepu, tx);
        let err = b.eval("x", Duration::from_millis(50)).unwrap_err();
        assert!(err.contains("not running"), "{err}");
        let err2 = b.navigate("n").unwrap_err();
        assert!(err2.contains("not running"), "{err2}");
    }

    #[test]
    fn bridge_eval_reports_a_dropped_reply_as_cancelled() {
        let (tx, rx) = mpsc::channel();
        // The pump receives the request but drops it (a cancel) without replying.
        let pump = spawn_fake_pump(rx, |_req| {});
        let mut b = PageBridge::new(HostId::MovyLane, tx);
        let err = b.eval("x", Duration::from_secs(2)).unwrap_err();
        assert!(err.contains("dropped"), "{err}");
        drop(b);
        let _ = pump.join();
    }

    #[test]
    fn bridges_share_one_queue_and_route_by_host() {
        let (tx, rx) = mpsc::channel();
        let seen: Arc<Mutex<Vec<HostId>>> = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        let pump = spawn_fake_pump(rx, move |req| match req {
            HostRequest::Eval { host, reply, tag, .. } => {
                seen2.lock().unwrap().push(host);
                reply.send(EvalReply { tag, result: Ok("ok".into()) }).unwrap();
            }
            HostRequest::Navigate { host, reply, .. } => {
                seen2.lock().unwrap().push(host);
                reply.send(Ok(())).unwrap();
            }
        });
        let mut a = PageBridge::new(HostId::Nepu, tx.clone());
        let mut b = PageBridge::new(HostId::MovySeed, tx.clone());
        let mut c = PageBridge::new(HostId::MovyLane, tx.clone());
        a.navigate("n").unwrap();
        assert_eq!(b.eval("x", Duration::from_secs(2)).unwrap(), "ok");
        assert_eq!(c.eval("y", Duration::from_secs(2)).unwrap(), "ok");
        drop((a, b, c, tx));
        let _ = pump.join();
        assert_eq!(
            *seen.lock().unwrap(),
            vec![HostId::Nepu, HostId::MovySeed, HostId::MovyLane],
            "three bridges on one queue, each request tagged with its host"
        );
    }

    #[test]
    fn eval_wrapper_and_decode_round_trip_value_and_error() {
        let w = eval_wrapper("1+1");
        assert!(w.contains("return {v:(1+1)};"), "value envelope: {w}");
        assert!(w.contains("catch(__e){return {e:String(__e)};}"), "error envelope: {w}");
        // The webview returns the JSON of the returned object.
        assert_eq!(decode_eval_reply("{\"v\":2}").unwrap(), "2");
        assert_eq!(decode_eval_reply("{\"v\":\"hi\"}").unwrap(), "\"hi\"");
        assert_eq!(decode_eval_reply("{\"e\":\"boom\"}").unwrap_err(), "boom");
        // Envelope missing -> Null (matches the old contract), not an error.
        assert_eq!(decode_eval_reply("2").unwrap(), "null");
        // Empty (swallowed exception) and non-JSON are honest errors.
        assert!(decode_eval_reply("").unwrap_err().contains("no result"));
        assert!(decode_eval_reply("not json").unwrap_err().contains("not JSON"));
    }

    #[test]
    fn resolve_gate_blocks_a_second_resolve_until_finished() {
        let mut g = ResolveGate::new();
        assert!(!g.is_running());
        assert!(g.begin(), "the first resolve starts");
        assert!(g.is_running());
        assert!(!g.begin(), "a second click must not start a duplicate resolve");
        g.finish();
        assert!(!g.is_running());
        assert!(g.begin(), "after finishing, a new resolve may start");
    }

    // ---- NEPU catalog browse / play-from-page -----------------------------

    fn nepu_svc(host: FakeHost) -> ResolverService {
        let mut svc = ResolverService::default();
        svc.timeouts = Timeouts {
            ready: Duration::from_secs(2),
            op: Duration::from_secs(2),
            poll: Duration::from_millis(0),
            eval: Duration::from_secs(1),
        };
        svc.nepu_host = Some(Box::new(host));
        svc
    }

    #[test]
    fn nepu_browse_returns_the_listing_cards() {
        let browse = r#"{"ok":true,"kind":"listing","title":"Shows","next_page":"https://nepu.us/shows?page=2","items":[
            {"href":"https://nepu.us/show/a","title":"A","year":"2022","quality":"Full HD","rating":"8.4"},
            {"href":"https://nepu.us/show/b","title":"B","year":"2021","quality":"","rating":""}
        ]}"#;
        let host = FakeHost::new()
            .reply(Ok(r#"{"ready":true}"#.to_string()))
            .reply(Ok(browse.to_string()));
        let mut svc = nepu_svc(host);
        let page = svc.nepu_browse("https://nepu.us/shows").unwrap();
        assert_eq!(page.items.len(), 2);
        assert_eq!(page.kind, "listing");
        assert_eq!(page.items[0].title, "A");
        assert_eq!(page.items[1].href, "https://nepu.us/show/b");
        // The next-page link NEPU published survives the browse (drives Load more).
        assert_eq!(page.next_page, "https://nepu.us/shows?page=2");
    }

    #[test]
    fn nepu_play_from_page_resolves_the_first_stream() {
        let browse = r#"{"ok":true,"kind":"detail","title":"Severance","streams":[{"stream_id":"555","label":"Full HD"}],"items":[]}"#;
        let out = serde_json::json!({
            "m3u8_url": "https://cdn.maho/x.m3u8",
            "manifest": "#EXTM3U",
            "referer": "https://nepu.us/movie/severance",
            "stream_id": "555"
        })
        .to_string();
        let done = serde_json::json!({"state": "done", "out": out}).to_string();
        let host = FakeHost::new()
            .reply(Ok(r#"{"ready":true}"#.to_string()))
            .reply(Ok(browse.to_string()))
            .reply(Ok(r#"{"ready":true}"#.to_string()))
            .reply(Ok("true".to_string()))
            .reply(Ok(done))
            .reply(Ok("true".to_string()));
        let mut svc = nepu_svc(host);
        let p = svc.nepu_play_from_page("https://nepu.us/movie/severance").unwrap();
        assert_eq!(p.url, "https://cdn.maho/x.m3u8");
        assert_eq!(p.label, "Full HD");
        assert_eq!(p.page_title, "Severance");
        assert!(p.headers.contains("nepu.us"), "referer forwarded: {}", p.headers);
    }

    #[test]
    fn nepu_play_from_page_descends_into_a_series_episode() {
        let series = r#"{"ok":true,"kind":"series","title":"Show","streams":[],"seasons":[{"number":1,"label":"Season 1","episodes":[{"season":1,"episode":1,"title":"Pilot","href":"https://nepu.us/show/s/season/1/episode/1","stream_id":""}]}]}"#;
        let ep = r#"{"ok":true,"kind":"detail","title":"Pilot","streams":[{"stream_id":"777","label":"HD"}],"items":[]}"#;
        let out = serde_json::json!({
            "m3u8_url": "https://cdn.maho/ep.m3u8",
            "manifest": "#EXTM3U",
            "referer": "https://nepu.us/show/s/season/1/episode/1",
            "stream_id": "777"
        })
        .to_string();
        let done = serde_json::json!({"state": "done", "out": out}).to_string();
        let host = FakeHost::new()
            .reply(Ok(r#"{"ready":true}"#.to_string()))
            .reply(Ok(series.to_string()))
            .reply(Ok(r#"{"ready":true}"#.to_string()))
            .reply(Ok(ep.to_string()))
            .reply(Ok(r#"{"ready":true}"#.to_string()))
            .reply(Ok("true".to_string()))
            .reply(Ok(done))
            .reply(Ok("true".to_string()));
        let mut svc = nepu_svc(host);
        let p = svc.nepu_play_from_page("https://nepu.us/show/s").unwrap();
        assert_eq!(p.url, "https://cdn.maho/ep.m3u8");
        assert_eq!(p.label, "HD");
    }

    #[test]
    fn nepu_play_from_page_reports_no_host_honestly() {
        let mut svc = ResolverService::default();
        let e = svc.nepu_play_from_page("https://nepu.us/show/s").unwrap_err();
        assert!(e.contains("no page host"), "{e}");
    }
}
