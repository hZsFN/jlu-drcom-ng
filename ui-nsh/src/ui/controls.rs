//! Reusable HUD-styled UI controls built on `nsh_core` and `nsh_base`.
//!
//! Shared by both `ui-hud` (shell, dashboard) and `ui-pages` (logs, account,
//! settings, about). Every control tracks `palette_of(store)` reactively so
//! high-contrast mode updates instantaneously without window rebuilds.

use nsh_base::{button, checkbox, input, progress, switch};
use nsh_core::prelude::*;

use crate::store::Store;
use crate::ui::icons::{IconName, icon, icon_reactive};
use crate::ui::theme::{
    FONT_MONO, GAP, HudAccent, PAD, RADIUS, SIZE_BODY, SIZE_LABEL, SIZE_MICRO, SIZE_TITLE,
    palette_of,
};

// ---------------------------------------------------------------------------
// Formatting helpers
// ---------------------------------------------------------------------------

pub fn format_uptime(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    let h = s / 3600;
    let m = (s % 3600) / 60;
    let sec = s % 60;
    format!("{h:02}:{m:02}:{sec:02}")
}

pub fn format_duration_short(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    if s < 3600 {
        format!("{}:{:02}", s / 60, s % 60)
    } else {
        format!("{}:{:02}", s / 3600, (s % 3600) / 60)
    }
}

pub fn format_bytes(bytes: u64) -> String {
    let mut value = bytes as f64;
    for unit in ["B", "KB", "MB", "GB", "TB"] {
        if value < 1024.0 || unit == "TB" {
            return if unit == "B" {
                format!("{value:.0} {unit}")
            } else {
                format!("{value:.1} {unit}")
            };
        }
        value /= 1024.0;
    }
    format!("{value:.1} TB")
}

pub fn format_bytes_compact(bytes: f64) -> String {
    let mut value = bytes.max(0.0);
    for unit in ["B", "K", "M", "G"] {
        if value < 1024.0 || unit == "G" {
            return if unit == "B" {
                format!("{value:.0}{unit}")
            } else {
                format!("{value:.1}{unit}")
            };
        }
        value /= 1024.0;
    }
    format!("{value:.1}G")
}

// ---------------------------------------------------------------------------
// Panels / Cards
// ---------------------------------------------------------------------------

/// Dark opaque HUD card with 1px border and a 3px colored left accent bar title.
pub fn hud_panel(
    store: Store,
    title: impl Into<SharedString>,
    accent: HudAccent,
    content: impl IntoElement,
) -> View {
    let title: SharedString = title.into();
    view()
        .flex_col()
        .w_full()
        .gap(px(GAP))
        .p(px(PAD))
        .rounded(px(RADIUS))
        .border_1()
        .border_color(move || palette_of(store).border)
        .bg(move || palette_of(store).panel)
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(
                    view()
                        .w(px(3.0))
                        .h(px(13.0))
                        .bg(move || accent.color(palette_of(store))),
                )
                .child(
                    text(title)
                        .font_family(FONT_MONO)
                        .text_size(px(SIZE_LABEL))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(move || accent.color(palette_of(store))),
                ),
        )
        .child(content)
}

/// Dark opaque HUD card without a section header bar.
pub fn hud_panel_plain(store: Store, content: impl IntoElement) -> View {
    view()
        .flex_col()
        .w_full()
        .p(px(PAD))
        .rounded(px(RADIUS))
        .border_1()
        .border_color(move || palette_of(store).border)
        .bg(move || palette_of(store).panel)
        .child(content)
}

// ---------------------------------------------------------------------------
// Buttons
// ---------------------------------------------------------------------------

/// Standard HUD action button (primary filled or outlined with 1px accent border).
pub fn hud_button(
    store: Store,
    label: impl Into<SharedString>,
    accent: HudAccent,
    glyph: Option<IconName>,
    primary: bool,
    on_press: impl Fn() + 'static,
) -> impl IntoElement {
    let label_str: SharedString = label.into();
    let a11y = label_str.clone();
    let fg = move || {
        let p = palette_of(store);
        if primary { p.bg } else { accent.color(p) }
    };
    let base_bg = move || {
        let p = palette_of(store);
        if primary {
            accent.color(p)
        } else {
            transparent_black()
        }
    };
    button()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(8.0))
        .h(px(40.0))
        .px(px(16.0))
        .rounded(px(RADIUS))
        .border_1()
        .border_color(move || accent.color(palette_of(store)))
        .bg(base_bg)
        .accessibility_label(a11y)
        .transition_all()
        .duration(move || if store.reduce_motion() { 0.0_f32 } else { 140.0_f32 })
        .hover(move |s| {
            if primary {
                s.opacity(0.92)
            } else {
                s.bg(move || accent.wash(palette_of(store)))
            }
        })
        .active(move |s| {
            s.scale(move || if store.reduce_motion() { 1.0_f32 } else { 0.97_f32 })
                .opacity(0.9)
        })
        .focus_visible(move |s| {
            s.outline(px(2.0))
                .outline_color(move || palette_of(store).cyan)
                .outline_offset(px(2.0))
        })
        .on_press(on_press)
        .when_some(glyph, |el, g| el.child(icon(g, 16.0, fg)))
        .child(
            text(label_str)
                .font_family(FONT_MONO)
                .text_size(px(SIZE_BODY))
                .font_weight(if primary {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::NORMAL
                })
                .text_color(fg),
        )
}

/// Compact outlined HUD button for table/account list rows.
pub fn hud_button_sm(
    store: Store,
    label: impl Into<SharedString>,
    accent: HudAccent,
    glyph: Option<IconName>,
    on_press: impl Fn() + 'static,
) -> impl IntoElement {
    let label_str: SharedString = label.into();
    let a11y = label_str.clone();
    let fg = move || accent.color(palette_of(store));
    button()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(6.0))
        .h(px(30.0))
        .px(px(12.0))
        .rounded(px(RADIUS))
        .border_1()
        .border_color(move || accent.color(palette_of(store)))
        .bg(transparent_black())
        .accessibility_label(a11y)
        .transition_all()
        .duration(move || if store.reduce_motion() { 0.0_f32 } else { 140.0_f32 })
        .hover(move |s| s.bg(move || accent.wash(palette_of(store))))
        .active(move |s| {
            s.scale(move || if store.reduce_motion() { 1.0_f32 } else { 0.97_f32 })
                .opacity(0.9)
        })
        .focus_visible(move |s| {
            s.outline(px(2.0))
                .outline_color(move || palette_of(store).cyan)
                .outline_offset(px(2.0))
        })
        .on_press(on_press)
        .when_some(glyph, |el, g| el.child(icon(g, 14.0, fg)))
        .child(
            text(label_str)
                .font_family(FONT_MONO)
                .text_size(px(SIZE_LABEL))
                .text_color(fg),
        )
}

/// HUD button whose label, icon, and disabled state update reactively.
#[allow(clippy::too_many_arguments)]
pub fn hud_button_dyn(
    store: Store,
    label: impl Fn() -> SharedString + 'static,
    accent: impl Fn() -> HudAccent + Copy + 'static,
    glyph: Option<Box<dyn Fn() -> IconName + 'static>>,
    primary: bool,
    disabled: impl Fn() -> bool + Copy + 'static,
    on_press: impl Fn() + 'static,
) -> impl IntoElement {
    let fg = move || {
        let p = palette_of(store);
        if disabled() {
            p.text_muted
        } else if primary {
            p.bg
        } else {
            accent().color(p)
        }
    };
    let border_c = move || {
        let p = palette_of(store);
        if disabled() {
            p.border
        } else {
            accent().color(p)
        }
    };
    let base_bg = move || {
        let p = palette_of(store);
        if primary && !disabled() {
            accent().color(p)
        } else {
            transparent_black()
        }
    };
    let mut btn = button()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(8.0))
        .h(px(40.0))
        .px(px(16.0))
        .rounded(px(RADIUS))
        .border_1()
        .border_color(border_c)
        .bg(base_bg)
        .disabled(disabled)
        .transition_all()
        .duration(move || if store.reduce_motion() { 0.0_f32 } else { 140.0_f32 })
        .hover(move |s| {
            if primary {
                s.opacity(0.92)
            } else {
                s.bg(move || accent().wash(palette_of(store)))
            }
        })
        .active(move |s| {
            s.scale(move || if store.reduce_motion() { 1.0_f32 } else { 0.97_f32 })
                .opacity(0.9)
        })
        .disabled_style(|s| s.opacity(0.5))
        .focus_visible(move |s| {
            s.outline(px(2.0))
                .outline_color(move || palette_of(store).cyan)
                .outline_offset(px(2.0))
        })
        .on_press(on_press);
    if let Some(g_fn) = glyph {
        btn = btn.child(icon_reactive(move || g_fn(), 16.0, fg));
    }
    btn.child(
        text(label)
            .font_family(FONT_MONO)
            .text_size(px(SIZE_BODY))
            .font_weight(if primary {
                FontWeight::SEMIBOLD
            } else {
                FontWeight::NORMAL
            })
            .text_color(fg),
    )
}

// ---------------------------------------------------------------------------
// Inputs
// ---------------------------------------------------------------------------

/// Labeled HUD text input on a sunk dark surface with cyan focus ring.
/// Always disables Windows spell-correction for identifier/account/IP inputs.
#[allow(clippy::too_many_arguments)]
pub fn hud_input(
    store: Store,
    label: impl Into<SharedString>,
    value: Signal<String>,
    placeholder: impl Into<String>,
    password: bool,
    mono: bool,
    hint: Option<SharedString>,
) -> View {
    let label_str: SharedString = label.into();
    let placeholder_str = placeholder.into();
    let revealed = signal(false);
    let focused = signal(false);

    let field_box = view()
        .flex_row()
        .items_center()
        .w_full()
        .h(px(38.0))
        .px(px(10.0))
        .gap(px(6.0))
        .rounded(px(RADIUS))
        .border_1()
        .border_color(move || {
            let p = palette_of(store);
            if focused.get() { p.cyan } else { p.border }
        })
        .bg(move || palette_of(store).panel_sunk)
        .child(
            input()
                .flex_1()
                .h_full()
                .value(move || value.get())
                .placeholder(placeholder_str)
                .placeholder_color(move || palette_of(store).text_muted)
                .caret_color(move || palette_of(store).cyan)
                .selection_color(move || palette_of(store).cyan_wash)
                .text_color(move || palette_of(store).text)
                .text_size(px(SIZE_BODY))
                .when(mono, |el| el.font_family(FONT_MONO))
                .auto_correct(false)
                .auto_capitalize(AutoCapitalize::None)
                .masked(move || password && !revealed.get())
                .label(label_str.clone())
                .on_focus(move || focused.set(true))
                .on_blur(move || focused.set(false))
                .on_change(move |t: &str| value.set(t.to_owned())),
        )
        .when(password, |el| {
            el.child(
                button()
                    .w(px(28.0))
                    .h(px(28.0))
                    .items_center()
                    .justify_center()
                    .rounded(px(RADIUS))
                    .accessibility_label("显示或隐藏密码")
                    .hover(move |s| s.bg(move || palette_of(store).panel_alt))
                    .focus_visible(move |s| {
                        s.outline(px(2.0))
                            .outline_color(move || palette_of(store).cyan)
                    })
                    .on_press(move || revealed.update(|r| *r = !*r))
                    .child(icon_reactive(
                        move || {
                            if revealed.get() {
                                IconName::EyeOff
                            } else {
                                IconName::Eye
                            }
                        },
                        16.0,
                        move || palette_of(store).text_dim,
                    )),
            )
        });

    view()
        .flex_col()
        .w_full()
        .gap(px(4.0))
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    text(label_str)
                        .text_size(px(SIZE_LABEL))
                        .text_color(move || palette_of(store).text_dim),
                )
                .when_some(hint, |el, h| {
                    el.child(
                        text(h)
                            .text_size(px(SIZE_MICRO))
                            .text_color(move || palette_of(store).text_muted),
                    )
                }),
        )
        .child(field_box)
}

// ---------------------------------------------------------------------------
// Switch & Checkbox (explicitly styled track/thumb & indicator!)
// ---------------------------------------------------------------------------

/// Styled HUD toggle switch built on `nsh_base::switch()`.
pub fn hud_switch(
    store: Store,
    label: impl Into<SharedString>,
    checked: impl Fn() -> bool + Copy + 'static,
    disabled: impl Fn() -> bool + Copy + 'static,
    on_change: impl Fn(bool) + 'static,
) -> impl IntoElement {
    let label_str: SharedString = label.into();
    let track_bg = move || {
        let p = palette_of(store);
        if disabled() {
            p.panel_alt
        } else if checked() {
            p.green_wash
        } else {
            p.panel_sunk
        }
    };
    let track_border = move || {
        let p = palette_of(store);
        if disabled() {
            p.border
        } else if checked() {
            p.green
        } else {
            p.border
        }
    };
    let thumb_bg = move || {
        let p = palette_of(store);
        if disabled() {
            p.text_muted
        } else if checked() {
            p.green
        } else {
            p.text_dim
        }
    };
    let label_color = move || {
        let p = palette_of(store);
        if disabled() { p.text_muted } else { p.text }
    };

    switch()
        .flex_row()
        .items_center()
        .gap(px(10.0))
        .checked(checked)
        .disabled(disabled)
        .accessibility_label(label_str.clone())
        .focus_visible(move |s| {
            s.outline(px(2.0))
                .outline_color(move || palette_of(store).cyan)
                .outline_offset(px(2.0))
        })
        .on_change(move |next: &bool| on_change(*next))
        .track_style(move |s| {
            s.flex_row()
                .items_center()
                .w(px(38.0))
                .h(px(22.0))
                .p(px(2.0))
                .rounded_full()
                .border_1()
                .border_color(track_border)
                .bg(track_bg)
                .transition_colors()
                .duration(move || if store.reduce_motion() { 0.0_f32 } else { 150.0_f32 })
        })
        .thumb_style(move |s| {
            s.w(px(16.0))
                .h(px(16.0))
                .rounded_full()
                .bg(thumb_bg)
                .translate_x(move || if checked() { px(16.0) } else { px(0.0) })
                .transition_transform()
                .duration(move || if store.reduce_motion() { 0.0_f32 } else { 150.0_f32 })
        })
        .child(
            text(label_str)
                .text_size(px(SIZE_BODY))
                .text_color(label_color),
        )
}

/// Styled HUD checkbox with visible box and SVG checkmark.
pub fn hud_checkbox(
    store: Store,
    label: impl Into<SharedString>,
    checked: impl Fn() -> bool + Copy + 'static,
    on_change: impl Fn(bool) + 'static,
) -> impl IntoElement {
    let label_str: SharedString = label.into();
    checkbox()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .checked(checked)
        .accessibility_label(label_str.clone())
        .focus_visible(move |s| {
            s.outline(px(2.0))
                .outline_color(move || palette_of(store).cyan)
                .outline_offset(px(2.0))
        })
        .on_change(move |next: &bool| on_change(*next))
        .indicator_style(move |s| {
            s.w(px(18.0))
                .h(px(18.0))
                .items_center()
                .justify_center()
                .rounded(px(3.0))
                .border_1()
                .border_color(move || {
                    let p = palette_of(store);
                    if checked() { p.green } else { p.border }
                })
                .bg(move || {
                    let p = palette_of(store);
                    if checked() { p.green } else { p.panel_sunk }
                })
        })
        .indicator(when(checked, move || {
            icon(IconName::Check, 13.0, move || palette_of(store).bg)
        }))
        .child(
            text(label_str)
                .text_size(px(SIZE_BODY))
                .text_color(move || palette_of(store).text_dim),
        )
}

// ---------------------------------------------------------------------------
// Segmented Control
// ---------------------------------------------------------------------------

/// Multi-option segmented picker (e.g. 3-way close action selector) with green check.
pub fn hud_segmented(
    store: Store,
    options: Vec<(&'static str, &'static str)>,
    selected: impl Fn() -> String + Copy + 'static,
    on_select: impl Fn(&'static str) + Copy + 'static,
) -> View {
    let row = view()
        .flex_row()
        .flex_wrap()
        .rounded(px(RADIUS))
        .border_1()
        .border_color(move || palette_of(store).border)
        .bg(move || palette_of(store).panel_sunk)
        .overflow_hidden();

    options.into_iter().enumerate().fold(row, |acc, (idx, (val, label))| {
        let is_selected = move || selected() == val;
        acc.child(
            button()
                .flex_row()
                .items_center()
                .justify_center()
                .gap(px(6.0))
                .h(px(34.0))
                .px(px(14.0))
                .when(idx > 0, |el| {
                    el.border_l_1()
                        .border_l_color(move || palette_of(store).border)
                })
                .bg(move || {
                    let p = palette_of(store);
                    if is_selected() {
                        p.green_wash
                    } else {
                        transparent_black()
                    }
                })
                .selected(is_selected)
                .accessibility_label(label)
                .hover(move |s| {
                    s.bg(move || {
                        let p = palette_of(store);
                        if is_selected() {
                            p.green_wash
                        } else {
                            p.panel_alt
                        }
                    })
                })
                .focus_visible(move |s| {
                    s.outline(px(2.0))
                        .outline_color(move || palette_of(store).cyan)
                })
                .on_press(move || on_select(val))
                .child(when(is_selected, move || {
                    icon(IconName::Check, 13.0, move || palette_of(store).green)
                }))
                .child(
                    text(label)
                        .font_family(FONT_MONO)
                        .text_size(px(SIZE_LABEL))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(move || {
                            let p = palette_of(store);
                            if is_selected() {
                                p.green
                            } else {
                                p.text_dim
                            }
                        }),
                ),
        )
    })
}

// ---------------------------------------------------------------------------
// Progress bar
// ---------------------------------------------------------------------------

/// Styled linear progress bar using `nsh_base::progress()`.
pub fn hud_progress(
    store: Store,
    value_pct: impl Fn() -> f32 + Copy + 'static,
    indeterminate: impl Fn() -> bool + Copy + 'static,
    accent: HudAccent,
    height_pt: f32,
) -> impl IntoElement {
    progress()
        .value(value_pct)
        .indeterminate(indeterminate)
        .w_full()
        .track_style(move |s| {
            s.w_full()
                .h(px(height_pt))
                .rounded(px(2.0))
                .overflow_hidden()
                .bg(move || palette_of(store).panel_alt)
        })
        .indicator_style(move |s| {
            s.h_full()
                .rounded(px(2.0))
                .bg(move || accent.color(palette_of(store)))
        })
}

// ---------------------------------------------------------------------------
// Modal Dialog & Toast
// ---------------------------------------------------------------------------

/// Centered HUD modal overlay with dark scrim, header bar, body, and action footer.
#[allow(clippy::too_many_arguments)]
pub fn hud_dialog(
    store: Store,
    title: impl Into<SharedString>,
    accent: HudAccent,
    width_pt: f32,
    body: impl IntoElement,
    actions: impl IntoElement,
    on_close: impl Fn() + Copy + 'static,
) -> impl IntoElement {
    let title_str: SharedString = title.into();
    overlay()
        .absolute()
        .inset_0()
        .items_center()
        .justify_center()
        .p(px(24.0))
        .bg(move || palette_of(store).scrim)
        .child(
            view()
                .flex_col()
                .w_full()
                .max_w(px(width_pt))
                .rounded(px(RADIUS))
                .border_1()
                .border_color(move || accent.color(palette_of(store)))
                .bg(move || palette_of(store).panel)
                .overflow_hidden()
                // Header
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .px(px(16.0))
                        .py(px(12.0))
                        .border_b_1()
                        .border_b_color(move || palette_of(store).border)
                        .bg(move || palette_of(store).panel_alt)
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .child(
                                    view()
                                        .w(px(3.0))
                                        .h(px(14.0))
                                        .bg(move || accent.color(palette_of(store))),
                                )
                                .child(
                                    text(title_str)
                                        .font_family(FONT_MONO)
                                        .text_size(px(SIZE_TITLE))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(move || accent.color(palette_of(store))),
                                ),
                        )
                        .child(
                            button()
                                .w(px(28.0))
                                .h(px(28.0))
                                .items_center()
                                .justify_center()
                                .rounded(px(RADIUS))
                                .accessibility_label("关闭对话框")
                                .hover(move |s| s.bg(move || palette_of(store).panel))
                                .focus_visible(move |s| {
                                    s.outline(px(2.0))
                                        .outline_color(move || palette_of(store).cyan)
                                })
                                .on_press(on_close)
                                .child(icon(IconName::Close, 16.0, move || {
                                    palette_of(store).text_dim
                                })),
                        ),
                )
                // Body
                .child(view().flex_col().p(px(16.0)).gap(px(10.0)).child(body))
                // Footer actions
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .justify_end()
                        .gap(px(10.0))
                        .px(px(16.0))
                        .py(px(12.0))
                        .border_t_1()
                        .border_t_color(move || palette_of(store).border)
                        .bg(move || palette_of(store).panel_alt)
                        .child(actions),
                ),
        )
}

/// Global flash toast bar docked cleanly at the bottom-right corner.
pub fn hud_toast(store: Store) -> impl IntoElement {
    when(
        move || store.toast.with(|t| t.is_some()),
        move || {
            let ok = move || store.toast.with(|t| t.as_ref().map(|m| m.ok).unwrap_or(true));
            let msg = move || {
                store
                    .toast
                    .with(|t| t.as_ref().map(|m| m.text.clone()).unwrap_or_default())
            };
            let accent_fn = move || if ok() { HudAccent::Green } else { HudAccent::Amber };

            overlay()
                .absolute()
                .right(px(18.0))
                .bottom(px(18.0))
                .max_w(px(520.0))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(10.0))
                        .px(px(14.0))
                        .py(px(10.0))
                        .rounded(px(RADIUS))
                        .border_1()
                        .border_color(move || accent_fn().color(palette_of(store)))
                        .bg(move || palette_of(store).panel_alt)
                        .child(icon_reactive(
                            move || {
                                if ok() {
                                    IconName::Check
                                } else {
                                    IconName::Warning
                                }
                            },
                            16.0,
                            move || accent_fn().color(palette_of(store)),
                        ))
                        .child(
                            text(msg)
                                .flex_1()
                                .text_size(px(SIZE_BODY))
                                .text_color(move || palette_of(store).text),
                        )
                        .child(
                            button()
                                .w(px(24.0))
                                .h(px(24.0))
                                .items_center()
                                .justify_center()
                                .rounded(px(RADIUS))
                                .accessibility_label("关闭提示")
                                .hover(move |s| s.bg(move || palette_of(store).panel))
                                .on_press(move || store.toast.set(None))
                                .child(icon(IconName::Close, 14.0, move || {
                                    palette_of(store).text_muted
                                })),
                        ),
                )
        },
    )
}
