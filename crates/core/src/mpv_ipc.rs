//! mpv control — the player-facing half of `E:/MediaHub/src-tauri/src/mpv.rs`,
//! spoken over mpv's JSON IPC instead of the in-process `libmpv-2.dll` FFI.
//!
//! The Tauri app calls libmpv directly; the GPUI port runs `mpv` as a child
//! (MP2 embeds its window via `--wid`) and talks to it on a Windows named pipe
//! (`--input-ipc-server=\.\pipe\<name>`, one JSON object per line). This
//! module is the transport-agnostic client: request/response framing, event
//! skipping, property get/set, `loadfile`, and the getters the player bar
//! needs (`time-pos`, `duration`, `pause`, `volume`). It also carries the
//! pure preference helpers ported from the source (`MediaPrefs`,
//! `media_prefs_mpv_props`, `clamp_sub_delay`, `SPDIF_CODECS`).
//!
//! Nothing here fabricates state: a property mpv answers with `null` (or an
//! error) is an honest `Err`, never a default number.

use std::collections::VecDeque;
use std::io::Write;
#[cfg(test)]
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::db;

/// Codec list mpv is told to byte-stream out (passthrough) when the toggle is
/// on. Deliberately excludes formats no AVR accepts; empty string = off.
pub const SPDIF_CODECS: &str = "ac3,eac3,dts,dts-hd,truehd";

pub const SETTING_ALANG: &str = "mpv_alang";
pub const SETTING_SLANG: &str = "mpv_slang";
pub const SETTING_PASSTHROUGH: &str = "mpv_audio_passthrough";

/// Events kept for a later poll (the player bar reads property-change events
/// on its tick). Bounded so a long session cannot grow it without limit.
pub const EVENT_QUEUE_CAP: usize = 256;

/// How long `connect` retries opening the pipe while mpv starts up.
pub const CONNECT_TIMEOUT: Duration = Duration::from_millis(3000);

/// How long a single `read_line` waits for the next line before treating a
/// hung mpv as unresponsive (finding A3-08). A reader thread does the blocking
/// pipe read; this is the bounded wait on its channel, so a stalled mpv can
/// never block the caller (the UI thread) forever.
pub const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// Overall per-`request` wait. A stream of unrelated events must not loop
/// forever either, so a request gives up after this long.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Wait for one line from a reader thread, returning a timeout error instead of
/// blocking forever. Factored out so the timeout path is unit-testable without a
/// real named pipe.
#[cfg(test)]
fn recv_line(rx: &Receiver<Result<String, String>>, timeout: Duration) -> Result<String, String> {
    match rx.recv_timeout(timeout) {
        Ok(r) => r,
        Err(RecvTimeoutError::Timeout) => {
            Err(format!("mpv ipc read timed out after {}s", timeout.as_secs()))
        }
        Err(RecvTimeoutError::Disconnected) => Err("mpv ipc closed".to_string()),
    }
}

/// Clamp a requested subtitle delay to a sane, mpv-safe range (±60 s).
pub fn clamp_sub_delay(seconds: f64) -> f64 {
    if !seconds.is_finite() {
        return 0.0;
    }
    seconds.clamp(-60.0, 60.0)
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct MediaPrefs {
    /// mpv `alang` — preferred audio-language list, e.g. "jpn,eng" (empty = none).
    pub alang: String,
    /// mpv `slang` — preferred subtitle-language list, e.g. "eng,en" (empty = none).
    pub slang: String,
    /// Byte-stream the raw audio (mpv `audio-spdif`).
    pub passthrough: bool,
}

fn truthy(v: &str) -> bool {
    let t = v.trim();
    t != "0" && !t.eq_ignore_ascii_case("false")
}

/// Read the persisted preferences from `conn` (never fails; defaults are empty
/// + off). Same keys and truthiness rule as the reference's `read_setting`.
pub fn media_prefs_from_settings(conn: &Connection) -> MediaPrefs {
    let read = |k: &str| db::settings_get(conn, k).ok().flatten();
    MediaPrefs {
        alang: read(SETTING_ALANG).unwrap_or_default(),
        slang: read(SETTING_SLANG).unwrap_or_default(),
        passthrough: read(SETTING_PASSTHROUGH).map(|v| truthy(&v)).unwrap_or(false),
    }
}

/// The exact mpv `(property, value)` writes a preference set applies. Empty
/// alang/slang clear the preference; passthrough off clears the codec list.
pub fn media_prefs_mpv_props(alang: &str, slang: &str, passthrough: bool) -> Vec<(&'static str, String)> {
    vec![
        ("alang", alang.trim().to_string()),
        ("slang", slang.trim().to_string()),
        (
            "audio-spdif",
            if passthrough { SPDIF_CODECS.to_string() } else { String::new() },
        ),
    ]
}

/// IPC endpoint path for an mpv instance owned by `pid` (the GPUI process).
///
/// Windows: a named pipe under the `\\.\pipe\` namespace. Unix (Linux/macOS):
/// a Unix-domain socket file in `$XDG_RUNTIME_DIR` (or `/tmp`) — mpv's
/// `--input-ipc-server` accepts a socket path there.
pub fn pipe_name(pid: u32) -> String {
    #[cfg(windows)]
    {
        format!(r"\\.\pipe\galahub-mpv-{pid}")
    }
    #[cfg(not(windows))]
    {
        let dir = std::env::var("XDG_RUNTIME_DIR")
            .ok()
            .filter(|s| !s.trim().is_empty() && std::path::Path::new(s).is_dir())
            .unwrap_or_else(|| "/tmp".to_string());
        format!("{dir}/galahub-mpv-{pid}.sock")
    }
}

/// The mpv command-line option that turns the IPC server on.
pub fn ipc_server_arg(pipe: &str) -> String {
    format!("--input-ipc-server={pipe}")
}

/// mpv on Windows adds the `\\.\pipe\` namespace itself, so it must be
/// handed the **bare** name (`galahub-mpv-<pid>`). Passing the full
/// `\\.\pipe\...` path makes it create a pipe literally named
/// `pipe\galahub-mpv-<pid>`, which the client (opening `\\.\pipe\<name>`)
/// can never connect to — the old "os error 3" playback failure.
pub fn bare_pipe_name(pipe: &str) -> &str {
    pipe.strip_prefix(r"\\.\pipe\").unwrap_or(pipe)
}

/// Byte-stream transport for one JSON line in, one JSON line out.
pub trait IpcTransport {
    fn write_line(&mut self, line: &str) -> Result<(), String>;
    fn read_line(&mut self) -> Result<String, String>;
}

/// Real Windows named-pipe transport: opens `\\\\.\\pipe\\<name>` read+write,
/// retrying briefly while the freshly spawned mpv creates the pipe.
///
/// One handle, no reader thread. The earlier design duplicated the handle
/// (`File::try_clone`) and parked a blocking `read_until` in a worker thread;
/// measured against mpv v0.42 that wedged after the first reply: the pipe
/// delivered EOF, then the next `WriteFile` blocked until the process died
/// (the playback freeze seen live). Instead the pipe is **peeked**
/// (`PeekNamedPipe`) and read only when bytes are available, inside a bounded
/// wait; nothing ever blocks indefinitely (finding A3-08 kept).
#[derive(Debug)]
pub struct PipeTransport {
    #[cfg(windows)]
    file: std::fs::File,
    /// Unix socket writer half (a `try_clone` of the connected stream).
    #[cfg(unix)]
    writer: std::os::unix::net::UnixStream,
    /// Unix socket reader half with a short read timeout so reads stay bounded.
    #[cfg(unix)]
    reader: std::os::unix::net::UnixStream,
    /// Bytes read from the pipe that do not yet form a complete line.
    pending: Vec<u8>,
}

#[cfg(windows)]
mod win {
    unsafe extern "system" {
        pub fn PeekNamedPipe(
            h: *mut core::ffi::c_void,
            buf: *mut core::ffi::c_void,
            n: u32,
            read: *mut u32,
            avail: *mut u32,
            left: *mut u32,
        ) -> i32;
    }
}

impl PipeTransport {
    pub fn connect(pipe: &str) -> Result<PipeTransport, String> {
        Self::connect_within(pipe, CONNECT_TIMEOUT)
    }

    /// Same as [`connect`](Self::connect) with an explicit retry window.
    pub fn connect_within(pipe: &str, timeout: Duration) -> Result<PipeTransport, String> {
        let deadline = Instant::now() + timeout;
        loop {
            #[cfg(windows)]
            let attempt: Result<PipeTransport, std::io::Error> = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(pipe)
                .map(|file| PipeTransport { file, pending: Vec::new() });
            #[cfg(unix)]
            let attempt: Result<PipeTransport, std::io::Error> =
                std::os::unix::net::UnixStream::connect(pipe).and_then(|stream| {
                    let reader = stream.try_clone()?;
                    reader.set_read_timeout(Some(Duration::from_millis(200)))?;
                    Ok(PipeTransport {
                        writer: stream,
                        reader,
                        pending: Vec::new(),
                    })
                });
            match attempt {
                Ok(t) => return Ok(t),
                Err(e) => {
                    if Instant::now() >= deadline {
                        return Err(format!("open {pipe}: {e}"));
                    }
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
        }
    }
}

impl IpcTransport for PipeTransport {
    fn write_line(&mut self, line: &str) -> Result<(), String> {
        #[cfg(windows)]
        {
            self.file
                .write_all(line.as_bytes())
                .and_then(|_| self.file.write_all(b"\n"))
                .and_then(|_| self.file.flush())
                .map_err(|e| format!("mpv ipc write: {e}"))
        }
        #[cfg(unix)]
        {
            self.writer
                .write_all(line.as_bytes())
                .and_then(|_| self.writer.write_all(b"\n"))
                .and_then(|_| self.writer.flush())
                .map_err(|e| format!("mpv ipc write: {e}"))
        }
    }

    fn read_line(&mut self) -> Result<String, String> {
        let deadline = Instant::now() + READ_TIMEOUT;
        loop {
            // A complete line already buffered?
            if let Some(pos) = self.pending.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = self.pending.drain(..=pos).collect();
                return Ok(String::from_utf8_lossy(&line).into_owned());
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "mpv ipc read timed out after {}s",
                    READ_TIMEOUT.as_secs()
                ));
            }
            #[cfg(windows)]
            {
                use std::os::windows::io::AsRawHandle;
                let h = self.file.as_raw_handle();
                let mut avail: u32 = 0;
                let ok = unsafe {
                    win::PeekNamedPipe(
                        h as *mut core::ffi::c_void,
                        std::ptr::null_mut(),
                        0,
                        std::ptr::null_mut(),
                        &mut avail,
                        std::ptr::null_mut(),
                    )
                };
                if ok == 0 {
                    // Broken pipe / mpv gone: report it honestly.
                    return Err("mpv ipc closed".to_string());
                }
                if avail > 0 {
                    let mut buf = [0u8; 4096];
                    match std::io::Read::read(&mut self.file, &mut buf) {
                        Ok(0) => return Err("mpv ipc closed".to_string()),
                        Ok(n) => {
                            self.pending.extend_from_slice(&buf[..n]);
                            continue;
                        }
                        Err(e) => return Err(format!("mpv ipc read: {e}")),
                    }
                }
            }
            #[cfg(unix)]
            {
                let mut buf = [0u8; 4096];
                match std::io::Read::read(&mut self.reader, &mut buf) {
                    Ok(0) => return Err("mpv ipc closed".to_string()),
                    Ok(n) => {
                        self.pending.extend_from_slice(&buf[..n]);
                        continue;
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock
                                | std::io::ErrorKind::TimedOut
                                | std::io::ErrorKind::Interrupted
                        ) => {}
                    Err(e) => return Err(format!("mpv ipc read: {e}")),
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// `loadfile`'s playback mode argument.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadMode {
    Replace,
    Append,
    AppendPlay,
}

impl LoadMode {
    pub fn as_str(self) -> &'static str {
        match self {
            LoadMode::Replace => "replace",
            LoadMode::Append => "append",
            LoadMode::AppendPlay => "append-play",
        }
    }
}

/// A synchronous mpv JSON IPC client. One request at a time; asynchronous
/// `event` lines that arrive while waiting are queued for [`take_event`].
pub struct MpvIpc {
    transport: Box<dyn IpcTransport>,
    next_id: u64,
    events: VecDeque<Value>,
    /// Overall budget for a single [`request`](Self::request) (guards against an
    /// endless stream of unrelated events as well as a hung pipe).
    request_timeout: Duration,
}

impl MpvIpc {
    pub fn new(transport: Box<dyn IpcTransport>) -> MpvIpc {
        MpvIpc {
            transport,
            next_id: 0,
            events: VecDeque::new(),
            request_timeout: REQUEST_TIMEOUT,
        }
    }

    /// Override the per-request total timeout (used by tests to keep them fast).
    pub fn with_request_timeout(mut self, timeout: Duration) -> MpvIpc {
        self.request_timeout = timeout;
        self
    }

    /// Connect to the named pipe mpv was started with.
    pub fn connect(pipe: &str) -> Result<MpvIpc, String> {
        let t = PipeTransport::connect(pipe)?;
        Ok(MpvIpc::new(Box::new(t)))
    }

    /// Send one command (`["get_property", "time-pos"]`, …) with a fresh
    /// `request_id` and wait for the matching response. Returns its `data`
    /// (absent for commands like `set_property`). An mpv error string (e.g.
    /// `property unavailable`) is surfaced as `Err`; events seen meanwhile
    /// are queued, never dropped.
    pub fn request(&mut self, command: Vec<Value>) -> Result<Option<Value>, String> {
        let label = command
            .first()
            .and_then(|v| v.as_str())
            .unwrap_or("command")
            .to_string();
        let id = self.next_id + 1;
        let line = json!({ "command": command, "request_id": id }).to_string();
        self.transport.write_line(&line)?;
        self.next_id = id;
        let deadline = Instant::now() + self.request_timeout;
        loop {
            if Instant::now() >= deadline {
                return Err(format!(
                    "mpv {label}: timed out after {}s",
                    self.request_timeout.as_secs()
                ));
            }
            let raw = self.transport.read_line()?;
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let msg: Value = serde_json::from_str(trimmed)
                .map_err(|e| format!("mpv ipc: bad json ({e}): {trimmed}"))?;
            if let Some(rid) = msg.get("request_id").and_then(|v| v.as_u64()) {
                if rid == id {
                    let err = msg
                        .get("error")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown error");
                    if err != "success" {
                        return Err(format!("mpv {label}: {err}"));
                    }
                    return Ok(msg.get("data").cloned());
                }
                // A response to some earlier request we already gave up on.
                continue;
            }
            if msg.get("event").is_some() {
                if self.events.len() >= EVENT_QUEUE_CAP {
                    self.events.pop_front();
                }
                self.events.push_back(msg);
            }
        }
    }

    /// String-arg convenience over [`request`](Self::request).
    pub fn command(&mut self, args: &[&str]) -> Result<Option<Value>, String> {
        let cmd: Vec<Value> = args.iter().map(|a| Value::String((*a).to_string())).collect();
        self.request(cmd)
    }

    /// Raw JSON value of a property (may be `Value::Null` when mpv has none).
    pub fn get_property(&mut self, name: &str) -> Result<Value, String> {
        Ok(self.command(&["get_property", name])?.unwrap_or(Value::Null))
    }

    /// Set a property to a JSON value (string, number, bool).
    pub fn set_property(&mut self, name: &str, value: Value) -> Result<(), String> {
        self.request(vec![
            Value::String("set_property".to_string()),
            Value::String(name.to_string()),
            value,
        ])?;
        Ok(())
    }

    /// Numeric property; `null`, a missing value or a non-number is an
    /// honest error naming the property (never a fabricated 0.0).
    pub fn get_f64(&mut self, name: &str) -> Result<f64, String> {
        let v = self.get_property(name)?;
        match &v {
            Value::Number(n) => n
                .as_f64()
                .ok_or_else(|| format!("mpv returned no {name}")),
            Value::String(s) => s
                .trim()
                .parse::<f64>()
                .map_err(|_| format!("mpv returned no {name} (got {s:?})")),
            Value::Null => Err(format!("mpv returned no {name}")),
            other => Err(format!("mpv returned no {name} (got {other})")),
        }
    }

    /// Boolean property (`pause`, `fullscreen`, …); `null` is an honest error.
    pub fn get_bool(&mut self, name: &str) -> Result<bool, String> {
        let v = self.get_property(name)?;
        match v {
            Value::Bool(b) => Ok(b),
            Value::Null => Err(format!("mpv returned no {name}")),
            other => Err(format!("mpv returned no {name} (got {other})")),
        }
    }

    /// String property; `null` is an honest error.
    pub fn get_string(&mut self, name: &str) -> Result<String, String> {
        let v = self.get_property(name)?;
        match v {
            Value::String(s) => Ok(s),
            Value::Null => Err(format!("mpv returned no {name}")),
            other => Err(format!("mpv returned no {name} (got {other})")),
        }
    }

    /// Load a file (path or URL). `Replace` stops the current file first.
    pub fn loadfile(&mut self, path: &str, mode: LoadMode) -> Result<(), String> {
        self.command(&["loadfile", path, mode.as_str()])?;
        Ok(())
    }

    pub fn time_pos(&mut self) -> Result<f64, String> {
        self.get_f64("time-pos")
    }

    pub fn duration(&mut self) -> Result<f64, String> {
        self.get_f64("duration")
    }

    pub fn pause(&mut self) -> Result<bool, String> {
        self.get_bool("pause")
    }

    pub fn set_pause(&mut self, paused: bool) -> Result<(), String> {
        self.set_property("pause", Value::Bool(paused))
    }

    pub fn volume(&mut self) -> Result<f64, String> {
        self.get_f64("volume")
    }

    pub fn set_volume(&mut self, volume: f64) -> Result<(), String> {
        if !volume.is_finite() {
            return Err("volume must be a finite number".to_string());
        }
        self.set_property("volume", json!(volume))
    }

    /// Live subtitle delay (seconds) read from mpv.
    pub fn sub_delay(&mut self) -> Result<f64, String> {
        self.get_f64("sub-delay")
    }

    /// Set the subtitle delay (clamped to ±60 s) and return the value mpv
    /// actually holds afterwards — read back, never an echo.
    pub fn set_sub_delay(&mut self, seconds: f64) -> Result<f64, String> {
        let clamped = clamp_sub_delay(seconds);
        self.set_property("sub-delay", json!(clamped))?;
        self.get_f64("sub-delay")
            .map_err(|_| "set sub-delay but could not read it back".to_string())
    }

    /// Ask mpv to report changes of `name` with the given integer `id`.
    pub fn observe_property(&mut self, id: u64, name: &str) -> Result<(), String> {
        self.request(vec![
            Value::String("observe_property".to_string()),
            json!(id),
            Value::String(name.to_string()),
        ])?;
        Ok(())
    }

    pub fn unobserve_property(&mut self, id: u64) -> Result<(), String> {
        self.request(vec![Value::String("unobserve_property".to_string()), json!(id)])?;
        Ok(())
    }

    /// Ask mpv to exit. A closed pipe right after `quit` is treated as
    /// success (the process is gone by design).
    pub fn quit(&mut self) -> Result<(), String> {
        match self.command(&["quit"]) {
            Ok(_) => Ok(()),
            Err(e) if e.contains("closed") || e.contains("broken pipe") => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Oldest queued async event, if any.
    pub fn take_event(&mut self) -> Option<Value> {
        self.events.pop_front()
    }

    pub fn pending_events(&self) -> usize {
        self.events.len()
    }
}

/// Push an already-read [`MediaPrefs`] onto a live mpv instance: `alang` and
/// `slang` govern the next `loadfile`, `audio-spdif` takes effect at once.
/// Every property is attempted; the first error is returned.
pub fn apply_media_prefs(ipc: &mut MpvIpc, prefs: &MediaPrefs) -> Result<(), String> {
    let mut first_err: Option<String> = None;
    for (prop, val) in media_prefs_mpv_props(&prefs.alang, &prefs.slang, prefs.passthrough) {
        if let Err(e) = ipc.set_property(prop, Value::String(val)) {
            if first_err.is_none() {
                first_err = Some(e);
            }
        }
    }
    match first_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    type Responder = Box<dyn FnMut(&[Value]) -> Result<Option<Value>, String> + Send>;

    /// Scripted in-memory pipe: records every JSON request line, answers it
    /// with the responder's data, and can inject raw lines (events, stale
    /// responses, garbage) ahead of the reply via `outgoing`.
    struct FakePipe {
        responder: Responder,
        sent: Arc<Mutex<Vec<Value>>>,
        outgoing: VecDeque<String>,
        incoming: VecDeque<String>,
    }

    impl FakePipe {
        fn new(responder: impl FnMut(&[Value]) -> Result<Option<Value>, String> + Send + 'static) -> FakePipe {
            FakePipe {
                responder: Box::new(responder),
                sent: Arc::new(Mutex::new(Vec::new())),
                outgoing: VecDeque::new(),
                incoming: VecDeque::new(),
            }
        }

        fn push_line(&mut self, line: String) {
            self.outgoing.push_back(line);
        }
    }

    impl IpcTransport for FakePipe {
        fn write_line(&mut self, line: &str) -> Result<(), String> {
            let v: Value = serde_json::from_str(line).map_err(|e| e.to_string())?;
            self.sent.lock().unwrap().push(v.clone());
            let id = v.get("request_id").cloned().unwrap_or(Value::Null);
            let cmd: Vec<Value> = v
                .get("command")
                .and_then(|c| c.as_array())
                .cloned()
                .unwrap_or_default();
            while let Some(extra) = self.outgoing.pop_front() {
                self.incoming.push_back(extra);
            }
            let reply = match (self.responder)(&cmd) {
                Ok(data) => {
                    let mut obj = serde_json::Map::new();
                    obj.insert("request_id".into(), id);
                    obj.insert("error".into(), Value::String("success".into()));
                    if let Some(d) = data {
                        obj.insert("data".into(), d);
                    }
                    Value::Object(obj).to_string()
                }
                Err(e) => json!({ "request_id": id, "error": e }).to_string(),
            };
            self.incoming.push_back(reply);
            Ok(())
        }

        fn read_line(&mut self) -> Result<String, String> {
            self.incoming.pop_front().ok_or_else(|| "mpv ipc closed".to_string())
        }
    }

    /// A pipe whose responder keeps property writes so getters read back what
    /// was set (like a live mpv).
    fn stateful_pipe() -> (MpvIpc, Arc<Mutex<HashMap<String, Value>>>, Arc<Mutex<Vec<Value>>>) {
        let state: Arc<Mutex<HashMap<String, Value>>> = Arc::new(Mutex::new(HashMap::new()));
        let st = state.clone();
        let pipe = FakePipe::new(move |cmd| {
            let op = cmd.first().and_then(|v| v.as_str()).unwrap_or("");
            match op {
                "set_property" => {
                    let name = cmd.get(1).and_then(|v| v.as_str()).unwrap_or("").to_string();
                    st.lock().unwrap().insert(name, cmd.get(2).cloned().unwrap_or(Value::Null));
                    Ok(None)
                }
                "get_property" => {
                    let name = cmd.get(1).and_then(|v| v.as_str()).unwrap_or("");
                    let v = st.lock().unwrap().get(name).cloned().unwrap_or(Value::Null);
                    Ok(Some(v))
                }
                _ => Ok(None),
            }
        });
        let sent = pipe.sent.clone();
        (MpvIpc::new(Box::new(pipe)), state, sent)
    }

    #[test]
    fn request_framing_is_mpv_json_ipc() {
        let (mut ipc, _state, sent) = stateful_pipe();
        let _ = ipc.get_property("time-pos");
        let s = sent.lock().unwrap();
        assert_eq!(s.len(), 1);
        assert_eq!(s[0], json!({"command": ["get_property", "time-pos"], "request_id": 1}));
    }

    #[test]
    fn request_ids_increment_and_data_is_parsed() {
        let pipe = FakePipe::new(|cmd| {
            let name = cmd.get(1).and_then(|v| v.as_str()).unwrap_or("");
            Ok(Some(json!(if name == "time-pos" { 12.5 } else { 600.0 })))
        });
        let mut ipc = MpvIpc::new(Box::new(pipe));
        assert_eq!(ipc.time_pos().unwrap(), 12.5);
        assert_eq!(ipc.duration().unwrap(), 600.0);
        assert_eq!(ipc.next_id, 2);
    }

    #[test]
    fn events_are_skipped_and_queued_in_order() {
        let mut pipe = FakePipe::new(|_| Ok(Some(json!(42.0))));
        pipe.push_line(
            json!({"event": "property-change", "id": 1, "name": "time-pos", "data": 3.0}).to_string(),
        );
        pipe.push_line(json!({"event": "file-loaded"}).to_string());
        let mut ipc = MpvIpc::new(Box::new(pipe));
        assert_eq!(ipc.time_pos().unwrap(), 42.0);
        assert_eq!(ipc.pending_events(), 2);
        let e1 = ipc.take_event().unwrap();
        assert_eq!(e1["event"], "property-change");
        assert_eq!(e1["data"], 3.0);
        assert_eq!(ipc.take_event().unwrap()["event"], "file-loaded");
        assert!(ipc.take_event().is_none());
    }

    #[test]
    fn mpv_error_is_surfaced_not_defaulted() {
        let pipe = FakePipe::new(|_| Err("property unavailable".to_string()));
        let mut ipc = MpvIpc::new(Box::new(pipe));
        let err = ipc.time_pos().unwrap_err();
        assert!(err.contains("property unavailable"), "{err}");
        assert!(err.contains("get_property"), "{err}");
    }

    #[test]
    fn null_property_is_an_honest_error() {
        let pipe = FakePipe::new(|_| Ok(Some(Value::Null)));
        let mut ipc = MpvIpc::new(Box::new(pipe));
        assert_eq!(ipc.time_pos().unwrap_err(), "mpv returned no time-pos");
        assert_eq!(ipc.duration().unwrap_err(), "mpv returned no duration");
        assert_eq!(ipc.pause().unwrap_err(), "mpv returned no pause");
        assert_eq!(ipc.volume().unwrap_err(), "mpv returned no volume");
        assert_eq!(ipc.sub_delay().unwrap_err(), "mpv returned no sub-delay");
    }

    #[test]
    fn stale_request_id_is_skipped_until_match() {
        let mut pipe = FakePipe::new(|_| Ok(Some(json!(7.0))));
        pipe.push_line(json!({"request_id": 99, "error": "success", "data": 1.0}).to_string());
        let mut ipc = MpvIpc::new(Box::new(pipe));
        assert_eq!(ipc.time_pos().unwrap(), 7.0);
    }

    #[test]
    fn bad_json_line_is_an_error() {
        let mut pipe = FakePipe::new(|_| Ok(Some(json!(1.0))));
        pipe.push_line("not json at all".to_string());
        let mut ipc = MpvIpc::new(Box::new(pipe));
        assert!(ipc.time_pos().unwrap_err().contains("bad json"));
    }

    #[test]
    fn closed_pipe_is_an_error_but_quit_tolerates_it() {
        struct Closed;
        impl IpcTransport for Closed {
            fn write_line(&mut self, _: &str) -> Result<(), String> {
                Err("mpv ipc closed".to_string())
            }
            fn read_line(&mut self) -> Result<String, String> {
                Err("mpv ipc closed".to_string())
            }
        }
        let mut ipc = MpvIpc::new(Box::new(Closed));
        assert!(ipc.time_pos().unwrap_err().contains("closed"));
        assert!(ipc.quit().is_ok());
    }

    #[test]
    fn empty_lines_are_skipped() {
        let mut pipe = FakePipe::new(|_| Ok(Some(json!(2.5))));
        pipe.push_line(String::new());
        pipe.push_line("   ".to_string());
        let mut ipc = MpvIpc::new(Box::new(pipe));
        assert_eq!(ipc.time_pos().unwrap(), 2.5);
    }

    #[test]
    fn write_failure_propagates() {
        struct Broken;
        impl IpcTransport for Broken {
            fn write_line(&mut self, _: &str) -> Result<(), String> {
                Err("mpv ipc write: broken pipe".to_string())
            }
            fn read_line(&mut self) -> Result<String, String> {
                Err("mpv ipc closed".to_string())
            }
        }
        let mut ipc = MpvIpc::new(Box::new(Broken));
        assert!(ipc.loadfile("C:/a.mp4", LoadMode::Replace).unwrap_err().contains("broken pipe"));
    }

    #[test]
    fn loadfile_framing_carries_mode() {
        let (mut ipc, _state, sent) = stateful_pipe();
        ipc.loadfile("C:/videos/a b.mp4", LoadMode::Replace).unwrap();
        ipc.loadfile("https://example.test/x.m3u8", LoadMode::Append).unwrap();
        ipc.loadfile("D:/next.mkv", LoadMode::AppendPlay).unwrap();
        let s = sent.lock().unwrap();
        assert_eq!(s[0]["command"], json!(["loadfile", "C:/videos/a b.mp4", "replace"]));
        assert_eq!(s[1]["command"], json!(["loadfile", "https://example.test/x.m3u8", "append"]));
        assert_eq!(s[2]["command"], json!(["loadfile", "D:/next.mkv", "append-play"]));
    }

    #[test]
    fn set_property_sends_json_typed_values() {
        let (mut ipc, state, sent) = stateful_pipe();
        ipc.set_pause(true).unwrap();
        ipc.set_volume(55.5).unwrap();
        ipc.set_property("alang", Value::String("jpn,eng".into())).unwrap();
        let s = sent.lock().unwrap();
        assert_eq!(s[0]["command"], json!(["set_property", "pause", true]));
        assert_eq!(s[1]["command"], json!(["set_property", "volume", 55.5]));
        assert_eq!(s[2]["command"], json!(["set_property", "alang", "jpn,eng"]));
        let st = state.lock().unwrap();
        assert_eq!(st.get("pause"), Some(&json!(true)));
        assert_eq!(st.get("volume"), Some(&json!(55.5)));
    }

    #[test]
    fn pause_and_volume_roundtrip_through_mpv() {
        let (mut ipc, _state, _sent) = stateful_pipe();
        // nothing set yet: honest error, no fabricated default
        assert!(ipc.pause().is_err());
        assert!(ipc.volume().is_err());
        ipc.set_pause(false).unwrap();
        assert!(!ipc.pause().unwrap());
        ipc.set_volume(80.0).unwrap();
        assert_eq!(ipc.volume().unwrap(), 80.0);
        assert!(ipc.set_volume(f64::NAN).is_err());
    }

    #[test]
    fn numeric_string_property_is_accepted() {
        let pipe = FakePipe::new(|_| Ok(Some(Value::String("33.3".into()))));
        let mut ipc = MpvIpc::new(Box::new(pipe));
        assert_eq!(ipc.volume().unwrap(), 33.3);
    }

    #[test]
    fn sub_delay_set_clamps_and_reads_back_from_mpv() {
        let (mut ipc, state, _sent) = stateful_pipe();
        assert!(ipc.sub_delay().is_err());
        assert_eq!(ipc.set_sub_delay(9999.0).unwrap(), 60.0);
        assert_eq!(ipc.set_sub_delay(-0.25).unwrap(), -0.25);
        assert_eq!(state.lock().unwrap().get("sub-delay"), Some(&json!(-0.25)));
        // NaN clamps to 0.0, never propagates into mpv
        assert_eq!(ipc.set_sub_delay(f64::NAN).unwrap(), 0.0);
    }

    #[test]
    fn sub_delay_readback_failure_is_honest() {
        // set succeeds but the read-back answers null: error, not the echo.
        let pipe = FakePipe::new(|cmd| {
            let op = cmd.first().and_then(|v| v.as_str()).unwrap_or("");
            if op == "get_property" {
                Ok(Some(Value::Null))
            } else {
                Ok(None)
            }
        });
        let mut ipc = MpvIpc::new(Box::new(pipe));
        let err = ipc.set_sub_delay(0.5).unwrap_err();
        assert!(err.contains("could not read it back"), "{err}");
    }

    #[test]
    fn observe_property_framing() {
        let (mut ipc, _state, sent) = stateful_pipe();
        ipc.observe_property(1, "time-pos").unwrap();
        ipc.unobserve_property(1).unwrap();
        let s = sent.lock().unwrap();
        assert_eq!(s[0]["command"], json!(["observe_property", 1, "time-pos"]));
        assert_eq!(s[1]["command"], json!(["unobserve_property", 1]));
    }

    #[test]
    fn clamp_sub_delay_matches_reference() {
        assert_eq!(clamp_sub_delay(0.3), 0.3);
        assert_eq!(clamp_sub_delay(-0.1), -0.1);
        assert_eq!(clamp_sub_delay(9999.0), 60.0);
        assert_eq!(clamp_sub_delay(-9999.0), -60.0);
        assert_eq!(clamp_sub_delay(f64::NAN), 0.0);
        assert_eq!(clamp_sub_delay(f64::INFINITY), 0.0);
    }

    #[test]
    fn passthrough_maps_to_audio_spdif_codecs() {
        let p = media_prefs_mpv_props("jpn,eng", "eng", true);
        assert_eq!(p[0], ("alang", "jpn,eng".to_string()));
        assert_eq!(p[1], ("slang", "eng".to_string()));
        assert_eq!(p[2], ("audio-spdif", SPDIF_CODECS.to_string()));
    }

    #[test]
    fn passthrough_off_clears_codec_list() {
        let p = media_prefs_mpv_props("", "", false);
        assert_eq!(p[2], ("audio-spdif", String::new()));
    }

    #[test]
    fn prefs_are_trimmed() {
        let p = media_prefs_mpv_props("  jpn ", " eng ", false);
        assert_eq!(p[0].1, "jpn");
        assert_eq!(p[1].1, "eng");
    }

    #[test]
    fn prefs_from_settings_default_and_readback() {
        let conn = Connection::open_in_memory().unwrap();
        // missing settings table -> defaults, never a panic
        assert_eq!(
            media_prefs_from_settings(&conn),
            MediaPrefs { alang: String::new(), slang: String::new(), passthrough: false }
        );
        conn.execute_batch("CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
            .unwrap();
        conn.execute_batch(
            "INSERT INTO settings VALUES ('mpv_alang','jpn,eng'),('mpv_slang','eng'),('mpv_audio_passthrough','1');",
        )
        .unwrap();
        let p = media_prefs_from_settings(&conn);
        assert_eq!(p.alang, "jpn,eng");
        assert_eq!(p.slang, "eng");
        assert!(p.passthrough);
        conn.execute("UPDATE settings SET value='false' WHERE key='mpv_audio_passthrough'", [])
            .unwrap();
        assert!(!media_prefs_from_settings(&conn).passthrough);
        conn.execute("UPDATE settings SET value='0' WHERE key='mpv_audio_passthrough'", [])
            .unwrap();
        assert!(!media_prefs_from_settings(&conn).passthrough);
        conn.execute("UPDATE settings SET value='yes' WHERE key='mpv_audio_passthrough'", [])
            .unwrap();
        assert!(media_prefs_from_settings(&conn).passthrough);
    }

    #[test]
    fn apply_media_prefs_sends_all_three_properties() {
        let (mut ipc, state, sent) = stateful_pipe();
        let prefs = MediaPrefs {
            alang: " jpn ".into(),
            slang: "eng".into(),
            passthrough: true,
        };
        apply_media_prefs(&mut ipc, &prefs).unwrap();
        let s = sent.lock().unwrap();
        assert_eq!(s[0]["command"], json!(["set_property", "alang", "jpn"]));
        assert_eq!(s[1]["command"], json!(["set_property", "slang", "eng"]));
        assert_eq!(s[2]["command"], json!(["set_property", "audio-spdif", SPDIF_CODECS]));
        let st = state.lock().unwrap();
        assert_eq!(st.get("audio-spdif"), Some(&json!(SPDIF_CODECS)));
    }

    #[test]
    fn apply_media_prefs_attempts_all_and_returns_first_error() {
        let pipe = FakePipe::new(|cmd| {
            if cmd.get(1).and_then(|v| v.as_str()) == Some("alang") {
                Err("property unavailable".to_string())
            } else {
                Ok(None)
            }
        });
        let sent = pipe.sent.clone();
        let mut ipc = MpvIpc::new(Box::new(pipe));
        let prefs = MediaPrefs { alang: "jpn".into(), slang: "eng".into(), passthrough: false };
        let err = apply_media_prefs(&mut ipc, &prefs).unwrap_err();
        assert!(err.contains("property unavailable"), "{err}");
        // the later properties were still written
        assert_eq!(sent.lock().unwrap().len(), 3);
    }

    #[cfg(windows)]
    #[test]
    fn pipe_name_and_ipc_arg_shape() {
        let p = pipe_name(4321);
        // Windows named pipes live under the `\\.\pipe\` namespace: TWO leading
        // backslashes. The old single-backslash form (`\.\pipe\...`) is a
        // relative path — mpv created a pipe named `pipe\galahub-mpv-N` and the
        // client open failed with os error 3 (verified with mpv v0.42).
        assert_eq!(p, r"\\.\pipe\galahub-mpv-4321");
        assert_eq!(ipc_server_arg(&p), r"--input-ipc-server=\\.\pipe\galahub-mpv-4321");
    }

    #[cfg(unix)]
    #[test]
    fn pipe_name_and_ipc_arg_shape() {
        let p = pipe_name(4321);
        assert!(p.ends_with("/galahub-mpv-4321.sock"), "{p}");
        assert_eq!(ipc_server_arg(&p), format!("--input-ipc-server={p}"));
    }

    #[test]
    fn bare_pipe_name_strips_the_namespace_prefix() {
        // A bare name is returned unchanged on every platform.
        assert_eq!(bare_pipe_name("galahub-mpv-9"), "galahub-mpv-9");
        assert_eq!(bare_pipe_name(r"\\.\pipe\x"), "x");
        #[cfg(windows)]
        {
            let full = pipe_name(4321);
            assert_eq!(full, r"\\.\pipe\galahub-mpv-4321");
            assert_eq!(bare_pipe_name(&full), "galahub-mpv-4321");
        }
        #[cfg(unix)]
        {
            // Unix sockets are real paths, not a `\\.\pipe\` namespace: passed through.
            let full = pipe_name(4321);
            assert_eq!(bare_pipe_name(&full), full);
        }
    }

    #[test]
    fn connect_to_missing_pipe_is_an_honest_error() {
        #[cfg(windows)]
        let missing = r"\.\pipe\galahub-no-such-pipe-xyz";
        #[cfg(unix)]
        let missing = "/tmp/galahub-no-such-pipe-xyz.sock";
        let err = PipeTransport::connect_within(missing, Duration::from_millis(40)).unwrap_err();
        assert!(err.contains("galahub-no-such-pipe-xyz"), "{err}");
    }

    #[test]
    fn get_string_and_event_queue_is_bounded() {
        let mut pipe = FakePipe::new(|_| Ok(Some(Value::String("idle".into()))));
        for i in 0..(EVENT_QUEUE_CAP + 10) {
            pipe.push_line(json!({"event": "log-message", "n": i}).to_string());
        }
        let mut ipc = MpvIpc::new(Box::new(pipe));
        assert_eq!(ipc.get_string("idle-active").unwrap(), "idle");
        assert_eq!(ipc.pending_events(), EVENT_QUEUE_CAP);
        // oldest events are dropped, newest kept
        assert_eq!(ipc.take_event().unwrap()["n"], 10);
    }

    #[test]
    fn recv_line_times_out_when_no_data(/* A3-08 */) {
        let (tx, rx) = std::sync::mpsc::channel::<Result<String, String>>();
        // Nothing sent -> a bounded wait returns a timeout error, never blocks.
        let err = recv_line(&rx, Duration::from_millis(30)).unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        // A disconnected channel is an honest "closed", not a timeout.
        drop(tx);
        let err = recv_line(&rx, Duration::from_millis(30)).unwrap_err();
        assert!(err.contains("closed"), "{err}");
    }

    #[test]
    fn request_times_out_against_an_unresponsive_mpv(/* A3-08 */) {
        // A transport that answers every read with an unrelated event and never
        // the matching request_id: the request must give up on its total budget
        // rather than loop forever.
        struct EndlessEvents;
        impl IpcTransport for EndlessEvents {
            fn write_line(&mut self, _: &str) -> Result<(), String> {
                Ok(())
            }
            fn read_line(&mut self) -> Result<String, String> {
                Ok(r#"{"event":"tick","id":1}"#.to_string())
            }
        }
        let mut ipc =
            MpvIpc::new(Box::new(EndlessEvents)).with_request_timeout(Duration::from_millis(40));
        let err = ipc.time_pos().unwrap_err();
        assert!(err.contains("timed out"), "{err}");
    }
}
