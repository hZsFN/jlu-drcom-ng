//! HUD palette, contrast-checked color tokens, and shared layout metrics.
//!
//! Matches `drcom/ui/theme.py` verbatim. Standard and HighContrast palettes
//! switch reactively through `palette_of(store)` without rebuilding the window.

use nsh_core::prelude::*;

use crate::backend::daemon::EngineState;
use crate::store::Store;

/// Shared spacing and typography constants (matching `theme.py`).
pub const PAD: f32 = 14.0;
pub const GAP: f32 = 10.0;
pub const RADIUS: f32 = 4.0;
pub const SIZE_HERO: f32 = 36.0;
pub const SIZE_TITLE: f32 = 16.0;
pub const SIZE_BODY: f32 = 14.0;
pub const SIZE_LABEL: f32 = 12.0;
pub const SIZE_MICRO: f32 = 11.0;

/// Primary monospace font family (matches `theme.py`).
pub const FONT_MONO: &str = "Consolas";

/// Semantic accent selector so controls resolve color + wash reactively.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HudAccent {
    Cyan,
    Green,
    Amber,
    Danger,
    Violet,
    Text,
    TextDim,
    TextMuted,
}

impl HudAccent {
    pub fn color(self, p: HudPalette) -> Hsla {
        match self {
            Self::Cyan => p.cyan,
            Self::Green => p.green,
            Self::Amber => p.amber,
            Self::Danger => p.danger,
            Self::Violet => p.violet,
            Self::Text => p.text,
            Self::TextDim => p.text_dim,
            Self::TextMuted => p.text_muted,
        }
    }

    pub fn wash(self, p: HudPalette) -> Hsla {
        match self {
            Self::Cyan => p.cyan_wash,
            Self::Green => p.green_wash,
            Self::Amber => p.amber_wash,
            Self::Danger => p.danger_wash,
            Self::Violet => p.violet_wash,
            Self::Text | Self::TextDim | Self::TextMuted => p.panel_alt,
        }
    }
}

/// Complete, WCAG AA (>= 4.5:1) contrast-checked color set.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HudPalette {
    pub high_contrast: bool,

    // --- surfaces (always opaque) ---
    pub bg: Hsla,
    pub panel: Hsla,
    pub panel_alt: Hsla,
    pub panel_sunk: Hsla,
    pub border: Hsla,

    // --- decoration ---
    pub grid: Hsla,
    pub scanline: Hsla,
    pub glow_soft: Hsla,

    // --- text ---
    pub text: Hsla,
    pub text_dim: Hsla,
    pub text_muted: Hsla,

    // --- accents ---
    pub cyan: Hsla,
    pub green: Hsla,
    pub amber: Hsla,
    pub danger: Hsla,
    pub violet: Hsla,
    pub offline: Hsla,
    pub online: Hsla,
    pub warning: Hsla,

    // --- translucent accent washes (decoration & hover only) ---
    pub cyan_wash: Hsla,
    pub green_wash: Hsla,
    pub amber_wash: Hsla,
    pub danger_wash: Hsla,
    pub violet_wash: Hsla,
    pub scrim: Hsla,

    // --- raw hex strings for Canvas 2D paint calls ---
    pub bg_hex: &'static str,
    pub panel_sunk_hex: &'static str,
    pub border_hex: &'static str,
    pub grid_hex: &'static str,
    pub scanline_hex: &'static str,
    pub glow_soft_hex: &'static str,
    pub text_hex: &'static str,
    pub text_dim_hex: &'static str,
    pub text_muted_hex: &'static str,
    pub cyan_hex: &'static str,
    pub green_hex: &'static str,
    pub amber_hex: &'static str,
    pub danger_hex: &'static str,
    pub offline_hex: &'static str,
}

impl HudPalette {
    pub fn standard() -> Self {
        Self {
            high_contrast: false,
            bg: rgb(0x0A0E14).into(),
            panel: rgb(0x111823).into(),
            panel_alt: rgb(0x141C28).into(),
            panel_sunk: rgb(0x070A0F).into(),
            border: rgb(0x243244).into(),
            grid: rgb(0x141E2A).into(),
            scanline: rgb(0x0C1118).into(),
            glow_soft: rgb(0x0E2A33).into(),
            text: rgb(0xE8F4F8).into(),
            text_dim: rgb(0xA9BED0).into(),
            text_muted: rgb(0x7C8FA3).into(),
            cyan: rgb(0x7FE7F5).into(),
            green: rgb(0x86FF86).into(),
            amber: rgb(0xFFC857).into(),
            danger: rgb(0xFF7B7B).into(),
            violet: rgb(0xC79BFF).into(),
            offline: rgb(0x7C8FA3).into(),
            online: rgb(0x86FF86).into(),
            warning: rgb(0xFFC857).into(),
            cyan_wash: rgba(0x7FE7F51A).into(),
            green_wash: rgba(0x86FF861A).into(),
            amber_wash: rgba(0xFFC8571A).into(),
            danger_wash: rgba(0xFF7B7B1A).into(),
            violet_wash: rgba(0xC79BFF1A).into(),
            scrim: rgba(0x070A0FCC).into(),
            bg_hex: "#0A0E14",
            panel_sunk_hex: "#070A0F",
            border_hex: "#243244",
            grid_hex: "#141E2A",
            scanline_hex: "#0C1118",
            glow_soft_hex: "#0E2A33",
            text_hex: "#E8F4F8",
            text_dim_hex: "#A9BED0",
            text_muted_hex: "#7C8FA3",
            cyan_hex: "#7FE7F5",
            green_hex: "#86FF86",
            amber_hex: "#FFC857",
            danger_hex: "#FF7B7B",
            offline_hex: "#7C8FA3",
        }
    }

    pub fn high_contrast() -> Self {
        Self {
            high_contrast: true,
            bg: rgb(0x0A0E14).into(),
            panel: rgb(0x111823).into(),
            panel_alt: rgb(0x141C28).into(),
            panel_sunk: rgb(0x070A0F).into(),
            border: rgb(0x364960).into(),
            grid: rgb(0x111823).into(),
            scanline: rgb(0x0A0E14).into(),
            glow_soft: rgb(0x0A0E14).into(),
            text: rgb(0xFFFFFF).into(),
            text_dim: rgb(0xD8E6F2).into(),
            text_muted: rgb(0xA9BED0).into(),
            cyan: rgb(0x7FE7F5).into(),
            green: rgb(0x86FF86).into(),
            amber: rgb(0xFFC857).into(),
            danger: rgb(0xFF7B7B).into(),
            violet: rgb(0xC79BFF).into(),
            offline: rgb(0xA9BED0).into(),
            online: rgb(0x86FF86).into(),
            warning: rgb(0xFFC857).into(),
            cyan_wash: rgba(0x7FE7F526).into(),
            green_wash: rgba(0x86FF8626).into(),
            amber_wash: rgba(0xFFC85726).into(),
            danger_wash: rgba(0xFF7B7B26).into(),
            violet_wash: rgba(0xC79BFF26).into(),
            scrim: rgba(0x070A0FE6).into(),
            bg_hex: "#0A0E14",
            panel_sunk_hex: "#070A0F",
            border_hex: "#364960",
            grid_hex: "#111823",
            scanline_hex: "#0A0E14",
            glow_soft_hex: "#0A0E14",
            text_hex: "#FFFFFF",
            text_dim_hex: "#D8E6F2",
            text_muted_hex: "#A9BED0",
            cyan_hex: "#7FE7F5",
            green_hex: "#86FF86",
            amber_hex: "#FFC857",
            danger_hex: "#FF7B7B",
            offline_hex: "#A9BED0",
        }
    }

    pub fn of(high_contrast: bool) -> Self {
        if high_contrast {
            Self::high_contrast()
        } else {
            Self::standard()
        }
    }

    pub fn state_color(&self, state: EngineState) -> Hsla {
        match state {
            EngineState::Online => self.online,
            EngineState::Authenticating | EngineState::Challenging | EngineState::Binding => {
                self.cyan
            }
            EngineState::RetryWait => self.warning,
            EngineState::Fatal => self.danger,
            EngineState::Idle | EngineState::Stopped => self.offline,
        }
    }

    pub fn state_accent(state: EngineState) -> HudAccent {
        match state {
            EngineState::Online => HudAccent::Green,
            EngineState::Authenticating | EngineState::Challenging | EngineState::Binding => {
                HudAccent::Cyan
            }
            EngineState::RetryWait => HudAccent::Amber,
            EngineState::Fatal => HudAccent::Danger,
            EngineState::Idle | EngineState::Stopped => HudAccent::TextMuted,
        }
    }
}

/// Reactively resolve the active palette from `store` (tracks `high_contrast`).
#[inline]
pub fn palette_of(store: Store) -> HudPalette {
    HudPalette::of(store.high_contrast())
}

/// Return a single-color halo shadow when glow is enabled (disabled in high-contrast).
pub fn glow_shadow(color: Hsla, blur: f32, enabled: bool) -> Vec<BoxShadow> {
    if !enabled {
        return Vec::new();
    }
    vec![BoxShadow {
        offset_x: px(0.0),
        offset_y: px(0.0),
        blur: px(blur),
        spread: px(0.0),
        color: color.into(),
        inset: false,
    }]
}
