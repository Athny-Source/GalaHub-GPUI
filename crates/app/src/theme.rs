//! Design tokens + selectable colour themes ("ThemeId").
//!
//! The owner-approved set is anchored on the navy/gold "stream" palette
//! (see `docs/design/UI-DECISIONS.md`); the remaining ten reference palettes
//! (Ember, Midnight, Forest, Plum, Mono, Sunset, Ocean, Vanta, Daylight,
//! Bloom) are now first-class [`ThemeId`] variants with full [`Theme`] tables.
//!
//! Selection is a tiny process-global: [`set_active`] / [`active`] /
//! [`current`]. It defaults to [`ThemeId::Navy`], so behaviour is unchanged
//! until the shell wires the picker (wave 2 calls [`set_active`] from the
//! persisted `ui_theme` pref at startup).
//!
//! The token table is small and pure so `cargo test -p galahub-gpui` guards it
//! against accidental edits (`hex()` round-trips each `Rgba`, and every palette
//! is contrast-checked against WCAG relative luminance).

use std::sync::atomic::{AtomicU8, Ordering};

use gpui_kit::{Rgba, rgb, rgba};

/// Slim icon-only rail width (px) — UI-DECISIONS: "slim 64px icon-only".
pub const RAIL_W: f32 = 64.0;
/// Corner radii from the concept set (14–20px, pill tags).
pub const RADIUS_CARD: f32 = 14.0;
#[allow(dead_code)] // used by the panel pages in U2+
pub const RADIUS_PANEL: f32 = 18.0;
pub const RADIUS_PILL: f32 = 999.0;
/// UI type sizes (12–13px body).
pub const TEXT_UI: f32 = 12.5;
pub const TEXT_TAG: f32 = 11.0;

/// Seconds without input after which the now-playing pill auto-hides.
pub const PLAYER_IDLE_HIDE_SECS: f32 = 3.0;

#[derive(Debug, Clone, PartialEq)]
pub struct Theme {
    pub bg: Rgba,
    pub bg2: Rgba,
    pub bg3: Rgba,
    pub bg4: Rgba,
    pub surface2: Rgba,
    pub border: Rgba,
    pub border_strong: Rgba,
    pub hover_bg: Rgba,
    pub text: Rgba,
    pub text_dim: Rgba,
    pub text_faint: Rgba,
    pub accent: Rgba,
    pub accent_hover: Rgba,
    pub accent_soft: Rgba,
    pub on_accent: Rgba,
    pub danger: Rgba,
    pub ok: Rgba,
    /// Semantic "watched / done" marker colour (L7). A cool mint-teal kept in
    /// the navy family — distinct from the gold `accent` (selection/progress)
    /// and verified for contrast on the navy surfaces (see the test module).
    pub watched: Rgba,
    pub input_bg: Rgba,
    pub input_border: Rgba,
}

/// The palette selector. Display order matches the settings picker.
#[allow(dead_code)] // wave 1: public API consumed by the shell picker in wave 2
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ThemeId {
    Navy,
    Ember,
    Midnight,
    Forest,
    Plum,
    Mono,
    Sunset,
    Ocean,
    Vanta,
    Daylight,
    Bloom,
}

/// A four-swatch preview (page bg, panel bg, accent, primary text) used by the
/// picker tiles before wave 2 renders them.
#[allow(dead_code)] // wave 1: consumed by the shell picker in wave 2
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Swatch {
    pub bg: Rgba,
    pub bg2: Rgba,
    pub accent: Rgba,
    pub text: Rgba,
}

#[allow(dead_code)] // wave 1: consumed by the shell picker in wave 2
impl ThemeId {
    /// All themes in picker order (Navy first).
    pub const ALL: [ThemeId; 11] = [
        ThemeId::Navy,
        ThemeId::Ember,
        ThemeId::Midnight,
        ThemeId::Forest,
        ThemeId::Plum,
        ThemeId::Mono,
        ThemeId::Sunset,
        ThemeId::Ocean,
        ThemeId::Vanta,
        ThemeId::Daylight,
        ThemeId::Bloom,
    ];

    /// All themes in picker order.
    pub fn all() -> &'static [ThemeId] {
        &Self::ALL
    }

    /// Stable persisted id string (stored in `ui_theme`).
    pub fn id(self) -> &'static str {
        match self {
            ThemeId::Navy => "navy",
            ThemeId::Ember => "ember",
            ThemeId::Midnight => "midnight",
            ThemeId::Forest => "forest",
            ThemeId::Plum => "plum",
            ThemeId::Mono => "mono",
            ThemeId::Sunset => "sunset",
            ThemeId::Ocean => "ocean",
            ThemeId::Vanta => "vanta",
            ThemeId::Daylight => "daylight",
            ThemeId::Bloom => "bloom",
        }
    }

    /// Parse a persisted id string (case-insensitive, trimmed).
    pub fn from_id(s: &str) -> Option<ThemeId> {
        let k = s.trim().to_ascii_lowercase();
        Self::ALL.iter().copied().find(|t| t.id() == k.as_str())
    }

    /// Human display name shown in the picker.
    pub fn name(self) -> &'static str {
        match self {
            ThemeId::Navy => "Navy · stream",
            ThemeId::Ember => "Ember · warm",
            ThemeId::Midnight => "Midnight · cool",
            ThemeId::Forest => "Forest · green",
            ThemeId::Plum => "Plum · magenta",
            ThemeId::Mono => "Mono · greyscale",
            ThemeId::Sunset => "Sunset · dusk",
            ThemeId::Ocean => "Ocean · teal",
            ThemeId::Vanta => "Vanta · black",
            ThemeId::Daylight => "Daylight · light",
            ThemeId::Bloom => "Bloom · rose",
        }
    }

    /// One-line description of the palette mood.
    pub fn description(self) -> &'static str {
        match self {
            ThemeId::Navy => "Navy panels, gold accent",
            ThemeId::Ember => "Brown-charcoal surfaces, ember-orange accent",
            ThemeId::Midnight => "Deep blue-black, cool blue accent",
            ThemeId::Forest => "Dark green-black, pale green accent",
            ThemeId::Plum => "Dark purple-black, magenta accent",
            ThemeId::Mono => "Pure greyscale, white accent",
            ThemeId::Sunset => "Warm brown, orange-pink accent",
            ThemeId::Ocean => "Deep teal-navy, cyan accent",
            ThemeId::Vanta => "Near-black, gold accent",
            ThemeId::Daylight => "Light theme, dark text, strong blue accent",
            ThemeId::Bloom => "Dark rose-plum, pink accent",
        }
    }

    /// Four-colour preview of the palette.
    pub fn swatch(self) -> Swatch {
        let t = Theme::for_id(self);
        Swatch { bg: t.bg, bg2: t.bg2, accent: t.accent, text: t.text }
    }

    fn index(self) -> usize {
        match self {
            ThemeId::Navy => 0,
            ThemeId::Ember => 1,
            ThemeId::Midnight => 2,
            ThemeId::Forest => 3,
            ThemeId::Plum => 4,
            ThemeId::Mono => 5,
            ThemeId::Sunset => 6,
            ThemeId::Ocean => 7,
            ThemeId::Vanta => 8,
            ThemeId::Daylight => 9,
            ThemeId::Bloom => 10,
        }
    }

    fn from_index(i: usize) -> ThemeId {
        Self::ALL.get(i).copied().unwrap_or(ThemeId::Navy)
    }
}

#[allow(dead_code)] // wave 1: extra palettes are wired by the shell picker in wave 2
impl Theme {
    /// Build a palette from explicit hexes. `accent_soft` is the accent at
    /// ~15% alpha, `hover_bg` mirrors `bg3` and `input_border` mirrors
    /// `border` (same derivations as the navy table).
    #[allow(clippy::too_many_arguments)]
    fn palette(
        bg: u32,
        bg2: u32,
        bg3: u32,
        bg4: u32,
        surface2: u32,
        border: u32,
        border_strong: u32,
        text: u32,
        text_dim: u32,
        text_faint: u32,
        accent: u32,
        accent_hover: u32,
        on_accent: u32,
        danger: u32,
        ok: u32,
        watched: u32,
        input_bg: u32,
    ) -> Self {
        Self {
            bg: rgb(bg),
            bg2: rgb(bg2),
            bg3: rgb(bg3),
            bg4: rgb(bg4),
            surface2: rgb(surface2),
            border: rgb(border),
            border_strong: rgb(border_strong),
            hover_bg: rgb(bg3),
            text: rgb(text),
            text_dim: rgb(text_dim),
            text_faint: rgb(text_faint),
            accent: rgb(accent),
            accent_hover: rgb(accent_hover),
            accent_soft: rgba((accent & 0xffffff00) | 0x26),
            on_accent: rgb(on_accent),
            danger: rgb(danger),
            ok: rgb(ok),
            watched: rgb(watched),
            input_bg: rgba(input_bg),
            input_border: rgb(border),
        }
    }

    /// Navy/gold "stream" palette. `bg`/`bg2`/`accent` are the three hexes
    /// fixed by UI-DECISIONS; the rest are derived steps in the same ramp.
    pub fn navy() -> Self {
        Self {
            bg: rgb(0x0a0e17),          // deep navy page background
            bg2: rgb(0x101627),         // panel
            bg3: rgb(0x16203a),         // raised card
            bg4: rgb(0x1d2947),         // hover / selected card
            surface2: rgb(0x0d1220),    // rail / recessed strip
            border: rgb(0x1c2740),      // hairline on navy
            border_strong: rgb(0x2f4066),
            hover_bg: rgb(0x16203a),
            text: rgb(0xf4f6fb),
            text_dim: rgb(0x9aa6bd),
            text_faint: rgb(0x66738c),
            accent: rgb(0xf5b942),      // gold
            accent_hover: rgb(0xffcd6b),
            accent_soft: rgba(0xf5b94226),
            on_accent: rgb(0x0a0e17),
            danger: rgb(0xf43f5e),
            ok: rgb(0x10b981),
            watched: rgb(0x2dd4bf),
            input_bg: rgba(0xffffff0d),
            input_border: rgb(0x1c2740),
        }
    }

    /// Warm dark: brown-charcoal surfaces, ember-orange/gold accent.
    pub fn ember() -> Self {
        Self::palette(
            0x14100c, 0x1d1712, 0x271e17, 0x322619, 0x100c09,
            0x34281f, 0x4d3a28, 0xf7ede2, 0xc0ab96, 0x8a7660,
            0xff7a3c, 0xff9a63, 0x140f0a, 0xf43f5e, 0x10b981, 0xe0a458, 0xffffff0d,
        )
    }

    /// Deep blue-black, cool blue accent.
    pub fn midnight() -> Self {
        Self::palette(
            0x070b14, 0x0d1322, 0x141c30, 0x1c2740, 0x060a11,
            0x1b2640, 0x2c3d63, 0xeef3ff, 0x9fb0cc, 0x6b7c99,
            0x4d8dff, 0x77aaff, 0x070b14, 0xf43f5e, 0x10b981, 0x38bdf8, 0xffffff0d,
        )
    }

    /// Dark green-black, pale green accent.
    pub fn forest() -> Self {
        Self::palette(
            0x07110b, 0x0d1a12, 0x14251a, 0x1c3224, 0x060e09,
            0x1d3323, 0x2f5138, 0xeaf5ec, 0xa6c2a9, 0x6f8a75,
            0x6ee787, 0x93f0a6, 0x07110b, 0xf43f5e, 0x10b981, 0x34d399, 0xffffff0d,
        )
    }

    /// Dark purple-black, magenta/pink accent.
    pub fn plum() -> Self {
        Self::palette(
            0x100816, 0x181020, 0x22172e, 0x2e1f3d, 0x0d0712,
            0x33244a, 0x4b3669, 0xf5edf9, 0xc3adcf, 0x8b7799,
            0xe879f9, 0xf3a1ff, 0x100816, 0xf43f5e, 0x10b981, 0x67e8f9, 0xffffff0d,
        )
    }

    /// Pure greyscale, white accent.
    pub fn mono() -> Self {
        Self::palette(
            0x0b0b0b, 0x141414, 0x1e1e1e, 0x2a2a2a, 0x090909,
            0x2b2b2b, 0x444444, 0xf5f5f5, 0xb0b0b0, 0x7a7a7a,
            0xffffff, 0xffffff, 0x0b0b0b, 0xe5484d, 0x3fb950, 0xd0d0d0, 0xffffff0d,
        )
    }

    /// Warm brown dusk with orange-pink accent.
    pub fn sunset() -> Self {
        Self::palette(
            0x160d14, 0x1f141c, 0x2a1c25, 0x38262f, 0x120a10,
            0x3a2730, 0x57394a, 0xf9eeef, 0xd0b3ba, 0x997d86,
            0xff6b8a, 0xff96ad, 0x160d14, 0xf43f5e, 0x10b981, 0xfbbf24, 0xffffff0d,
        )
    }

    /// Deep teal-navy, cyan accent.
    pub fn ocean() -> Self {
        Self::palette(
            0x061218, 0x0b1c24, 0x112a35, 0x173846, 0x050f14,
            0x173a46, 0x245b6c, 0xe6f6f8, 0x9dc3cb, 0x658d97,
            0x2dd4e0, 0x6ee8f0, 0x061218, 0xf43f5e, 0x10b981, 0x34d399, 0xffffff0d,
        )
    }

    /// Near-black, gold accent.
    pub fn vanta() -> Self {
        Self::palette(
            0x050505, 0x0c0c0d, 0x141416, 0x1e1e21, 0x040404,
            0x1e1e21, 0x35353a, 0xf2f2f3, 0xa8a8ad, 0x6f6f75,
            0xf5b942, 0xffcd6b, 0x050505, 0xf43f5e, 0x10b981, 0x2dd4bf, 0xffffff0d,
        )
    }

    /// Light theme: pale surfaces, dark text, strong blue accent.
    pub fn daylight() -> Self {
        Self::palette(
            0xf6f7fb, 0xffffff, 0xeef1f7, 0xe2e7f0, 0xf0f2f7,
            0xd6dbe6, 0xb8c0d2, 0x11151f, 0x4a5468, 0x7b8698,
            0x2563eb, 0x3b74f0, 0xffffff, 0xd92b45, 0x0f9960, 0x0d9488, 0x00000010,
        )
    }

    /// Dark rose-plum, pink accent.
    pub fn bloom() -> Self {
        Self::palette(
            0x160b12, 0x20111b, 0x2c1826, 0x3b2133, 0x12080e,
            0x3a2131, 0x573148, 0xfbeef4, 0xd9b3c4, 0xa07d8e,
            0xff6fa8, 0xff9cc2, 0x160b12, 0xf43f5e, 0x10b981, 0xc084fc, 0xffffff0d,
        )
    }

    /// Full palette for a theme id.
    pub fn for_id(id: ThemeId) -> Self {
        match id {
            ThemeId::Navy => Self::navy(),
            ThemeId::Ember => Self::ember(),
            ThemeId::Midnight => Self::midnight(),
            ThemeId::Forest => Self::forest(),
            ThemeId::Plum => Self::plum(),
            ThemeId::Mono => Self::mono(),
            ThemeId::Sunset => Self::sunset(),
            ThemeId::Ocean => Self::ocean(),
            ThemeId::Vanta => Self::vanta(),
            ThemeId::Daylight => Self::daylight(),
            ThemeId::Bloom => Self::bloom(),
        }
    }
}

impl Default for Theme {
    fn default() -> Self {
        Self::navy()
    }
}

// ── Active-theme selection (process-global) ──────────────────────────────
//
// A single `AtomicU8` holding a [`ThemeId`] index. Defaults to Navy, so every
// existing call site that reads [`current`] behaves exactly as before until
// the shell sets a selection at startup.

static ACTIVE_THEME: AtomicU8 = AtomicU8::new(0);

/// Set the process-wide active theme (wave 2 calls this at startup from the
/// persisted `ui_theme` pref).
#[allow(dead_code)]
pub fn set_active(id: ThemeId) {
    ACTIVE_THEME.store(id.index() as u8, Ordering::Relaxed);
}

/// The process-wide active theme id (defaults to [`ThemeId::Navy`]).
#[allow(dead_code)]
pub fn active() -> ThemeId {
    ThemeId::from_index(ACTIVE_THEME.load(Ordering::Relaxed) as usize)
}

/// Palette of the active theme — the drop-in accessor for view code.
#[allow(dead_code)]
pub fn current() -> Theme {
    Theme::for_id(active())
}

/// `0xRRGGBBAA` for a colour (test/debug helper).
#[allow(dead_code)]
pub fn hex(c: Rgba) -> u32 {
    u32::from(c)
}

/// Whether the floating now-playing pill should render: only while something
/// is actually playing, and only until the pointer has been idle for
/// `PLAYER_IDLE_HIDE_SECS`. (MP3 supplies the live state; no idle bar.)
pub fn player_bar_visible(playing: bool, idle_secs: f32) -> bool {
    playing && idle_secs < PLAYER_IDLE_HIDE_SECS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn navy_token_table() {
        let t = Theme::navy();
        // Three hexes fixed by UI-DECISIONS.
        assert_eq!(hex(t.bg), 0x0a0e17ff);
        assert_eq!(hex(t.bg2), 0x101627ff);
        assert_eq!(hex(t.accent), 0xf5b942ff);
        assert_eq!(hex(t.border), 0x1c2740ff);
        assert_eq!(hex(t.border_strong), 0x2f4066ff);
        assert_eq!(hex(t.text), 0xf4f6fbff);
        assert_eq!(hex(t.text_dim), 0x9aa6bdff);
        assert_eq!(hex(t.text_faint), 0x66738cff);
        assert_eq!(hex(t.accent_hover), 0xffcd6bff);
        assert_eq!(hex(t.accent_soft), 0xf5b94226);
        assert_eq!(hex(t.on_accent), 0x0a0e17ff);
        assert_eq!(hex(t.hover_bg), hex(t.bg3));
        assert_eq!(hex(t.input_border), hex(t.border));
        assert_eq!(hex(t.danger), 0xf43f5eff);
        assert_eq!(hex(t.ok), 0x10b981ff);
        assert_eq!(hex(t.watched), 0x2dd4bfff);
        assert_eq!(hex(t.input_bg), 0xffffff0d);
    }

    /// WCAG relative luminance of an `0xRRGGBBAA` colour.
    fn rel_luminance(c: u32) -> f64 {
        let ch = |v: u32| {
            let s = v as f64 / 255.0;
            if s <= 0.03928 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        };
        let r = ch((c >> 24) & 0xff);
        let g = ch((c >> 16) & 0xff);
        let b = ch((c >> 8) & 0xff);
        0.2126 * r + 0.7152 * g + 0.0722 * b
    }

    fn contrast(a: u32, b: u32) -> f64 {
        let (l1, l2) = (rel_luminance(a), rel_luminance(b));
        let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
        (hi + 0.05) / (lo + 0.05)
    }

    #[test]
    fn watched_token_is_palette_teal_with_enough_contrast() {
        let t = Theme::navy();
        // L7: the watched marker moved off the lone green to a palette token.
        assert_ne!(hex(t.watched), hex(t.ok));
        assert_ne!(hex(t.watched), hex(t.accent));
        // AA body-text contrast (>= 4.5:1) on both navy surfaces it sits on.
        assert!(contrast(hex(t.watched), hex(t.bg2)) >= 4.5, "on bg2: {}", contrast(hex(t.watched), hex(t.bg2)));
        assert!(contrast(hex(t.watched), hex(t.bg4)) >= 4.5, "on bg4: {}", contrast(hex(t.watched), hex(t.bg4)));
    }

    #[test]
    fn default_is_navy_and_metrics_match_decisions() {
        assert_eq!(Theme::default(), Theme::navy());
        assert_eq!(RAIL_W, 64.0);
        assert!(RADIUS_CARD >= 14.0 && RADIUS_CARD <= 20.0);
        assert!(TEXT_UI >= 12.0 && TEXT_UI <= 13.0);
    }

    #[test]
    fn player_pill_only_while_playing_and_not_idle() {
        assert!(!player_bar_visible(false, 0.0));
        assert!(player_bar_visible(true, 0.0));
        assert!(player_bar_visible(true, 2.9));
        assert!(!player_bar_visible(true, 3.0));
        assert!(!player_bar_visible(true, 10.0));
    }

    #[test]
    fn every_theme_round_trips_its_id() {
        for t in ThemeId::all() {
            assert_eq!(ThemeId::from_id(t.id()), Some(*t), "id {}", t.id());
            assert!(!t.name().is_empty());
            assert!(!t.description().is_empty());
        }
        // Case-insensitive and trimmed parse.
        assert_eq!(ThemeId::from_id("  MiDNight "), Some(ThemeId::Midnight));
        assert_eq!(ThemeId::from_id("nope"), None);
        assert_eq!(ThemeId::from_id(""), None);
        // Ids are unique; there are exactly eleven themes.
        let mut ids: Vec<&str> = ThemeId::all().iter().map(|t| t.id()).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), 11);
        assert_eq!(ThemeId::all().len(), 11);
    }

    #[test]
    fn all_theme_backgrounds_are_distinct() {
        let bgs: Vec<u32> = ThemeId::all().iter().map(|t| hex(Theme::for_id(*t).bg)).collect();
        let mut uniq = bgs.clone();
        uniq.sort_unstable();
        uniq.dedup();
        assert_eq!(uniq.len(), bgs.len(), "duplicate bg among themes: {bgs:x?}");
        // Every palette is fully populated and the swatch mirrors the palette.
        for t in ThemeId::all() {
            let p = Theme::for_id(*t);
            assert_eq!(p.text.a, 1.0);
            let s = t.swatch();
            assert_eq!(hex(s.bg), hex(p.bg));
            assert_eq!(hex(s.accent), hex(p.accent));
        }
    }

    #[test]
    fn every_theme_meets_wcag_contrast() {
        for t in ThemeId::all() {
            let p = Theme::for_id(*t);
            let bg = hex(p.bg);
            let text = contrast(hex(p.text), bg);
            let dim = contrast(hex(p.text_dim), bg);
            assert!(text >= 4.5, "{} text vs bg = {text:.2}", t.id());
            assert!(dim >= 3.0, "{} text_dim vs bg = {dim:.2}", t.id());
            // Text sits on the panel surface too.
            assert!(contrast(hex(p.text), hex(p.bg2)) >= 4.5, "{} text vs bg2", t.id());
        }
    }

    #[test]
    fn active_theme_defaults_to_navy_and_round_trips() {
        // Samples start on navy (index 0) — matching the pre-picker build.
        assert_eq!(active(), ThemeId::Navy);
        assert_eq!(current(), Theme::navy());
        for t in ThemeId::all() {
            set_active(*t);
            assert_eq!(active(), *t);
            assert_eq!(current(), Theme::for_id(*t));
        }
        // Restore the default so test ordering can't leak the selection.
        set_active(ThemeId::Navy);
        assert_eq!(current(), Theme::navy());
    }
}
