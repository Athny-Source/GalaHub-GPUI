//! MP3: the mpv *process* half — spawn `mpv.exe` with the MP2 child-window
//! `--wid` and the MP1 IPC pipe, then drive it from a small session object.
//!
//! The Tauri app embeds `libmpv-2.dll` in-process; this port runs mpv as a
//! child process (`--wid=<child hwnd>` from `mpv_window`, JSON IPC from
//! `mpv_ipc`). `PlayerSession` owns that child + the IPC client and offers the
//! operations the floating player bar needs: `load`, `poll` (time-pos /
//! duration / pause / volume / idle), `toggle_pause`, `seek_by` (10 s skip),
//! `seek_to`, `nudge_volume` / `set_volume`, `quit`.
//!
//! Honesty rules: a missing `mpv.exe` is an `Err` naming the path; a property
//! mpv answers with `null` stays an `Err`; `poll` reports `active: false` only
//! when mpv itself says `idle-active` is true. Nothing is fabricated.

use std::path::Path;
use std::process::{Child, Command, Stdio};

use crate::mpv_ipc::{
    apply_media_prefs, bare_pipe_name, ipc_server_arg, pipe_name, LoadMode, MediaPrefs, MpvIpc,
    PipeTransport,
};

/// Player-bar volume range (mpv allows more; the UI slider is 0-100).
pub const VOLUME_MIN: f64 = 0.0;
pub const VOLUME_MAX: f64 = 100.0;
/// Step for the bar skip buttons (+/-10 s).
pub const SKIP_SECS: f64 = 10.0;

/// The mpv command line for the embedded player. Pure so the shape is tested
/// without an mpv binary: no terminal/OSC, stays idle between files, attaches
/// to the MP2 child window when `wid_arg` is non-empty, opens the MP1 IPC pipe,
/// and optionally loads `file` last (after `--` so a leading `-` is safe).
pub fn player_args(wid_arg: &str, pipe: &str, file: Option<&str>) -> Vec<String> {
    let mut args = vec![
        "--no-terminal".to_string(),
        "--idle=yes".to_string(),
        "--osc=no".to_string(),
        "--input-default-bindings=no".to_string(),
        "--input-vo-keyboard=no".to_string(),
    ];
    if !wid_arg.trim().is_empty() {
        args.push(format!("--wid={}", wid_arg.trim()));
    }
    args.push(ipc_server_arg(pipe));
    if let Some(f) = file {
        args.push("--".to_string());
        args.push(f.to_string());
    }
    args
}

/// Clamp a requested volume to the bar range 0-100; non-finite is an error
/// (never silently coerced to a fake number).
pub fn check_volume(v: f64) -> Result<f64, String> {
    if !v.is_finite() {
        return Err("volume must be a finite number".to_string());
    }
    Ok(v.clamp(VOLUME_MIN, VOLUME_MAX))
}

/// One poll of the player. `active` mirrors mpv `idle-active == false`; the
/// other fields are mpv own property values (zeroes while idle only because
/// mpv has nothing loaded — `active: false` is the honest signal).
#[derive(Clone, Debug, PartialEq)]
pub struct PlayState {
    pub active: bool,
    pub path: String,
    pub position: f64,
    pub duration: f64,
    pub paused: bool,
    pub volume: f64,
}

impl PlayState {
    /// Fraction 0..=1 for the bar progress line (0 when unknown/zero).
    pub fn progress(&self) -> f64 {
        if self.active && self.duration > 0.0 && self.position.is_finite() {
            (self.position / self.duration).clamp(0.0, 1.0)
        } else {
            0.0
        }
    }
}

/// A running mpv child + its IPC client. Dropping the session kills the child.
pub struct PlayerSession {
    ipc: MpvIpc,
    child: Option<Child>,
    pipe: String,
}

impl PlayerSession {
    /// Wrap an arbitrary IPC client (tests / already-connected transports).
    /// A session built this way has no child process to kill on drop.
    pub fn with_ipc(ipc: MpvIpc, pipe: &str) -> PlayerSession {
        PlayerSession {
            ipc,
            child: None,
            pipe: pipe.to_string(),
        }
    }

    /// Spawn `mpv.exe` with the MP2 `wid_arg` and connect the MP1 named pipe.
    /// `Err` when the binary is missing (honest path in the message), the
    /// spawn fails, the pipe never appears, or prefs could not be applied
    /// (the child is killed again in every failure branch).
    pub fn spawn(mpv_exe: &Path, wid_arg: &str, prefs: &MediaPrefs) -> Result<PlayerSession, String> {
        if !mpv_exe.is_file() {
            return Err(format!("mpv executable not found at {}", mpv_exe.display()));
        }
        let pipe = pipe_name(std::process::id());
        #[cfg(unix)]
        {
            // A Unix socket file left by a crashed earlier session blocks mpv's
            // bind ("Address already in use"); the path is per-pid, so removing
            // a stale one is safe.
            let _ = std::fs::remove_file(&pipe);
        }
        // mpv prepends `\\.\pipe\` itself: hand it the bare name, keep the
        // full path for our own client connection.
        let args = player_args(wid_arg, bare_pipe_name(&pipe), None);
        let mut cmd = Command::new(mpv_exe);
        cmd.args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("spawn {}: {e}", mpv_exe.display()))?;
        let transport = match PipeTransport::connect(&pipe) {
            Ok(t) => t,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("mpv ipc {pipe}: {e}"));
            }
        };
        let mut ipc = MpvIpc::new(Box::new(transport));
        if let Err(e) = apply_media_prefs(&mut ipc, prefs) {
            let _ = ipc.quit();
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("apply media prefs: {e}"));
        }
        Ok(PlayerSession {
            ipc,
            child: Some(child),
            pipe,
        })
    }

    pub fn pipe(&self) -> &str {
        &self.pipe
    }

    /// Replace whatever is playing with `path` (mpv `loadfile ... replace`).
    pub fn load(&mut self, path: &str) -> Result<(), String> {
        self.ipc.loadfile(path, LoadMode::Replace)
    }

    /// Set mpv's `force-media-title` (the label the UI shows for a resolved
    /// stream whose URL is just plumbing).
    pub fn set_media_title(&mut self, title: &str) -> Result<(), String> {
        self.ipc
            .set_property("force-media-title", serde_json::json!(title))
    }

    /// Load `path` after setting mpv's `http-header-fields` to `headers` (the
    /// `Referer: …,User-Agent: …` string a resolver produced for a guarded
    /// stream). `None`/empty **clears** any headers a previous load set, so a
    /// local file or a different source never inherits stale ones.
    pub fn load_with_headers(&mut self, path: &str, headers: Option<&str>) -> Result<(), String> {
        let h = headers.unwrap_or("").trim().to_string();
        self.ipc.set_property("http-header-fields", serde_json::json!(h))?;
        self.ipc.loadfile(path, LoadMode::Replace)
    }

    /// Ask mpv for the current state. Only `idle-active` is fatal (mpv gone /
    /// unresponsive): once it answers `false` the file is loaded and playing, so
    /// the rest are read **best-effort**. A live/HLS stream legitimately has
    /// `duration` / `time-pos` / `path` still unavailable for a moment right
    /// after the first frame; requiring them made `poll()` error out and left
    /// `player_playing` false, so the embedded video child was never shown even
    /// though mpv was playing audio (the audio-only bug). Missing values fall
    /// back to honest defaults (0.0 / false / "") — `active` is never faked.
    pub fn poll(&mut self) -> Result<PlayState, String> {
        let idle = self.ipc.get_bool("idle-active")?;
        if idle {
            return Ok(PlayState {
                active: false,
                path: String::new(),
                position: 0.0,
                duration: 0.0,
                paused: false,
                volume: 0.0,
            });
        }
        Ok(PlayState {
            active: true,
            path: self.ipc.get_string("path").unwrap_or_default(),
            position: self.ipc.time_pos().unwrap_or(0.0),
            duration: self.ipc.duration().unwrap_or(0.0),
            paused: self.ipc.pause().unwrap_or(false),
            volume: self.ipc.volume().unwrap_or(0.0),
        })
    }

    /// Flip pause and return the new paused flag (read back from mpv).
    pub fn toggle_pause(&mut self) -> Result<bool, String> {
        let paused = self.ipc.pause()?;
        self.ipc.set_pause(!paused)?;
        self.ipc.pause()
    }

    pub fn set_paused(&mut self, paused: bool) -> Result<(), String> {
        self.ipc.set_pause(paused)
    }

    /// Relative seek (`seek <delta> relative`, mpv clamps to the file), then
    /// read `time-pos` back so the bar shows the position mpv reports, not
    /// the requested one.
    pub fn seek_by(&mut self, delta_secs: f64) -> Result<f64, String> {
        if !delta_secs.is_finite() {
            return Err("seek delta must be a finite number".to_string());
        }
        let arg = format!("{delta_secs}");
        self.ipc.command(&["seek", &arg, "relative"])?;
        self.ipc.time_pos()
    }

    /// Absolute seek to `secs` (negative clamps to 0), read back from mpv.
    pub fn seek_to(&mut self, secs: f64) -> Result<f64, String> {
        if !secs.is_finite() {
            return Err("seek position must be a finite number".to_string());
        }
        let target = secs.max(0.0);
        let arg = format!("{target}");
        self.ipc.command(&["seek", &arg, "absolute"])?;
        self.ipc.time_pos()
    }

    /// Change volume by `delta` within 0-100, return the value mpv confirms.
    pub fn nudge_volume(&mut self, delta: f64) -> Result<f64, String> {
        if !delta.is_finite() {
            return Err("volume delta must be a finite number".to_string());
        }
        let cur = self.ipc.volume()?;
        let target = check_volume(cur + delta)?;
        self.ipc.set_volume(target)?;
        self.ipc.volume()
    }

    /// Set absolute volume (0-100), return the value mpv confirms.
    pub fn set_volume(&mut self, v: f64) -> Result<f64, String> {
        let target = check_volume(v)?;
        self.ipc.set_volume(target)?;
        self.ipc.volume()
    }

    /// Ask mpv to quit and reap the child. Tolerates an already-closed pipe.
    pub fn quit(&mut self) {
        let _ = self.ipc.quit();
        if let Some(mut child) = self.child.take() {
            for _ in 0..20 {
                match child.try_wait() {
                    Ok(Some(_)) => return,
                    Ok(None) => std::thread::sleep(std::time::Duration::from_millis(25)),
                    Err(_) => break,
                }
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for PlayerSession {
    fn drop(&mut self) {
        self.quit();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mpv_ipc::IpcTransport;
    use serde_json::{json, Value};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    /// Scripted mpv: keeps properties, simulates loadfile/seek/quit, and
    /// answers `get_property` from the map (missing -> null, like real mpv).
    struct SimPipe {
        props: Arc<Mutex<HashMap<String, Value>>>,
        sent: Arc<Mutex<Vec<Value>>>,
        closed: Arc<Mutex<bool>>,
    }

    impl SimPipe {
        fn new() -> (MpvIpc, Arc<Mutex<HashMap<String, Value>>>, Arc<Mutex<Vec<Value>>>) {
            let props: Arc<Mutex<HashMap<String, Value>>> = Arc::new(Mutex::new(HashMap::new()));
            props
                .lock()
                .unwrap()
                .insert("idle-active".into(), json!(true));
            let sent = Arc::new(Mutex::new(Vec::new()));
            let closed = Arc::new(Mutex::new(false));
            let pipe = SimPipe {
                props: props.clone(),
                sent: sent.clone(),
                closed,
            };
            (MpvIpc::new(Box::new(pipe)), props, sent)
        }
    }

    impl IpcTransport for SimPipe {
        fn write_line(&mut self, line: &str) -> Result<(), String> {
            if *self.closed.lock().unwrap() {
                return Err("mpv ipc closed".to_string());
            }
            let v: Value = serde_json::from_str(line).map_err(|e| e.to_string())?;
            self.sent.lock().unwrap().push(v);
            Ok(())
        }

        fn read_line(&mut self) -> Result<String, String> {
            let req = {
                let s = self.sent.lock().unwrap();
                s.last().cloned().ok_or_else(|| "mpv ipc closed".to_string())?
            };
            let id = req.get("request_id").cloned().unwrap_or(Value::Null);
            let cmd: Vec<Value> = req
                .get("command")
                .and_then(|c| c.as_array())
                .cloned()
                .unwrap_or_default();
            let op = cmd.first().and_then(|v| v.as_str()).unwrap_or("");
            let mut answered = true;
            let mut data: Option<Value> = None;
            match op {
                "get_property" => {
                    let name = cmd.get(1).and_then(|v| v.as_str()).unwrap_or("");
                    let p = self.props.lock().unwrap();
                    data = Some(p.get(name).cloned().unwrap_or(Value::Null));
                }
                "set_property" => {
                    let name = cmd.get(1).and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let val = cmd.get(2).cloned().unwrap_or(Value::Null);
                    self.props.lock().unwrap().insert(name, val);
                }
                "loadfile" => {
                    let path = cmd.get(1).and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let mut p = self.props.lock().unwrap();
                    p.insert("idle-active".into(), json!(false));
                    p.insert("path".into(), json!(path));
                    p.insert("time-pos".into(), json!(0.0));
                    p.insert("duration".into(), json!(600.0));
                    p.insert("pause".into(), json!(false));
                    p.entry("volume".into()).or_insert(json!(70.0));
                }
                "seek" => {
                    let raw = cmd.get(1).and_then(|v| v.as_str()).unwrap_or("0");
                    let val: f64 = raw.parse().unwrap_or(0.0);
                    let mode = cmd.get(2).and_then(|v| v.as_str()).unwrap_or("relative");
                    let mut p = self.props.lock().unwrap();
                    let dur = p.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let cur = p.get("time-pos").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let target = if mode == "absolute" { val } else { cur + val };
                    let target = target.clamp(0.0, dur);
                    p.insert("time-pos".into(), json!(target));
                }
                "quit" => {
                    *self.closed.lock().unwrap() = true;
                }
                _ => answered = false,
            }
            let reply = if answered {
                if let Some(d) = data {
                    json!({"request_id": id, "error": "success", "data": d})
                } else {
                    json!({"request_id": id, "error": "success"})
                }
            } else {
                json!({"request_id": id, "error": "unsupported"})
            };
            Ok(reply.to_string())
        }
    }

    fn session() -> (PlayerSession, Arc<Mutex<Vec<Value>>>) {
        let (ipc, _props, sent) = SimPipe::new();
        (PlayerSession::with_ipc(ipc, "galahub-mpv-test"), sent)
    }

    #[test]
    fn player_args_shape() {
        let a = player_args("12345", "galahub-mpv-9", None);
        assert!(a.contains(&"--wid=12345".to_string()), "{a:?}");
        assert!(a.contains(&"--input-ipc-server=galahub-mpv-9".to_string()), "{a:?}");
        assert!(a.contains(&"--no-terminal".to_string()));
        assert!(a.contains(&"--idle=yes".to_string()));
        assert!(!a.contains(&"--".to_string()));

        let no_wid = player_args("  ", "p", None);
        assert!(no_wid.iter().all(|x| !x.starts_with("--wid")), "{no_wid:?}");

        let with_file = player_args("1", "p", Some("C:/v/-weird.mkv"));
        let n = with_file.len();
        assert_eq!(&with_file[n - 2], "--");
        assert_eq!(&with_file[n - 1], "C:/v/-weird.mkv");
    }

    #[test]
    fn spawn_missing_mpv_is_an_honest_error() {
        let dir = std::env::temp_dir().join(format!("galahub-player-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("mpv.exe");
        let prefs = MediaPrefs::default();
        let err = match PlayerSession::spawn(&exe, "42", &prefs) {
            Ok(_) => panic!("missing exe must not spawn"),
            Err(e) => e,
        };
        assert!(err.contains("mpv executable not found"), "{err}");
        assert!(err.contains("mpv.exe"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn poll_is_idle_before_anything_is_loaded() {
        let (mut s, _sent) = session();
        let st = s.poll().unwrap();
        assert!(!st.active);
        assert_eq!(st.position, 0.0);
        assert_eq!(st.progress(), 0.0);
    }

    #[test]
    fn load_then_poll_reports_mpv_values() {
        let (mut s, sent) = session();
        s.load("C:/videos/a b.mkv").unwrap();
        let st = s.poll().unwrap();
        assert!(st.active);
        assert_eq!(st.path, "C:/videos/a b.mkv");
        assert_eq!(st.duration, 600.0);
        assert_eq!(st.position, 0.0);
        assert!(!st.paused);
        assert_eq!(st.volume, 70.0);
        assert_eq!(st.progress(), 0.0);
        let s_ = sent.lock().unwrap();
        assert_eq!(s_[0]["command"], json!(["loadfile", "C:/videos/a b.mkv", "replace"]));
    }

    #[test]
    fn poll_is_best_effort_when_a_live_stream_has_no_duration_or_position() {
        // A live/HLS stream answers idle-active=false while duration / time-pos /
        // path are still unavailable. poll() must still report active (so the
        // embedded video child is shown) with honest empty/zero defaults — never
        // an error that leaves `player_playing` stuck false (the audio-only bug).
        let (ipc, props, _sent) = SimPipe::new();
        {
            let mut p = props.lock().unwrap();
            p.insert("idle-active".into(), json!(false));
            p.remove("duration");
            p.remove("time-pos");
            p.remove("path");
            p.remove("pause");
            p.remove("volume");
        }
        let mut s = PlayerSession::with_ipc(ipc, "galahub-mpv-test");
        let st = s.poll().unwrap();
        assert!(st.active, "active follows idle-active only");
        assert_eq!(st.duration, 0.0);
        assert_eq!(st.position, 0.0);
        assert_eq!(st.path, "");
        assert!(!st.paused);
        assert_eq!(st.volume, 0.0);
    }

    #[test]
    fn toggle_pause_roundtrips() {
        let (mut s, _sent) = session();
        s.load("C:/v/a.mkv").unwrap();
        assert!(s.toggle_pause().unwrap());
        assert!(s.poll().unwrap().paused);
        assert!(!s.toggle_pause().unwrap());
        assert!(!s.poll().unwrap().paused);
    }

    #[test]
    fn seek_by_and_seek_to_read_back_clamped_position() {
        let (mut s, sent) = session();
        s.load("C:/v/a.mkv").unwrap();
        assert_eq!(s.seek_by(SKIP_SECS).unwrap(), 10.0);
        assert_eq!(s.seek_by(-100.0).unwrap(), 0.0);
        assert_eq!(s.seek_to(120.5).unwrap(), 120.5);
        assert_eq!(s.seek_to(9999.0).unwrap(), 600.0);
        assert_eq!(s.seek_to(-5.0).unwrap(), 0.0);
        let s_ = sent.lock().unwrap();
        let seeks: Vec<&Value> = s_
            .iter()
            .filter(|v| v["command"][0] == "seek")
            .map(|v| &v["command"])
            .collect();
        assert_eq!(seeks[0], &json!(["seek", "10", "relative"]));
        assert_eq!(seeks[2], &json!(["seek", "120.5", "absolute"]));
    }

    #[test]
    fn non_finite_seek_and_volume_are_errors() {
        let (mut s, _sent) = session();
        s.load("C:/v/a.mkv").unwrap();
        assert!(s.seek_by(f64::NAN).unwrap_err().contains("finite"));
        assert!(s.seek_to(f64::INFINITY).unwrap_err().contains("finite"));
        assert!(s.nudge_volume(f64::NAN).unwrap_err().contains("finite"));
        assert!(s.set_volume(f64::NAN).unwrap_err().contains("finite"));
    }

    #[test]
    fn volume_nudge_and_set_clamp_to_0_100() {
        let (mut s, _sent) = session();
        s.load("C:/v/a.mkv").unwrap();
        assert_eq!(s.nudge_volume(50.0).unwrap(), 100.0);
        assert_eq!(s.nudge_volume(-500.0).unwrap(), 0.0);
        assert_eq!(s.set_volume(55.5).unwrap(), 55.5);
        assert_eq!(s.set_volume(250.0).unwrap(), 100.0);
    }

    #[test]
    fn quit_sends_quit_and_drop_is_safe() {
        let (mut s, sent) = session();
        s.load("C:/v/a.mkv").unwrap();
        s.quit();
        {
            let s_ = sent.lock().unwrap();
            assert!(s_.iter().any(|v| v["command"] == json!(["quit"])));
        }
        s.quit();
        drop(s);
    }
}
