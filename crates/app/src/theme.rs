//! Navy/gold "stream" design tokens (owner-approved set, 2026-12-23 — see
//! `docs/design/UI-DECISIONS.md`). Replaces the M0 Ember palette. Only this
//! palette is offered; no palette picker that pretends to switch.
//!
//! The token table is small and pure so `cargo test -p galahub-gpui` guards it
//! against accidental edits (`hex()` round-trips each `Rgba`).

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

impl Theme {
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
}

impl Default for Theme {
    fn default() -> Self {
        Self::navy()
    }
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
}
