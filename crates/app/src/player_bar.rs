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
    galahub_core::paths::repo_root()
        .join("vendor")
        .join("mpv")
        .join("mpv.exe")
}

/// The honest label when `mpv.exe` is not on disk: names the exact path.
pub fn missing_mpv_note(mpv_path: &str) -> String {
    format!(
        "mpv not found at {mpv_path} — playback is unavailable until vendor/mpv/mpv.exe is present."
    )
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

    #[test]
    fn mpv_exe_path_is_under_vendor() {
        let p = mpv_exe_path();
        let s = p.to_string_lossy().replace('\\', "/");
        assert!(s.ends_with("vendor/mpv/mpv.exe"), "{s}");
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
