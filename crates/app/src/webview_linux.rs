//! `webview_linux` — the Linux backend for the hidden resolver [`WebviewHost`].
//!
//! The Windows host (the `platform` module in [`crate::webview`]) wraps a
//! `wry`/WebView2 child. Linux has no WebView2, and driving WebKitGTK would
//! fight GPUI for the GTK/GLib main loop — so this backend instead drives a
//! **separate Chromium-family browser process over the Chrome DevTools Protocol
//! (CDP)**. It is the same design the Windows host's off-screen popup implies:
//! Cloudflare's managed challenge only clears in a *rendered* page (a headless
//! or hidden view sticks on "Just a moment…" forever), so we launch the browser
//! **headed but parked off-screen** at `(-32000,-32000)` (the exact trick
//! [`crate::webview::WebviewHost::build_offscreen`] uses on Windows).
//!
//! ## Why CDP and not WebKitGTK
//!
//! * GPUI owns the process main thread and its own event loop; WebKitGTK
//!   requires a GTK window on a thread running a `glib::MainLoop`, and every
//!   `webkit2gtk` call must happen on that thread. That is an entire second UI
//!   toolkit to keep alive alongside GPUI, and it duplicates the GTK/GLib that
//!   `wry` already pulls in only for Windows.
//! * Cloudflare Turnstile behaviour in WebKitGTK is unproven, while a real
//!   Chromium passes the challenge exactly as WebView2 does (verified live — see
//!   the module tests / the `cdp_smoke` example).
//! * The process boundary keeps the untrusted resolver pages out of the GPUI
//!   process entirely.
//!
//! ## Public API — identical to the Windows host
//!
//! [`WebviewHost::build`] / [`WebviewHost::build_offscreen`] and the method set
//! ([`eval`](WebviewHost::eval),
//! [`eval_with_callback`](WebviewHost::eval_with_callback),
//! [`load_url`](WebviewHost::load_url), `set_bounds`, `show`/`hide`,
//! `is_visible`, `clear_browsing_data`, `page_loads`/`loaded`, and the neutral
//! `*_hwnd`/`rect` accessors) match the Windows surface exactly, so
//! `crate::resolver_host` and `crate::shell` need no `cfg` for the host.
//!
//! ## Threading
//!
//! Unlike the Windows host (which must be created on the GPUI main thread and is
//! `!Send`), this host is a thin handle: it owns a command channel to a dedicated
//! **CDP worker thread** that holds the websocket connection and the page
//! target. [`WebviewHost::build`] never blocks the caller — it reserves a shared
//! browser reference and spawns the worker; the worker connects, creates the
//! target and runs the init scripts. Any connect/setup failure is surfaced
//! honestly on the next `eval`/`load_url` (see [`WebviewHost::init_error`]).
//!
//! One Chromium process is **shared** by every host in the run (a process-wide,
//! reference-counted singleton) so NEPU and both Movy hosts share one browser
//! profile — and therefore one Cloudflare clearance — instead of solving the
//! challenge three times. The process is killed when the last host drops.
//!
//! ## `window.ipc`
//!
//! `WebView2`'s `window.ipc.postMessage` bridge is reproduced with a CDP
//! `Runtime.addBinding` plus a tiny injected bootstrap that defines
//! `window.ipc.postMessage`. The binding is **not** `Send`, so (unlike the page
//! eval path, which never touches IPC) the page→host handler stays on the host
//! thread and its queued messages are delivered on the next host call (the
//! shell's ~30 ms resolver pump tick calls one every frame while a resolve is in
//! flight). The NEPU/Movy pages never call `window.ipc`; the bridge exists only
//! for parity with the Windows host.

#![cfg(target_os = "linux")]
#![allow(dead_code)] // parity surface completed ahead of every shell caller.

use std::cell::Cell;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tungstenite::client::IntoClientRequest;
use tungstenite::{Message, WebSocket};

use super::{IpcHandler, Rect, WebviewOpts};

/// The CDP binding name the injected `window.ipc` bootstrap calls. Kept obscure
/// so a resolver page cannot accidentally shadow it.
const IPC_BINDING: &str = "__galahubIpc";

/// The injected `window.ipc` bootstrap. Mirrors WebView2's IPC object: a page
/// calls `window.ipc.postMessage(x)` and the host handler receives `x` (a
/// non-string `x` is JSON-encoded first, matching wry's contract).
const IPC_BOOTSTRAP_JS: &str = r#"(function () {
  if (window.ipc && window.ipc.postMessage) return;
  window.ipc = {
    postMessage: function (m) {
      try {
        window.__galahubIpc(typeof m === 'string' ? m : JSON.stringify(m));
      } catch (e) {}
    }
  };
})();"#;

/// Default per-CDP-request timeout. Page eavls are synchronous (the injected
/// resolvers return immediately and poll), so this is only a safety cap.
const REQ_TIMEOUT: Duration = Duration::from_secs(30);

/// How long to wait for a freshly launched browser's DevTools endpoint.
const BROWSER_READY_TIMEOUT: Duration = Duration::from_secs(25);

/// Socket read timeout for the select loop: short enough that the worker keeps
/// draining its command channel promptly, long enough not to spin.
const SOCK_READ_TIMEOUT: Duration = Duration::from_millis(25);

// ---------------------------------------------------------------------------
// Shared browser process (reference-counted singleton)
// ---------------------------------------------------------------------------

struct BrowserProc {
    port: u16,
    /// The browser child we spawned, or `None` when we adopted a leftover
    /// browser that was already serving this profile's DevTools port.
    child: Option<Child>,
}

/// The one Chromium process for the whole run, created on first use. `None`
/// until a host needs it; taken (and the child killed) when the last host drops.
static BROWSER: OnceLock<Mutex<Option<BrowserProc>>> = OnceLock::new();
/// Number of live [`WebviewHost`]s. The browser is spawned lazily on the worker
/// thread but this counter is bumped synchronously in `build` so acquire/release
/// stay balanced even if the worker never gets as far as spawning.
static BROWSER_REFS: AtomicUsize = AtomicUsize::new(0);

fn browser_slot() -> &'static Mutex<Option<BrowserProc>> {
    BROWSER.get_or_init(|| Mutex::new(None))
}

/// Reserve a browser reference (cheap; called on the host/build thread).
fn reserve_browser_ref() {
    BROWSER_REFS.fetch_add(1, Ordering::SeqCst);
}

/// Drop a browser reference; kills the browser when the last one goes.
fn release_browser_ref() {
    if BROWSER_REFS.fetch_sub(1, Ordering::SeqCst) == 1 {
        if let Some(mut proc) = browser_slot().lock().unwrap().take() {
            if let Some(child) = proc.child.as_mut() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

/// Ensure the shared browser is up, returning its DevTools websocket URL. Spawns
/// it (blocking, up to [`BROWSER_READY_TIMEOUT`]) if it is not yet running. Called
/// from the worker thread, so the GPUI main thread never pays the spawn cost.
fn ensure_browser() -> Result<String, String> {
    let mut slot = browser_slot().lock().unwrap();
    if slot.is_none() {
        *slot = Some(spawn_browser()?);
    }
    let port = slot.as_ref().unwrap().port;
    devtools_ws_url(port)
}

fn spawn_browser() -> Result<BrowserProc, String> {
    let bin = browser_binary()?;
    let profile = profile_dir();
    std::fs::create_dir_all(&profile)
        .map_err(|e| format!("create resolver profile {}: {e}", profile.display()))?;

    // A browser left running by a previous app instance (killed before its
    // Drop could stop it) holds this profile. Always stop those and launch a
    // fresh browser: Chromium would otherwise hand a new launch off to the old
    // process (same profile lock), and a long-lived browser accumulates dead
    // page targets across runs. The Cloudflare clearance lives in the profile's
    // cookies, so it survives the restart either way.
    for (pid, _) in find_profile_browsers(&profile) {
        let _ = Command::new("kill")
            .arg("-9")
            .arg(pid.to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    // Give the kernel a moment to reap the killed browser so the profile lock
    // and the SingletonCookies file are free before the new process opens them.
    std::thread::sleep(Duration::from_millis(250));
    let _ = std::fs::remove_file(profile.join("SingletonLock"));
    let _ = std::fs::remove_file(profile.join("SingletonSocket"));
    let _ = std::fs::remove_file(profile.join("SingletonCookie"));

    let port = free_port()?;
    let t0 = Instant::now();
    // First try with the browser sandbox; if DevTools never comes up (some
    // distros/the installed fork cannot sandbox), retry once with `--no-sandbox`.
    let mut child = launch(&bin, port, &profile, false)?;
    match wait_devtools(port, BROWSER_READY_TIMEOUT) {
        Ok(()) => {
            eprintln!("[webview-linux] browser ready in {:.2}s (port {port})", t0.elapsed().as_secs_f64());
            Ok(BrowserProc { port, child: Some(child) })
        }
        Err(first) => {
            let _ = child.kill();
            let _ = child.wait();
            let child = launch(&bin, port, &profile, true)?;
            wait_devtools(port, BROWSER_READY_TIMEOUT).map_err(|second| {
                format!("{first}; retried with --no-sandbox: {second}")
            })?;
            Ok(BrowserProc { port, child: Some(child) })
        }
    }
}

/// Find processes already using `profile` as their `--user-data-dir`, with the
/// `--remote-debugging-port=N` they were launched on (when present). Scans
/// `/proc/*/cmdline`; errors are just "no match".
fn find_profile_browsers(profile: &Path) -> Vec<(u32, Option<u16>)> {
    let needle = format!("--user-data-dir={}", profile.display());
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir("/proc") else {
        return out;
    };
    let me = std::process::id();
    for e in rd.flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if pid == me {
            continue;
        }
        let Ok(raw) = std::fs::read(e.path().join("cmdline")) else {
            continue;
        };
        let args: Vec<String> = raw
            .split(|b| *b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        // The main browser process has the user-data-dir flag on its own
        // command line; helper children (zygote/gpu/renderer) either repeat it
        // or not — killing all matches is still correct.
        if !args.iter().any(|a| a == &needle) {
            continue;
        }
        let port = args.iter().find_map(|a| {
            a.strip_prefix("--remote-debugging-port=")
                .and_then(|p| p.parse::<u16>().ok())
        });
        out.push((pid, port));
    }
    out
}

/// Launch the browser **headed but off-screen**, sharing a persistent profile so
/// Cloudflare clearance survives across runs. The anti-throttling flags are
/// load-bearing: without them Chromium freezes the off-screen/occluded tab and
/// CDP `Runtime.evaluate` never returns (verified live).
fn launch(bin: &Path, port: u16, profile: &Path, no_sandbox: bool) -> Result<Child, String> {
    let mut cmd = Command::new(bin);
    cmd.arg(format!("--remote-debugging-port={port}"))
        .arg(format!("--user-data-dir={}", profile.display()))
        .args([
            "--no-first-run",
            "--no-default-browser-check",
            "--window-position=-32000,-32000",
            "--window-size=1024,768",
            "--disable-background-timer-throttling",
            "--disable-backgrounding-occluded-windows",
            "--disable-renderer-backgrounding",
            "--disable-features=CalculateNativeWinOcclusion",
            "about:blank",
        ]);
    if no_sandbox {
        cmd.arg("--no-sandbox");
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    cmd.spawn().map_err(|e| format!("spawn {}: {e}", bin.display()))
}

/// Locate a Chromium-family binary: `$GALAHUB_BROWSER`, then the usual install
/// paths, then `$PATH`.
fn browser_binary() -> Result<PathBuf, String> {
    if let Ok(p) = std::env::var("GALAHUB_BROWSER") {
        let pb = PathBuf::from(&p);
        return if pb.exists() {
            Ok(pb)
        } else {
            Err(format!("GALAHUB_BROWSER={p} does not exist"))
        };
    }
    const CANDIDATES: &[&str] = &[
        "/opt/helium/helium",
        "/usr/bin/helium",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
        "/usr/bin/google-chrome",
        "/usr/bin/google-chrome-stable",
        "/usr/bin/brave-browser",
        "/usr/bin/microsoft-edge",
        "/usr/bin/microsoft-edge-stable",
    ];
    for c in CANDIDATES {
        if Path::new(c).exists() {
            return Ok(PathBuf::from(c));
        }
    }
    for name in ["helium", "chromium", "google-chrome", "brave-browser"] {
        if let Ok(out) = Command::new("which").arg(name).output() {
            if out.status.success() {
                let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !s.is_empty() {
                    return Ok(PathBuf::from(s));
                }
            }
        }
    }
    Err(format!(
        "no Chromium-family browser found (set GALAHUB_BROWSER or install one; tried {})",
        CANDIDATES.join(", ")
    ))
}

/// `$XDG_DATA_HOME/media-hub/resolver-profile` (or `~/.local/share/...`).
fn profile_dir() -> PathBuf {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/tmp"));
            home.join(".local").join("share")
        });
    base.join("media-hub").join("resolver-profile")
}

fn free_port() -> Result<u16, String> {
    let l = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("bind ephemeral port: {e}"))?;
    l.local_addr()
        .map(|a| a.port())
        .map_err(|e| format!("read ephemeral port: {e}"))
}

fn wait_devtools(port: u16, timeout: Duration) -> Result<(), String> {
    let start = Instant::now();
    loop {
        if let Ok(body) = http_get("127.0.0.1", port, "/json/version") {
            if let Ok(v) = serde_json::from_str::<Value>(&body) {
                if v.get("webSocketDebuggerUrl").and_then(|x| x.as_str()).is_some() {
                    return Ok(());
                }
            }
        }
        if start.elapsed() > timeout {
            return Err(format!(
                "browser DevTools endpoint did not come up on 127.0.0.1:{port} within {}s",
                timeout.as_secs()
            ));
        }
        // Chromium's endpoint usually appears in ~300-600 ms; poll tightly so
        // this adds milliseconds, not the granularity of the sleep, to startup.
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn devtools_ws_url(port: u16) -> Result<String, String> {
    let body = http_get("127.0.0.1", port, "/json/version")
        .map_err(|e| format!("read DevTools version: {e}"))?;
    let v: Value = serde_json::from_str(&body).map_err(|e| format!("parse DevTools version: {e}"))?;
    v.get("webSocketDebuggerUrl")
        .and_then(|x| x.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| "DevTools version JSON has no webSocketDebuggerUrl".to_string())
}

/// Minimal blocking HTTP/1.1 GET returning the response body. Used only against
/// the local DevTools endpoint, so no TLS/keep-alive machinery is needed; the
/// read is bounded by a short timeout so a hung socket can never wedge startup.
fn http_get(host: &str, port: u16, path: &str) -> Result<String, String> {
    let mut s = TcpStream::connect((host, port)).map_err(|e| format!("connect {host}:{port}: {e}"))?;
    s.set_read_timeout(Some(Duration::from_millis(500))).ok();
    write!(s, "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n")
        .map_err(|e| format!("write request: {e}"))?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match s.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(ref e) if is_would_block(e) => break,
            Err(e) => return Err(format!("read response: {e}")),
        }
    }
    let text = String::from_utf8_lossy(&buf);
    match text.split_once("\r\n\r\n") {
        Some((_, body)) => Ok(body.to_string()),
        None => Err("HTTP response had no header/body separator".to_string()),
    }
}

fn is_would_block(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

// ---------------------------------------------------------------------------
// CDP connection
// ---------------------------------------------------------------------------

/// A synchronous CDP connection to the shared browser. All calls go through the
/// flatten-mode `sessionId` of the single page target this host owns.
struct Cdp {
    ws: WebSocket<TcpStream>,
    next_id: i64,
    session: Option<String>,
    target_id: Option<String>,
    page_loads: Arc<AtomicU64>,
    ipc_tx: Option<Sender<String>>,
    /// Set once the socket is unusable, so the worker loop can exit.
    dead: bool,
}

impl Cdp {
    fn send(&mut self, method: &str, params: Value, session: Option<&str>) -> i64 {
        self.next_id += 1;
        let id = self.next_id;
        let mut obj = json!({ "id": id, "method": method, "params": params });
        if let Some(s) = session {
            obj["sessionId"] = Value::String(s.to_string());
        }
        if let Err(e) = self.ws.send(Message::Text(obj.to_string().into())) {
            if !is_ws_would_block(&e) {
                self.dead = true;
            }
        }
        id
    }

    /// Dispatch a CDP event (a message with no `id`) to the state it updates.
    fn handle_event(&mut self, v: &Value) {
        match v.get("method").and_then(|m| m.as_str()) {
            Some("Page.loadEventFired") => {
                self.page_loads.fetch_add(1, Ordering::SeqCst);
            }
            Some("Runtime.bindingCalled") => {
                let p = &v["params"];
                if p.get("name").and_then(|n| n.as_str()) == Some(IPC_BINDING) {
                    if let (Some(tx), Some(payload)) =
                        (&self.ipc_tx, p.get("payload").and_then(|x| x.as_str()))
                    {
                        let _ = tx.send(payload.to_string());
                    }
                }
            }
            _ => {}
        }
    }

    /// Send `method` and block until its response arrives (dispatching any events
    /// that arrive first), bounded by `timeout`. The session defaults to this
    /// host's page session; pass `None` for browser-level commands.
    fn request(
        &mut self,
        method: &str,
        params: Value,
        session: Option<&str>,
        timeout: Duration,
    ) -> Result<Value, String> {
        let id = self.send(method, params, session);
        let deadline = Instant::now() + timeout;
        loop {
            if self.dead {
                return Err(format!("CDP connection is dead (during {method})"));
            }
            match self.ws.read() {
                Ok(Message::Text(t)) => {
                    let v: Value = match serde_json::from_str(t.as_ref()) {
                        Ok(v) => v,
                        Err(_) => continue,
                    };
                    match v.get("id").and_then(|x| x.as_i64()) {
                        Some(rid) if rid == id => {
                            if let Some(err) = v.get("error") {
                                return Err(format!("CDP {method} error: {err}"));
                            }
                            return Ok(v.get("result").cloned().unwrap_or(Value::Null));
                        }
                        Some(_) => {} // a stale/fire-and-forget response
                        None => self.handle_event(&v),
                    }
                }
                Ok(Message::Binary(b)) => {
                    if let Ok(s) = std::str::from_utf8(&b) {
                        if let Ok(v) = serde_json::from_str::<Value>(s) {
                            if v.get("id").and_then(|x| x.as_i64()) == Some(id) {
                                return Ok(v.get("result").cloned().unwrap_or(Value::Null));
                            }
                            if v.get("id").is_none() {
                                self.handle_event(&v);
                            }
                        }
                    }
                }
                Ok(Message::Close(_)) => {
                    self.dead = true;
                    return Err(format!("CDP connection closed during {method}"));
                }
                Ok(_) => {}
                Err(e) if is_ws_would_block(&e) => {
                    if Instant::now() > deadline {
                        return Err(format!(
                            "CDP {method} timed out after {}ms",
                            timeout.as_millis()
                        ));
                    }
                }
                Err(e) => {
                    self.dead = true;
                    return Err(format!("CDP {method} io error: {e}"));
                }
            }
        }
    }

    /// Drain any already-buffered events without blocking for a full read cycle.
    fn pump(&mut self) {
        loop {
            match self.ws.read() {
                Ok(Message::Text(t)) => {
                    if let Ok(v) = serde_json::from_str::<Value>(t.as_ref()) {
                        if v.get("id").is_none() {
                            self.handle_event(&v);
                        }
                    }
                }
                Ok(Message::Binary(b)) => {
                    if let Ok(s) = std::str::from_utf8(&b) {
                        if let Ok(v) = serde_json::from_str::<Value>(s) {
                            if v.get("id").is_none() {
                                self.handle_event(&v);
                            }
                        }
                    }
                }
                Ok(Message::Close(_)) => {
                    self.dead = true;
                    return;
                }
                Ok(_) => {}
                Err(e) if is_ws_would_block(&e) => return,
                Err(_) => {
                    self.dead = true;
                    return;
                }
            }
        }
    }
}

fn is_ws_would_block(e: &tungstenite::Error) -> bool {
    matches!(e, tungstenite::Error::Io(io) if is_would_block(io))
}

fn connect_cdp(
    ws_url: &str,
    page_loads: Arc<AtomicU64>,
    ipc_tx: Option<Sender<String>>,
) -> Result<Cdp, String> {
    let hostport = ws_url
        .strip_prefix("ws://")
        .ok_or_else(|| format!("unexpected DevTools URL scheme: {ws_url}"))?
        .split('/')
        .next()
        .ok_or_else(|| format!("malformed DevTools URL: {ws_url}"))?
        .to_string();
    let stream = TcpStream::connect(&hostport).map_err(|e| format!("connect {hostport}: {e}"))?;
    stream
        .set_read_timeout(Some(SOCK_READ_TIMEOUT))
        .map_err(|e| format!("set read timeout: {e}"))?;
    let req = ws_url
        .to_string()
        .into_client_request()
        .map_err(|e| format!("build handshake request: {e}"))?;
    let (ws, _resp) = tungstenite::client(req, stream).map_err(|e| format!("ws handshake: {e}"))?;
    Ok(Cdp {
        ws,
        next_id: 0,
        session: None,
        target_id: None,
        page_loads,
        ipc_tx,
        dead: false,
    })
}

// ---------------------------------------------------------------------------
// Worker
// ---------------------------------------------------------------------------

/// A command from the host thread to its CDP worker.
enum Cmd {
    Eval {
        js: String,
        cb: Box<dyn FnOnce(String) + Send>,
    },
    Navigate(String),
    ClearData,
    Shutdown,
}

struct WorkerInit {
    url: String,
    user_agent: Option<String>,
    init_script: Option<String>,
    has_ipc: bool,
    page_loads: Arc<AtomicU64>,
    err: Arc<Mutex<Option<String>>>,
    ipc_tx: Option<Sender<String>>,
}

fn worker_main(init: WorkerInit, rx: Receiver<Cmd>) {
    let ws_url = match ensure_browser() {
        Ok(u) => u,
        Err(e) => return set_init_err(&init, e),
    };
    let mut cdp = match connect_cdp(&ws_url, init.page_loads.clone(), init.ipc_tx.clone()) {
        Ok(c) => c,
        Err(e) => return set_init_err(&init, e),
    };
    if let Err(e) = setup(&mut cdp, &init) {
        return set_init_err(&init, e);
    }

    // Track the last URL this tab was navigated to, and the page-load count at
    // that moment, so a re-navigate to the SAME page that has already finished
    // loading is a no-op. A resolver browses a detail page and then re-resolves
    // the SAME page (and a catalog tab can be re-selected); reloading would throw
    // away the cleared Cloudflare state and the parsed DOM for nothing, and pay
    // another full page load. The `ResolverHost::navigate` contract explicitly
    // permits this no-op. A page that never loaded (count unchanged) is NOT
    // skipped, so a genuine retry still re-issues the navigation.
    let mut nav_url: Option<String> = None;
    let mut nav_loads_at: u64 = 0;
    loop {
        cdp.pump();
        if cdp.dead {
            break;
        }
        match rx.recv_timeout(SOCK_READ_TIMEOUT) {
            Ok(Cmd::Eval { js, cb }) => {
                let result = cdp.request(
                    "Runtime.evaluate",
                    json!({ "expression": js, "returnByValue": true, "awaitPromise": true }),
                    cdp.session.clone().as_deref(),
                    REQ_TIMEOUT,
                );
                cb(match result {
                    Ok(res) => extract_eval_value(&res),
                    Err(e) => json!({ "e": e }).to_string(),
                });
            }
            Ok(Cmd::Navigate(url)) => {
                let loaded = cdp.page_loads.load(Ordering::SeqCst);
                if !nav_is_noop(nav_url.as_deref(), &url, loaded, nav_loads_at) {
                    let _ = cdp.request(
                        "Page.navigate",
                        json!({ "url": url }),
                        cdp.session.clone().as_deref(),
                        REQ_TIMEOUT,
                    );
                    nav_url = Some(url);
                    nav_loads_at = cdp.page_loads.load(Ordering::SeqCst);
                }
            }
            Ok(Cmd::ClearData) => {
                let s = cdp.session.clone();
                let _ = cdp.request("Network.clearBrowserCache", json!({}), s.as_deref(), REQ_TIMEOUT);
                let _ = cdp.request("Network.clearBrowserCookies", json!({}), s.as_deref(), REQ_TIMEOUT);
            }
            Ok(Cmd::Shutdown) => break,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }

    // Tear the tab down (browser-level command: no page session).
    if let Some(tid) = cdp.target_id.clone() {
        let _ = cdp.request("Target.closeTarget", json!({ "targetId": tid }), None, Duration::from_secs(3));
    }
}

fn set_init_err(init: &WorkerInit, e: String) {
    if let Ok(mut g) = init.err.lock() {
        *g = Some(e);
    }
}

/// Create the host's page target and install the init scripts + bindings.
fn setup(cdp: &mut Cdp, init: &WorkerInit) -> Result<(), String> {
    let created = cdp.request("Target.createTarget", json!({ "url": "about:blank" }), None, REQ_TIMEOUT)?;
    let tid = created
        .get("targetId")
        .and_then(|x| x.as_str())
        .ok_or_else(|| "Target.createTarget returned no targetId".to_string())?
        .to_string();
    cdp.target_id = Some(tid.clone());

    let attached = cdp.request(
        "Target.attachToTarget",
        json!({ "targetId": tid, "flatten": true }),
        None,
        REQ_TIMEOUT,
    )?;
    let sid = attached
        .get("sessionId")
        .and_then(|x| x.as_str())
        .ok_or_else(|| "Target.attachToTarget returned no sessionId".to_string())?
        .to_string();
    cdp.session = Some(sid);

    cdp.request("Page.enable", json!({}), cdp.session.clone().as_deref(), REQ_TIMEOUT)?;
    cdp.request("Runtime.enable", json!({}), cdp.session.clone().as_deref(), REQ_TIMEOUT)?;

    if let Some(ua) = &init.user_agent {
        if ua_conflicts_with_host(ua) {
            // A Windows/macOS UA from a Linux browser is a client-hint mismatch
            // Cloudflare's managed challenge never forgives — the challenge
            // sticks on "Just a moment…" forever (verified live). Keep the
            // browser's own native Linux UA instead.
            eprintln!(
                "[webview-linux] ignoring a non-Linux user-agent on Linux \
                 (it would never clear Cloudflare); using the browser's native UA"
            );
        } else {
            let s = cdp.session.clone();
            // Best-effort: a UA override failure must not sink the host.
            let _ = cdp.request(
                "Emulation.setUserAgentOverride",
                json!({ "userAgent": ua }),
                s.as_deref(),
                REQ_TIMEOUT,
            );
        }
    }
    if init.has_ipc {
        let s = cdp.session.clone();
        cdp.request("Runtime.addBinding", json!({ "name": IPC_BINDING }), s.as_deref(), REQ_TIMEOUT)?;
    }
    // The caller's init script runs at document start in every frame (CDP's
    // `addScriptToEvaluateOnNewDocument` == WebView2's
    // `AddScriptToExecuteOnDocumentCreated`), so it survives the Cloudflare
    // challenge's post-clearance navigation.
    if let Some(script) = &init.init_script {
        let s = cdp.session.clone();
        cdp.request(
            "Page.addScriptToEvaluateOnNewDocument",
            json!({ "source": script }),
            s.as_deref(),
            REQ_TIMEOUT,
        )?;
    }
    if init.has_ipc {
        let s = cdp.session.clone();
        cdp.request(
            "Page.addScriptToEvaluateOnNewDocument",
            json!({ "source": IPC_BOOTSTRAP_JS }),
            s.as_deref(),
            REQ_TIMEOUT,
        )?;
    }
    if !init.url.is_empty() {
        let s = cdp.session.clone();
        cdp.request("Page.navigate", json!({ "url": init.url }), s.as_deref(), REQ_TIMEOUT)?;
    }
    Ok(())
}

/// Turn a `Runtime.evaluate` result object into the JSON string the resolver
/// transport expects: the JSON serialization of the expression's value (matching
/// WebView2's `evaluate_script_with_callback`). A CDP-level throw (e.g. a syntax
/// error the injected `eval_wrapper` never saw) becomes an honest `{"e":…}`.
fn extract_eval_value(res: &Value) -> String {
    if let Some(ed) = res.get("exceptionDetails") {
        let msg = ed
            .get("exception")
            .and_then(|x| x.get("description"))
            .and_then(|x| x.as_str())
            .or_else(|| ed.get("text").and_then(|x| x.as_str()))
            .unwrap_or("evaluated script threw");
        return json!({ "e": msg }).to_string();
    }
    match res.get("result").and_then(|r| r.get("value")) {
        Some(v) => v.to_string(),
        // `undefined` (e.g. the wrapped `{v:(undefined) }`) has no `value`; the
        // resolver transport treats "null" as a null value, matching WebView2.
        None => "null".to_string(),
    }
}

/// Whether a `Cmd::Navigate` to `url` can be skipped because this tab is already
/// showing that exact page and it has finished loading (`loaded` load events
/// observed, more than the `nav_loads_at` count when it was last issued). Pure
/// so the skip rule is unit-testable without a browser. A different URL — or the
/// same URL that never finished loading — must NOT be skipped (a genuine retry
/// re-issues the navigation).
fn nav_is_noop(nav_url: Option<&str>, url: &str, loaded: u64, nav_loads_at: u64) -> bool {
    nav_url == Some(url) && loaded > nav_loads_at
}

/// Whether a caller-supplied user-agent declares a **desktop platform other
/// than Linux** (`Windows NT`, `Macintosh`, `Mac OS X`). The shell hands the
/// resolver a Windows Chrome UA (correct for the Windows WebView2 host); sent
/// from a Linux Chromium it is a fingerprint mismatch that Cloudflare's managed
/// challenge detects and never clears — verified live: the Windows UA keeps
/// nepu.us on "Just a moment…" indefinitely, while the browser's own Linux UA
/// clears it in seconds. Such a UA is therefore dropped in favour of the
/// browser's native UA. A Linux or platform-neutral UA is applied as given.
fn ua_conflicts_with_host(ua: &str) -> bool {
    let u = ua.to_ascii_lowercase();
    u.contains("windows nt") || u.contains("macintosh") || u.contains("mac os x")
}

// ---------------------------------------------------------------------------
// WebviewHost
// ---------------------------------------------------------------------------

/// The Linux resolver page host: a thin, `Send` handle to a CDP worker thread
/// driving one off-screen Chromium tab. Public API mirrors the Windows
/// WebView2 host exactly (see the module docs).
pub struct WebviewHost {
    tx: Sender<Cmd>,
    worker: Option<JoinHandle<()>>,
    rect: Cell<Rect>,
    visible: Cell<bool>,
    page_loads: Arc<AtomicU64>,
    ipc: Option<IpcHandler>,
    ipc_rx: Receiver<String>,
    init_err: Arc<Mutex<Option<String>>>,
    parent_id: isize,
}

impl WebviewHost {
    /// Create the hidden resolver host at logical `rect` loading `url`.
    ///
    /// `parent_id` is ignored on Linux (the browser runs in its own off-screen
    /// window, like the Windows off-screen popup); it is kept for API parity.
    /// Returns as soon as the worker is spawned — the browser is connected
    /// lazily on the worker thread, so this never blocks the caller.
    #[doc(alias = "create_on_main_thread")]
    pub fn build(parent_id: isize, rect: Rect, url: &str, opts: WebviewOpts) -> Result<Self, String> {
        Self::build_inner(parent_id, rect, url, opts)
    }

    /// Build the host in an off-screen window. On Linux every host is
    /// off-screen, so this is `build` with a neutral parent and the same
    /// 1024×768 logical rect the Windows off-screen popup uses.
    #[doc(alias = "create_on_main_thread")]
    pub fn build_offscreen(url: &str, opts: WebviewOpts) -> Result<Self, String> {
        Self::build_inner(
            0,
            Rect { x: 0.0, y: 0.0, w: 1024.0, h: 768.0 },
            url,
            opts,
        )
    }

    fn build_inner(parent_id: isize, rect: Rect, url: &str, opts: WebviewOpts) -> Result<Self, String> {
        // Fail fast if there is no browser at all, before reserving anything.
        browser_binary()?;
        reserve_browser_ref();

        let visible = opts.visible;
        let WebviewOpts { user_agent, init_script, ipc, debug: _, background: _, visible: _ } = opts;
        let has_ipc = ipc.is_some();
        let page_loads = Arc::new(AtomicU64::new(0));
        let init_err = Arc::new(Mutex::new(None));
        let (tx, rx) = mpsc::channel::<Cmd>();
        let (ipc_tx, ipc_rx) = mpsc::channel::<String>();

        let winit = WorkerInit {
            url: url.to_string(),
            user_agent,
            init_script,
            has_ipc,
            page_loads: page_loads.clone(),
            err: init_err.clone(),
            ipc_tx: if has_ipc { Some(ipc_tx) } else { None },
        };
        let worker = std::thread::Builder::new()
            .name("galahub-cdp".to_string())
            .spawn(move || worker_main(winit, rx))
            .map_err(|e| {
                release_browser_ref();
                format!("spawn CDP worker thread: {e}")
            })?;

        Ok(Self {
            tx,
            worker: Some(worker),
            rect: Cell::new(rect),
            visible: Cell::new(visible),
            page_loads,
            ipc,
            ipc_rx,
            init_err,
            parent_id,
        })
    }

    /// Deliver any page→host IPC messages queued by the worker. Called at the
    /// start of every host method so the (non-`Send`) handler stays on this
    /// thread while the worker stays free of it.
    fn drain_ipc(&self) {
        if let Some(handler) = &self.ipc {
            loop {
                match self.ipc_rx.try_recv() {
                    Ok(msg) => handler(msg),
                    Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
                }
            }
        }
    }

    /// The connect/setup error the worker hit, if any. `None` while it is still
    /// starting up or once it is healthy.
    pub fn init_error(&self) -> Option<String> {
        self.init_err.lock().ok().and_then(|g| g.clone())
    }

    /// Run `js` in the page (fire-and-forget).
    pub fn eval(&self, js: &str) -> Result<(), String> {
        self.eval_with_callback(js, |_| {})
    }

    /// Run `js` in the page and deliver its **JSON-serialized** result to
    /// `callback` (WebView2 `evaluate_script_with_callback`). Non-blocking: the
    /// call returns as soon as the eval is queued; the worker delivers the reply
    /// on its own thread.
    pub fn eval_with_callback(
        &self,
        js: &str,
        callback: impl Fn(String) + Send + 'static,
    ) -> Result<(), String> {
        self.drain_ipc();
        if let Some(e) = self.init_error() {
            return Err(e);
        }
        let cb: Box<dyn FnOnce(String) + Send> = Box::new(callback);
        self.tx
            .send(Cmd::Eval { js: js.to_string(), cb })
            .map_err(|_| "resolver webview worker is not running".to_string())
    }

    /// Navigate the hosted page to `url`.
    pub fn load_url(&self, url: &str) -> Result<(), String> {
        self.drain_ipc();
        if let Some(e) = self.init_error() {
            return Err(e);
        }
        self.tx
            .send(Cmd::Navigate(url.to_string()))
            .map_err(|_| "resolver webview worker is not running".to_string())
    }

    /// Move/resize the host. On Linux the off-screen browser window has a fixed
    /// size, so this only records the logical rect (the page runs full-frame).
    pub fn set_bounds(&self, _parent_hwnd: isize, rect: Rect) -> Result<(), String> {
        self.rect.set(rect);
        Ok(())
    }

    /// Reveal the host. Linux hosts are always off-screen; this only records the
    /// requested visibility so [`is_visible`](Self::is_visible) reflects it.
    pub fn show(&self) -> Result<(), String> {
        self.visible.set(true);
        Ok(())
    }

    /// Hide the host (records the flag; see [`show`](Self::show)).
    pub fn hide(&self) -> Result<(), String> {
        self.visible.set(false);
        Ok(())
    }

    /// The visibility this host last set.
    pub fn is_visible(&self) -> bool {
        self.visible.get()
    }

    /// The parent id the host was created under (always `0` for
    /// [`build_offscreen`](Self::build_offscreen)).
    pub fn parent_hwnd(&self) -> isize {
        self.parent_id
    }

    /// Always `0`: the off-screen browser window is owned by the browser
    /// process, not this host.
    pub fn offscreen_hwnd(&self) -> isize {
        0
    }

    /// Always `0`: there is no Win32 child window.
    pub fn child_hwnd(&self) -> isize {
        0
    }

    /// The logical rect last handed to [`set_bounds`](Self::set_bounds).
    pub fn rect(&self) -> Rect {
        self.rect.get()
    }

    /// Number of finished page loads (`Page.loadEventFired` events) since build.
    pub fn page_loads(&self) -> u64 {
        self.page_loads.load(Ordering::SeqCst)
    }

    /// Whether the page has finished loading at least once.
    pub fn loaded(&self) -> bool {
        self.page_loads() > 0
    }

    /// Clear the shared profile's cache and cookies. Async on the browser side;
    /// returns once the request is queued.
    pub fn clear_browsing_data(&self) -> Result<(), String> {
        self.drain_ipc();
        self.tx
            .send(Cmd::ClearData)
            .map_err(|_| "resolver webview worker is not running".to_string())
    }
}

impl Drop for WebviewHost {
    fn drop(&mut self) {
        // Ask the worker to close its tab and exit, then release the shared
        // browser (killed if this was the last host).
        let _ = self.tx.send(Cmd::Shutdown);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
        release_browser_ref();
    }
}

// ---------------------------------------------------------------------------
// Pure helpers (unit-tested without a browser)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_eval_value_returns_the_json_value() {
        let res = json!({ "result": { "type": "object", "value": { "v": 20 } } });
        assert_eq!(extract_eval_value(&res), r#"{"v":20}"#);
    }

    #[test]
    fn extract_eval_value_stringifies_scalars() {
        let res = json!({ "result": { "type": "number", "value": 3 } });
        assert_eq!(extract_eval_value(&res), "3");
        let res = json!({ "result": { "type": "string", "value": "hi" } });
        assert_eq!(extract_eval_value(&res), r#""hi""#);
    }

    #[test]
    fn extract_eval_value_maps_undefined_to_null() {
        let res = json!({ "result": { "type": "undefined" } });
        assert_eq!(extract_eval_value(&res), "null");
    }

    #[test]
    fn extract_eval_value_reports_exceptions_honestly() {
        let res = json!({
            "result": { "type": "object", "subtype": "error" },
            "exceptionDetails": { "text": "Uncaught", "exception": { "description": "SyntaxError: bad" } }
        });
        assert_eq!(extract_eval_value(&res), r#"{"e":"SyntaxError: bad"}"#);
    }

    #[test]
    fn ws_hostport_is_parsed_from_the_devtools_url() {
        let url = "ws://127.0.0.1:9333/devtools/browser/abc-def";
        let hostport = url.strip_prefix("ws://").unwrap().split('/').next().unwrap();
        assert_eq!(hostport, "127.0.0.1:9333");
    }

    #[test]
    fn would_block_covers_wouldblock_and_timedout() {
        let e = std::io::Error::from(std::io::ErrorKind::WouldBlock);
        assert!(is_would_block(&e));
        let e = std::io::Error::from(std::io::ErrorKind::TimedOut);
        assert!(is_would_block(&e));
        let e = std::io::Error::from(std::io::ErrorKind::ConnectionReset);
        assert!(!is_would_block(&e));
    }

    #[test]
    fn free_port_hands_back_a_usable_port() {
        let p = free_port().unwrap();
        assert!(p > 0);
        // Bindable again immediately.
        assert!(TcpListener::bind(("127.0.0.1", p)).is_ok());
    }

    #[test]
    fn profile_dir_uses_media_hub_under_xdg_data_home() {
        // Not asserting the absolute path (depends on the test env), only the
        // stable tail so the resolver profile location is a documented contract.
        let p = profile_dir();
        assert!(p.ends_with("media-hub/resolver-profile"), "{}", p.display());
    }

    #[test]
    fn foreign_desktop_user_agents_are_detected() {
        let win = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                   (KHTML, like Gecko) Chrome/137.0.0.0 Safari/537.36";
        assert!(ua_conflicts_with_host(win));
        assert!(ua_conflicts_with_host("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)"));
        // Linux and platform-neutral UAs are applied as given.
        assert!(!ua_conflicts_with_host("Mozilla/5.0 (X11; Linux x86_64) Chrome/156.0.0.0"));
        assert!(!ua_conflicts_with_host("GalaHubResolver/1.0"));
    }

    #[test]
    fn nav_is_noop_skips_only_an_already_loaded_page() {
        // Never navigated -> always issue.
        assert!(!nav_is_noop(None, "https://nepu.us/movies", 0, 0));
        // Same URL, load fired since it was issued -> skip (the win).
        assert!(nav_is_noop(Some("https://nepu.us/movies"), "https://nepu.us/movies", 2, 1));
        // Same URL, still loading (no new load event) -> retry, do NOT skip.
        assert!(!nav_is_noop(Some("https://nepu.us/movies"), "https://nepu.us/movies", 1, 1));
        // A different URL -> always issue.
        assert!(!nav_is_noop(Some("https://nepu.us/movies"), "https://nepu.us/anime", 9, 1));
    }

    // -----------------------------------------------------------------------
    // Live test — launches a real Chromium and loads the real NEPU page.
    // Ignored by default (needs a display + network). Run with:
    //   DISPLAY=:0 XAUTHORITY=<...> \
    //     cargo test -p galahub-gpui -- --ignored live_nepu
    // -----------------------------------------------------------------------

    /// One eval through the async reply path, blocking the test thread (never a
    /// UI thread) on the worker's callback.
    fn eval_wait(host: &WebviewHost, js: &str, timeout: Duration) -> Result<String, String> {
        let (tx, rx) = mpsc::channel();
        host.eval_with_callback(js, move |r| {
            let _ = tx.send(r);
        })?;
        rx.recv_timeout(timeout).map_err(|_| "eval reply timed out".to_string())
    }

    #[test]
    #[ignore = "live: launches a real Chromium and loads nepu.us (needs a display + network)"]
    fn live_nepu_loads_and_init_script_runs() {
        let host = WebviewHost::build_offscreen(
            "about:blank",
            WebviewOpts {
                user_agent: Some(
                    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                     (KHTML, like Gecko) Chrome/137.0.0.0 Safari/537.36"
                        .to_string(),
                ),
                init_script: Some(galahub_core::nepu::INIT_JS.to_string()),
                ipc: None,
                ..Default::default()
            },
        )
        .expect("build_offscreen");
        if let Some(e) = host.init_error() {
            panic!("worker failed to initialize: {e}");
        }

        host.load_url("https://nepu.us/movies").expect("load_url");

        // Poll the injected readiness probe until the Cloudflare challenge
        // clears, exactly like `nepu::wait_ready`.
        let mut last = String::new();
        let mut ready = false;
        for _ in 0..40 {
            std::thread::sleep(Duration::from_millis(1500));
            match eval_wait(&host, "window.__nepuReady && window.__nepuReady()", Duration::from_secs(20)) {
                Ok(s) => {
                    eprintln!("[live] ready probe: {s}");
                    last = s.clone();
                    if s.contains("\"ready\":true") {
                        ready = true;
                        break;
                    }
                }
                Err(e) => eprintln!("[live] eval error: {e}"),
            }
        }
        assert!(ready, "page never became ready; last probe: {last}");

        // The init script ran in the (post-challenge) document.
        let init = eval_wait(&host, "typeof window.__nepuReady", Duration::from_secs(20)).unwrap();
        assert_eq!(init, "\"function\"", "INIT_JS did not run: {init}");

        // Real content rendered: the NEPU listing cards are present.
        let cards = eval_wait(
            &host,
            "document.querySelectorAll('div.list-movie').length",
            Duration::from_secs(20),
        )
        .unwrap();
        eprintln!("[live] card count: {cards}");
        let n: i64 = cards.parse().unwrap_or(0);
        assert!(n > 0, "expected listing cards, got {cards}");

        // The exact eval wrapper the resolver pump uses also round-trips.
        let wrapped = eval_wait(
            &host,
            "(function(){try{return {v:(document.title)};}catch(__e){return {e:String(__e)};}})()",
            Duration::from_secs(20),
        )
        .unwrap();
        eprintln!("[live] wrapped title: {wrapped}");
        assert!(wrapped.contains("\"v\""), "wrapper result not a value: {wrapped}");

        assert!(host.page_loads() > 0, "no page-load events observed");
        eprintln!("[live] page_loads = {}", host.page_loads());
    }

}
