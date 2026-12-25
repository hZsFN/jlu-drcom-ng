//! Shared UI design system, icons, and HUD controls (owned by ui-hud).

pub mod controls;
pub mod icons;
pub mod theme;

pub use controls::{
    format_bytes, format_bytes_compact, format_duration_short, format_uptime, hud_button,
    hud_button_dyn, hud_button_sm, hud_checkbox, hud_dialog, hud_input, hud_panel,
    hud_panel_plain, hud_progress, hud_segmented, hud_switch, hud_toast,
};
pub use icons::{IconName, icon, icon_reactive};
pub use theme::{HudAccent, HudPalette, glow_shadow, palette_of};
