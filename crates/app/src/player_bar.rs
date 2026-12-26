//! MP3b — pure, unit-testable logic for the floating now-playing pill.
//!
//! Nothing here touches GPUI or the filesystem beyond building a path: the
//! shell (`shell.rs`) owns the live `PlayerSession` and paints the pill, while
//! this module holds the decisions that are cheap to test in isolation:
//! the idle-hide state machine, `mm:ss` formatting, the volume clamp, the
//! basename title, and the honest "mpv not found at …" label.
//!
//! All formatting is honest: an unknown/negative time is `--:--`, never a
//! fabricated `00:00`.

use std::path::PathBuf;

use crate::theme;

use galahub_core::mpv_ipc::MpvIpc;

/// A second mpv IPC client used by the player control bar for the properties
/// `PlayerSession` does not expose (`speed`, `mute`, `sub-visibility`,
/// `panscan`, and the read-only `video-params/aspect`). mpv's Windows named
/// pipe accepts multiple concurrent clients (verified live: two clients read
/// and write the same properties), so this is a clean way to drive controls
/// without touching the core session's private client.
pub struct MpvCtl {
    ipc: MpvIpc,
}

impl MpvCtl {
    /// Connect to the session's pipe (the full `\\.\pipe\<name>` path from
    /// `PlayerSession::pipe()`).
    pub fn connect(pipe: &str) -> Result<MpvCtl, String> {
        MpvIpc::connect(pipe).map(|ipc| MpvCtl { ipc })
    }

    /// `set_property volume <v>`.
    pub fn set_volume(&mut self, v: f64) -> Result<(), String> {
        self.ipc.set_property("volume", serde_json::json!(v))
    }

    /// `set_property mute <bool>`.
    pub fn set_mute(&mut self, muted: bool) -> Result<(), String> {
        self.ipc.set_property("mute", serde_json::json!(muted))
    }

    /// `set_property speed <factor>`.
    pub fn set_speed(&mut self, speed: f64) -> Result<(), String> {
        self.ipc.set_property("speed", serde_json::json!(speed))
    }

    /// `set_property sub-visibility <bool>`.
    pub fn set_sub_visibility(&mut self, on: bool) -> Result<(), String> {
        self.ipc.set_property("sub-visibility", serde_json::json!(on))
    }

    /// `set_property panscan` — 1.0 for the Fill (cover) mode, 0.0 for Fit/Windowed.
    pub fn set_panscan(&mut self, on: bool) -> Result<(), String> {
        self.ipc.set_property("panscan", serde_json::json!(if on { 1.0 } else { 0.0 }))
    }

    /// The current source video aspect (`video-params/aspect`), or `None` while
    /// mpv has not reported one (a fit/fill rect then falls back to 16:9).
    pub fn get_aspect(&mut self) -> Option<f32> {
        self.ipc
            .get_property("video-params/aspect")
            .ok()
            .and_then(|v| v.as_f64())
            .map(|f| f as f32)
            .filter(|f| f.is_finite() && *f > 0.0)
    }

    /// One snapshot of mpv's playback timelines for the Twitch ad-break
    /// heuristic (`galahub_core::twitch::analyze` consumed it). Best-effort:
    /// a property mpv cannot answer stays `NaN`/`0`/`false` — never fabricated.
    /// `loaded` is a non-empty `path`.
    pub fn twitch_sample(&mut self) -> galahub_core::twitch::PlaySample {
        use galahub_core::twitch::PlaySample;
        let loaded = self
            .ipc
            .get_string("path")
            .map(|p| !p.trim().is_empty())
            .unwrap_or(false);
        PlaySample {
            loaded,
            video_pts: self.ipc.get_f64("video-pts").unwrap_or(f64::NAN),
            audio_pts: self.ipc.get_f64("audio-pts").unwrap_or(f64::NAN),
            fps: self.ipc.get_f64("estimated-vf-fps").unwrap_or(0.0),
            paused_for_cache: self.ipc.get_bool("paused-for-cache").unwrap_or(false),
            paused: self.ipc.get_bool("pause").unwrap_or(false),
            eof: self.ipc.get_bool("eof-reached").unwrap_or(false),
            idle: self.ipc.get_bool("core-idle").unwrap_or(true),
            time_pos: self.ipc.get_f64("time-pos").unwrap_or(0.0),
            duration: self.ipc.get_f64("duration").unwrap_or(0.0),
        }
    }
}

/// Second step for the bar skip buttons (`±10 s`) — mirrors
/// `galahub_core::player::SKIP_SECS`.
pub const SKIP_SECS: f64 = 10.0;
/// One click of the volume `-`/`+` buttons.
pub const VOLUME_STEP: f64 = 5.0;

/// Honest note shown next to a save that the write gate refused.
pub const HISTORY_GATE_OFF_NOTE: &str =
    "writes are disabled — set GALAHUB_ALLOW_WRITES=1 and restart to record watch_history (hub.db untouched).";

/// The bundled mpv executable inside the repo (`<root>/vendor/mpv/mpv.exe`).
/// The path is built from `paths::repo_root()`; callers must still check
/// `is_file()` before spawning (nothing is vendored yet — the honest outcome
/// is [`missing_mpv_note`]).
pub fn mpv_exe_path() -> PathBuf {
    #[cfg(windows)]
    {
        galahub_core::paths::repo_root()
            .join("vendor")
            .join("mpv")
            .join("mpv.exe")
    }
    #[cfg(not(windows))]
    {
        // Linux/Unix: the app runs the system mpv (distro package). `GALAHUB_MPV`
        // overrides it; otherwise the first `mpv` found on PATH, else the
        // conventional `/usr/bin/mpv` (missing_mpv_note then names it honestly).
        if let Ok(p) = std::env::var("GALAHUB_MPV") {
            if !p.trim().is_empty() {
                return PathBuf::from(p);
            }
        }
        if let Some(paths) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&paths) {
                let cand = dir.join("mpv");
                if cand.is_file() {
                    return cand;
                }
            }
        }
        PathBuf::from("/usr/bin/mpv")
    }
}

/// The honest label when `mpv.exe` is not on disk: names the exact path.
pub fn missing_mpv_note(mpv_path: &str) -> String {
    #[cfg(windows)]
    {
        format!(
            "mpv not found at {mpv_path} — playback is unavailable until vendor/mpv/mpv.exe is present."
        )
    }
    #[cfg(not(windows))]
    {
        format!(
            "mpv not found at {mpv_path} — install mpv (e.g. `sudo dnf install mpv`) or set GALAHUB_MPV."
        )
    }
}

/// `mm:ss` (or a longer `mm:ss` when minutes exceed 99) for a finite,
/// non-negative second count. Anything else — negative, NaN, infinity — is
/// `--:--` (unknown), never a fake `00:00`.
pub fn fmt_time(secs: f64) -> String {
    if !secs.is_finite() || secs < 0.0 {
        return "--:--".to_string();
    }
    let total = secs.floor() as u64;
    let m = total / 60;
    let s = total % 60;
    format!("{m:02}:{s:02}")
}

/// Clamp a requested volume to the bar range `0..=100`; a non-finite value is
/// reported as `0` (the muted end) rather than a fabricated number.
pub fn clamp_volume(v: f64) -> f64 {
    if !v.is_finite() {
        return 0.0;
    }
    v.clamp(0.0, 100.0)
}

/// The `mm:ss` label for the elapsed side of the bar (0-prefixed, unknown-safe).
pub fn elapsed_label(position: f64) -> String {
    fmt_time(position)
}

/// The bar title: the basename of the playing path (a URL keeps its last
/// segment). An empty path yields an empty string; a path with no file name
/// part is shown verbatim so nothing is silently dropped.
pub fn media_title(path: &str) -> String {
    let t = path.trim();
    if t.is_empty() {
        return String::new();
    }
    std::path::Path::new(t)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| t.to_string())
}

/// Idle-hide state machine for the floating pill: it counts seconds since the
/// pointer last moved over the bar. The bar auto-hides once
/// [`theme::PLAYER_IDLE_HIDE_SECS`] have passed without a move over it, and —
/// independently — never paints while nothing is playing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct IdleHide {
    idle_secs: f32,
}

impl IdleHide {
    /// How long the bar stays up after the pointer stops moving over it.
    pub const HIDE_AFTER: f32 = theme::PLAYER_IDLE_HIDE_SECS;

    pub fn new() -> Self {
        Self { idle_secs: 0.0 }
    }

    /// Seconds since the pointer last moved over the bar (test/inspection hook;
    /// the shell drives the timer through [`IdleHide::tick`]/`visible`).
    #[allow(dead_code)] // asserted by the player_bar unit tests
    pub fn idle_secs(&self) -> f32 {
        self.idle_secs
    }

    /// Advance the idle clock by `dt` seconds; `dt <= 0` is ignored so a
    /// zero/negative tick can never rewind the timer.
    pub fn tick(&mut self, dt: f32) {
        if dt > 0.0 {
            self.idle_secs += dt;
        }
    }

    /// The pointer moved over the pill: keep the bar awake.
    pub fn pointer_over_bar(&mut self) {
        self.idle_secs = 0.0;
    }

    /// Force the bar hidden (e.g. playback stopped) regardless of the pointer.
    pub fn hide_now(&mut self) {
        self.idle_secs = Self::HIDE_AFTER;
    }

    /// Whether the pill should paint right now. Delegates to the single shared
    /// rule in `theme::player_bar_visible` so the theme test stays authoritative.
    pub fn visible(&self, playing: bool) -> bool {
        theme::player_bar_visible(playing, self.idle_secs)
    }
}

impl Default for IdleHide {
    fn default() -> Self {
        Self::new()
    }
}

// ═══════════════════════ playback controls (owner feedback item 8) ═══════════
///
/// A pure **view model** for the player control strip. `shell.rs` maps each
/// [`ControlButton`] to a real GPUI element (its own `on_click`), so the layout
/// stays testable here and the shell keeps the live `PlayerSession`/`Context`.
/// No GPUI, no I/O — take the model in, get the buttons out.

use crate::webview::player_ctrl::{PlayerPrefs, PlayerView, WindowMode};

/// The action a control-strip button dispatches (the shell owns the handler).
#[allow(dead_code)] // dispatched by the wave-2 shell wiring (not landed yet)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlAction {
    /// Leave the player view back to the previous route.
    Back,
    /// Toggle mpv pause.
    TogglePlay,
    /// Seek back one [`SKIP_SECS`].
    SkipBack,
    /// Seek forward one [`SKIP_SECS`].
    SkipForward,
    /// Volume down one [`PlayerPrefs::adjust_volume`] step.
    VolumeDown,
    /// Volume up one step (also unmutes).
    VolumeUp,
    /// Open/close the settings (`⚙`) panel that edits the [`PlayerPrefs`].
    OpenSettings,
    /// Flip the window mode between Fit and Fill.
    ToggleFitFill,
    /// Toggle fullscreen (whole-window video).
    ToggleFullscreen,
    /// Toggle the small corner PiP child window.
    TogglePip,
}

/// One control-strip button: a glyph, an accessible label, whether it is
/// currently "on" (an active toggle), and whether it is enabled.
#[allow(dead_code)] // rendered by the wave-2 shell wiring (not landed yet)
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ControlButton {
    pub action: ControlAction,
    pub glyph: &'static str,
    pub label: &'static str,
    pub active: bool,
    pub enabled: bool,
}

/// Build the ordered control strip for the current player `view` and prefs.
/// `paused` drives the play/pause glyph; `settings_open` highlights the `⚙`.
/// Every button is honest: its `active` flag reflects the real model state.
#[allow(dead_code)] // consumed by the wave-2 shell wiring (not landed yet)
pub fn control_strip(
    view: &PlayerView,
    prefs: &PlayerPrefs,
    paused: bool,
    settings_open: bool,
) -> Vec<ControlButton> {
    let fit_fill_active = matches!(view.mode, WindowMode::Fit | WindowMode::Fill);
    vec![
        ControlButton { action: ControlAction::Back, glyph: "◀", label: "Back", active: false, enabled: true },
        ControlButton {
            action: ControlAction::TogglePlay,
            glyph: if paused { "▶" } else { "▮▮" },
            label: if paused { "Play" } else { "Pause" },
            active: false,
            enabled: true,
        },
        ControlButton { action: ControlAction::SkipBack, glyph: "◀◀", label: "Back 10s", active: false, enabled: true },
        ControlButton { action: ControlAction::SkipForward, glyph: "▶▶", label: "Forward 10s", active: false, enabled: true },
        ControlButton { action: ControlAction::VolumeDown, glyph: "−", label: "Volume down", active: false, enabled: true },
        ControlButton {
            action: ControlAction::VolumeUp,
            glyph: if prefs.muted { "♪" } else { "+" },
            label: if prefs.muted { "Unmute / volume up" } else { "Volume up" },
            active: prefs.muted,
            enabled: true,
        },
        ControlButton {
            action: ControlAction::OpenSettings,
            glyph: "⚙",
            label: "Settings",
            active: settings_open,
            enabled: true,
        },
        ControlButton {
            action: ControlAction::ToggleFitFill,
            glyph: if view.mode == WindowMode::Fill { "▣" } else { "▢" },
            label: "Fit / Fill",
            active: fit_fill_active,
            enabled: true,
        },
        ControlButton {
            action: ControlAction::ToggleFullscreen,
            glyph: "⛶",
            label: "Fullscreen",
            active: view.fullscreen,
            enabled: true,
        },
        ControlButton {
            action: ControlAction::TogglePip,
            glyph: "◱",
            label: "Picture-in-Picture",
            active: view.mode == WindowMode::Pip,
            enabled: true,
        },
    ]
}

/// One row of the settings (`⚙`) panel: a label and its honest current value.
#[allow(dead_code)] // rendered by the wave-2 shell wiring (not landed yet)
#[derive(Clone, Debug, PartialEq)]
pub struct PrefsRow {
    pub label: &'static str,
    pub value: String,
}

/// The settings-panel rows for the current [`PlayerPrefs`] — every value is the
/// real state (never a placeholder).
#[allow(dead_code)] // consumed by the wave-2 shell wiring (not landed yet)
pub fn prefs_rows(prefs: &PlayerPrefs) -> Vec<PrefsRow> {
    let vol = if prefs.volume.is_finite() { prefs.volume.round() as i64 } else { 0 };
    let track = |t: Option<u32>| match t {
        Some(n) => format!("#{n}"),
        None => "auto".to_string(),
    };
    vec![
        PrefsRow { label: "Volume", value: format!("{vol} / 130") },
        PrefsRow { label: "Muted", value: if prefs.muted { "on".into() } else { "off".into() } },
        PrefsRow { label: "Speed", value: format!("{:.2}×", prefs.speed) },
        PrefsRow { label: "Subtitles", value: if prefs.subtitles { "on".into() } else { "off".into() } },
        PrefsRow { label: "Audio track", value: track(prefs.audio_track) },
        PrefsRow { label: "Subtitle track", value: track(prefs.subtitle_track) },
    ]
}

#[cfg(test)]
mod control_tests {
    use super::*;

    fn all_actions_view() -> PlayerView {
        PlayerView::windowed()
    }

    #[test]
    fn strip_has_every_requested_control() {
        let v = all_actions_view();
        let p = PlayerPrefs::default();
        let strip = control_strip(&v, &p, false, false);
        let actions: Vec<ControlAction> = strip.iter().map(|b| b.action).collect();
        for want in [
            ControlAction::Back,
            ControlAction::TogglePlay,
            ControlAction::SkipBack,
            ControlAction::SkipForward,
            ControlAction::OpenSettings,
            ControlAction::ToggleFitFill,
            ControlAction::ToggleFullscreen,
            ControlAction::TogglePip,
        ] {
            assert!(actions.contains(&want), "missing {want:?} in {actions:?}");
        }
        // Back is the first button.
        assert_eq!(strip.first().map(|b| b.action), Some(ControlAction::Back));
    }

    #[test]
    fn play_pause_glyph_follows_the_paused_flag() {
        let v = all_actions_view();
        let p = PlayerPrefs::default();
        let playing = control_strip(&v, &p, false, false);
        let paused = control_strip(&v, &p, true, false);
        let toggle = |s: &[ControlButton]| {
            *s.iter().find(|b| b.action == ControlAction::TogglePlay).unwrap()
        };
        assert_eq!(toggle(&playing).glyph, "▮▮");
        assert_eq!(toggle(&paused).glyph, "▶");
        assert_eq!(toggle(&paused).label, "Play");
    }

    #[test]
    fn active_flags_track_the_model() {
        let p = PlayerPrefs::default();

        // Fullscreen toggle is active only when fullscreen.
        let mut v = PlayerView::windowed();
        let full = |s: &[ControlButton]| {
            s.iter().find(|b| b.action == ControlAction::ToggleFullscreen).unwrap().active
        };
        assert!(!full(&control_strip(&v, &p, false, false)));
        v.toggle_fullscreen();
        assert!(full(&control_strip(&v, &p, false, false)));

        // Fit/Fill is active in Fit or Fill, not Windowed.
        let pip = |s: &[ControlButton]| {
            s.iter().find(|b| b.action == ControlAction::TogglePip).unwrap().active
        };
        let ff = |s: &[ControlButton]| *s.iter().find(|b| b.action == ControlAction::ToggleFitFill).unwrap();
        let mut v2 = PlayerView::windowed();
        assert!(!ff(&control_strip(&v2, &p, false, false)).active);
        v2.set_mode(WindowMode::Fit);
        assert!(ff(&control_strip(&v2, &p, false, false)).active);
        v2.set_mode(WindowMode::Pip);
        assert!(!ff(&control_strip(&v2, &p, false, false)).active);
        assert!(pip(&control_strip(&v2, &p, false, false)));

        // Settings button is active while the panel is open.
        let settings = |s: &[ControlButton]| {
            s.iter().find(|b| b.action == ControlAction::OpenSettings).unwrap().active
        };
        assert!(!settings(&control_strip(&v2, &p, false, false)));
        assert!(settings(&control_strip(&v2, &p, false, true)));
    }

    #[test]
    fn prefs_rows_report_real_state() {
        let mut p = PlayerPrefs::default();
        p.volume = 42.0;
        p.toggle_mute();
        p.cycle_speed(1); // 1.25
        p.audio_track = Some(3);
        let rows = prefs_rows(&p);
        let value = |label: &str| rows.iter().find(|r| r.label == label).unwrap().value.clone();
        assert_eq!(value("Volume"), "42 / 130");
        assert_eq!(value("Muted"), "on");
        assert_eq!(value("Speed"), "1.25×");
        assert_eq!(value("Audio track"), "#3");
        assert_eq!(value("Subtitle track"), "auto");
        assert_eq!(value("Subtitles"), "on");
    }

    #[test]
    fn prefs_rows_non_finite_volume_is_honest_zero() {
        let p = PlayerPrefs { volume: f32::NAN, ..Default::default() };
        let rows = prefs_rows(&p);
        let vol = rows.iter().find(|r| r.label == "Volume").unwrap();
        assert_eq!(vol.value, "0 / 130");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fmt_time_is_mm_ss_and_unknown_safe() {
        assert_eq!(fmt_time(0.0), "00:00");
        assert_eq!(fmt_time(5.9), "00:05");
        assert_eq!(fmt_time(65.0), "01:05");
        assert_eq!(fmt_time(3599.0), "59:59");
        assert_eq!(fmt_time(3600.0), "60:00");
        assert_eq!(fmt_time(3661.0), "61:01");
        // Honest unknowns, never a fabricated zero.
        assert_eq!(fmt_time(-1.0), "--:--");
        assert_eq!(fmt_time(f64::NAN), "--:--");
        assert_eq!(fmt_time(f64::INFINITY), "--:--");
    }

    #[test]
    fn elapsed_label_matches_fmt_time() {
        assert_eq!(elapsed_label(90.0), "01:30");
        assert_eq!(elapsed_label(f64::NAN), "--:--");
    }

    #[test]
    fn clamp_volume_bounds_and_non_finite() {
        assert_eq!(clamp_volume(-20.0), 0.0);
        assert_eq!(clamp_volume(0.0), 0.0);
        assert_eq!(clamp_volume(55.5), 55.5);
        assert_eq!(clamp_volume(250.0), 100.0);
        assert_eq!(clamp_volume(f64::NAN), 0.0);
        assert_eq!(clamp_volume(f64::INFINITY), 0.0);
    }

    #[test]
    fn media_title_is_the_basename() {
        assert_eq!(media_title("C:/Videos/A Movie.mkv"), "A Movie.mkv");
        assert_eq!(media_title("https://cdn.example/a/b/z.mp4"), "z.mp4");
        assert_eq!(media_title("plainname"), "plainname");
        assert_eq!(media_title("   "), "");
        assert_eq!(media_title(""), "");
    }

    #[test]
    fn missing_mpv_note_names_the_path() {
        let n = missing_mpv_note("D:/GalaHub-GPUI/vendor/mpv/mpv.exe");
        assert!(n.contains("mpv not found at"), "{n}");
        assert!(n.contains("vendor/mpv/mpv.exe"), "{n}");
    }

    #[cfg(windows)]
    #[test]
    fn mpv_exe_path_is_under_vendor() {
        let p = mpv_exe_path();
        let s = p.to_string_lossy().replace('\\', "/");
        assert!(s.ends_with("vendor/mpv/mpv.exe"), "{s}");
    }

    #[cfg(not(windows))]
    #[test]
    fn mpv_exe_path_resolves_the_system_mpv() {
        // Unix: GALAHUB_MPV override, else `mpv` on PATH, else /usr/bin/mpv.
        let p = mpv_exe_path();
        let s = p.to_string_lossy();
        assert!(!s.is_empty(), "mpv path must never be empty");
        assert!(s.ends_with("mpv"), "{s}");
    }

    #[test]
    fn idle_hide_hides_after_three_idle_seconds() {
        let mut st = IdleHide::new();
        assert!(st.visible(true)); // just moved
        // 11 ticks of 0.25 s = 2.75 s -> still visible.
        for _ in 0..11 {
            st.tick(0.25);
        }
        assert!(st.visible(true), "idle={}", st.idle_secs());
        st.tick(0.25); // 3.00 s -> hidden
        assert!(!st.visible(true), "idle={}", st.idle_secs());
        assert_eq!(st.idle_secs(), 3.0);
    }

    #[test]
    fn pointer_over_bar_resets_the_timer() {
        let mut st = IdleHide::new();
        for _ in 0..11 {
            st.tick(0.25);
        }
        st.pointer_over_bar();
        assert_eq!(st.idle_secs(), 0.0);
        assert!(st.visible(true));
        st.tick(0.25);
        assert!(st.visible(true));
    }

    #[test]
    fn bar_is_hidden_whenever_nothing_plays() {
        let mut st = IdleHide::new();
        assert!(!st.visible(false));
        st.tick(0.25);
        assert!(!st.visible(false));
        st.pointer_over_bar();
        assert!(!st.visible(false));
    }

    #[test]
    fn hide_now_forces_hidden_even_with_pointer_reset() {
        let mut st = IdleHide::new();
        st.hide_now();
        assert!(!st.visible(true));
        st.pointer_over_bar();
        assert!(st.visible(true));
    }

    #[test]
    fn non_positive_tick_does_not_move_the_clock() {
        let mut st = IdleHide::new();
        st.tick(-1.0);
        st.tick(0.0);
        assert_eq!(st.idle_secs(), 0.0);
    }
}
