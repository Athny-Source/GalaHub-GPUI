//! Ember theme tokens, copied verbatim from the Tauri app's `src/styles.css`
//! `:root` block (the default palette). Other palettes from `THEMES` in
//! `src/theme.ts` are a later queue item; until then only Ember is offered —
//! no palette picker that pretends to switch.

use gpui_kit::{Rgba, rgb, rgba};

#[derive(Debug, Clone)]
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
    pub input_bg: Rgba,
    pub input_border: Rgba,
}

impl Theme {
    /// Ember — espresso/amber warm dark (the app's default look).
    pub fn ember() -> Self {
        Self {
            bg: rgb(0x0d0b09),
            bg2: rgb(0x110f0c),
            bg3: rgb(0x1e1a14),
            bg4: rgb(0x262018),
            surface2: rgb(0x171410),
            // rgba() takes 0xRRGGBBAA: amber @ 11% and 22%.
            border: rgba(0xf5b3421c),
            border_strong: rgba(0xf5b34238),
            hover_bg: rgb(0x1e1a14),
            text: rgb(0xfaf6f0),
            text_dim: rgb(0xb8afa2),
            text_faint: rgb(0x7c7366),
            accent: rgb(0xf59e0b),
            accent_hover: rgb(0xfbbf24),
            accent_soft: rgba(0xf59e0b26),
            on_accent: rgb(0x0b0a08),
            danger: rgb(0xf43f5e),
            ok: rgb(0x10b981),
            input_bg: rgba(0xfaf6f00f),
            input_border: rgba(0xfaf6f024),
        }
    }
}
