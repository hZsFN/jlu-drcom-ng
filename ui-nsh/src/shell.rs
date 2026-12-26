//! Application shell: top bar, conditional update banner, 5-tab nav bar,
//! view host, global modal dialogs (including close prompt), and toast bar.
//!
//! Note: `app_window().id("main")` is owned by `src/lib.rs`, so `app_shell()`
//! returns ONLY the window content tree.

use nsh_base::{button, text_view};
use nsh_core::desktop::Shortcut;
use nsh_core::prelude::*;

use crate::pages::{about, account, dashboard, logs, settings};
use crate::store::{ModalKind, Store, Tab};
use crate::ui::controls::{
    hud_button, hud_checkbox, hud_dialog, hud_progress, hud_segmented, hud_toast,
};
use crate::ui::icons::{IconName, icon};
use crate::ui::theme::{
    FONT_MONO, HudAccent, PAD, RADIUS, SIZE_BODY, SIZE_LABEL, SIZE_MICRO, palette_of,
};

pub fn app_shell() -> impl IntoElement {
    let store = use_context::<Store>().expect("Store context missing");

    // Register Ctrl+1..5 tab navigation shortcuts safely (checked with Shortcut::parse)
    for (idx, tab) in Tab::ALL.into_iter().enumerate() {
        let keystroke = format!("ctrl+{}", idx + 1);
        if Shortcut::parse(&keystroke, false).is_ok() {
            on_key(&keystroke, move |_| store.set_tab(tab));
        }
    }
    if Shortcut::parse("escape", false).is_ok() {
        on_key("escape", move |_| {
            if store.modal.with(|m| m.is_some()) {
                store.close_modal();
            }
        });
    }

    view()
        .flex_col()
        .w_full()
        .h_full()
        .flex_1()
        .bg(move || palette_of(store).bg)
        .child(top_header(store))
        .child(nav_bar(store))
        .child(update_banner(store))
        .child(view_host(store))
        .child(modal_host(store))
        .child(hud_toast(store))
}

// ---------------------------------------------------------------------------
// Top header bar
// ---------------------------------------------------------------------------

fn top_header(store: Store) -> impl IntoElement {
    let state_color = move || palette_of(store).state_color(store.engine_state.get());
    let state_label = move || store.engine_state.get().label();

    view()
        .flex_row()
        .items_center()
        .w_full()
        .px(px(PAD))
        .py(px(12.0))
        .gap(px(14.0))
        .bg(move || palette_of(store).panel)
        .border_b_1()
        .border_b_color(move || palette_of(store).border)
        // Left green accent bar
        .child(
            view()
                .w(px(4.0))
                .h(px(24.0))
                .bg(move || palette_of(store).green),
        )
        // App brand title
        .child(
            text("DrCOM · JLU")
                .font_family(FONT_MONO)
                .text_size(px(19.0))
                .font_weight(FontWeight::BOLD)
                .text_color(move || palette_of(store).green),
        )
        // Subtitle
        .child(
            text("校园网认证")
                .text_size(px(SIZE_LABEL))
                .text_color(move || palette_of(store).text_muted),
        )
        // Bordered state pill (dot + label)
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(7.0))
                .px(px(12.0))
                .py(px(5.0))
                .rounded(px(3.0))
                .border_1()
                .border_color(state_color)
                .bg(move || palette_of(store).panel_alt)
                .child(view().w(px(8.0)).h(px(8.0)).rounded_full().bg(state_color))
                .child(
                    text(state_label)
                        .font_family(FONT_MONO)
                        .text_size(px(SIZE_LABEL))
                        .text_color(state_color),
                ),
        )
        // Flexible spacer
        .child(view().flex_1())
        // Keepalive cycle thin green progress bar
        .child(
            view()
                .flex_col()
                .w(px(124.0))
                .gap(px(3.0))
                .child(
                    text("保活周期")
                        .font_family(FONT_MONO)
                        .text_size(px(SIZE_MICRO))
                        .text_color(move || palette_of(store).text_muted),
                )
                .child(hud_progress(
                    store,
                    move || (store.keepalive_phase.get().clamp(0.0, 1.0) * 100.0) as f32,
                    || false,
                    HudAccent::Green,
                    4.0,
                )),
        )
        // Tabular-nums clock
        .child(
            text(move || store.clock_text.get())
                .font_family(FONT_MONO)
                .text_size(px(SIZE_BODY))
                .tabular_nums()
                .text_color(move || palette_of(store).text_dim),
        )
}

// ---------------------------------------------------------------------------
// 5-Tab navigation bar
// ---------------------------------------------------------------------------

fn nav_bar(store: Store) -> impl IntoElement {
    let row = view()
        .flex_row()
        .items_center()
        .w_full()
        .gap(px(6.0))
        .px(px(PAD))
        .pt(px(8.0))
        .pb(px(6.0))
        .role(AccessibilityRole::Tablist);

    Tab::ALL.into_iter().fold(row, |acc, tab| {
        let is_active = move || store.active_tab.get() == tab;
        acc.child(
            button()
                .px(px(16.0))
                .py(px(8.0))
                .rounded(px(RADIUS))
                .border_1()
                .border_color(move || {
                    if is_active() {
                        palette_of(store).cyan
                    } else {
                        transparent_black()
                    }
                })
                .bg(move || {
                    if is_active() {
                        palette_of(store).cyan_wash
                    } else {
                        transparent_black()
                    }
                })
                .role(AccessibilityRole::Tab)
                .selected(is_active)
                .accessibility_label(tab.label())
                .transition_colors()
                .duration(move || if store.reduce_motion() { 0.0_f32 } else { 140.0_f32 })
                .hover(move |s| {
                    s.bg(move || {
                        let p = palette_of(store);
                        if is_active() {
                            p.cyan_wash
                        } else {
                            p.panel_alt
                        }
                    })
                })
                .focus_visible(move |s| {
                    s.outline(px(2.0))
                        .outline_color(move || palette_of(store).cyan)
                        .outline_offset(px(1.0))
                })
                .on_press(move || store.set_tab(tab))
                .child(
                    text(tab.label())
                        .text_size(px(SIZE_BODY))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(move || {
                            let p = palette_of(store);
                            if is_active() { p.cyan } else { p.text_muted }
                        }),
                ),
        )
    })
}

// ---------------------------------------------------------------------------
// Conditional update banner
// ---------------------------------------------------------------------------

fn update_banner(store: Store) -> impl IntoElement {
    let show = move || {
        let skipped = store.config.with(|c| c.update.skipped_version.clone());
        store
            .available_update
            .with(|u| u.as_ref().is_some_and(|info| info.version != skipped))
    };

    when(show, move || {
        let label = move || {
            store.available_update.with(|u| match u {
                Some(info) => SharedString::from(format!(
                    "发现新版本 v{}（当前 v{}）",
                    info.version,
                    store.version()
                )),
                None => SharedString::from(""),
            })
        };
        view()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .mx(px(PAD))
            .mb(px(8.0))
            .px(px(12.0))
            .py(px(8.0))
            .rounded(px(RADIUS))
            .border_1()
            .border_color(move || palette_of(store).cyan)
            .bg(move || palette_of(store).panel_alt)
            .child(icon(IconName::Update, 18.0, move || {
                palette_of(store).cyan
            }))
            .child(
                text(label)
                    .flex_1()
                    .font_family(FONT_MONO)
                    .text_size(px(SIZE_BODY))
                    .text_color(move || palette_of(store).cyan),
            )
            .child(hud_button(
                store,
                "查看更新",
                HudAccent::Cyan,
                None,
                true,
                move || store.open_update_dialog(),
            ))
            .child(hud_button(
                store,
                "跳过此版本",
                HudAccent::TextMuted,
                None,
                false,
                move || store.skip_available_update(),
            ))
    })
}

// ---------------------------------------------------------------------------
// Persistent tab view host (preserves HUD animation & input drafts)
// ---------------------------------------------------------------------------

fn view_host(store: Store) -> impl IntoElement {
    view()
        .flex_col()
        .flex_1()
        .w_full()
        .min_h(px(0.0))
        .px(px(PAD))
        .pb(px(PAD))
        .child(
            view()
                .flex_col()
                .flex_1()
                .w_full()
                .min_h(px(0.0))
                .style_when(move || store.active_tab.get() != Tab::Dashboard, |s| s.hidden())
                .child(dashboard::view_dashboard()),
        )
        .child(
            view()
                .flex_col()
                .flex_1()
                .w_full()
                .min_h(px(0.0))
                .style_when(move || store.active_tab.get() != Tab::Logs, |s| s.hidden())
                .child(logs::view_logs()),
        )
        .child(
            view()
                .flex_col()
                .flex_1()
                .w_full()
                .min_h(px(0.0))
                .style_when(move || store.active_tab.get() != Tab::Account, |s| s.hidden())
                .child(account::view_account()),
        )
        .child(
            view()
                .flex_col()
                .flex_1()
                .w_full()
                .min_h(px(0.0))
                .style_when(move || store.active_tab.get() != Tab::Settings, |s| s.hidden())
                .child(settings::view_settings()),
        )
        .child(
            view()
                .flex_col()
                .flex_1()
                .w_full()
                .min_h(px(0.0))
                .style_when(move || store.active_tab.get() != Tab::About, |s| s.hidden())
                .child(about::view_about()),
        )
}

// ---------------------------------------------------------------------------
// Global modal host
// ---------------------------------------------------------------------------

fn modal_host(store: Store) -> impl IntoElement {
    dynamic(move || {
        let current = store.modal.get();
        untracked(move || match current {
            Some(ModalKind::Text { title, body }) => hud_dialog(
                store,
                title,
                HudAccent::Cyan,
                640.0,
                scroll()
                    .w_full()
                    .max_h(px(440.0))
                    .child(
                        text(body)
                            .font_family(FONT_MONO)
                            .text_size(px(SIZE_BODY))
                            .selectable(true)
                            .text_color(move || palette_of(store).text_dim),
                    ),
                hud_button(
                    store,
                    "知道了",
                    HudAccent::Cyan,
                    None,
                    false,
                    move || store.close_modal(),
                ),
                move || store.close_modal(),
            )
            .into_element(),

            Some(ModalKind::Markdown {
                title,
                markdown,
                guide_url,
            }) => hud_dialog(
                store,
                title,
                HudAccent::Cyan,
                760.0,
                scroll()
                    .w_full()
                    .h(px(460.0))
                    .p(px(6.0))
                    .child(
                        text_view()
                            .markdown(markdown)
                            .w_full()
                            .gap_3()
                            .text_color(move || palette_of(store).text_dim),
                    ),
                view()
                    .flex_row()
                    .gap(px(10.0))
                    .child(hud_button(
                        store,
                        "在线文档",
                        HudAccent::Cyan,
                        Some(IconName::Globe),
                        false,
                        move || store.open_url(&guide_url),
                    ))
                    .child(hud_button(
                        store,
                        "知道了",
                        HudAccent::Green,
                        None,
                        true,
                        move || store.close_modal(),
                    )),
                move || store.close_modal(),
            )
            .into_element(),

            Some(ModalKind::ClosePrompt) => close_prompt_dialog(store).into_element(),

            Some(ModalKind::Update { info }) => {
                let dl_url = info.asset_url.clone().unwrap_or_default();
                let html_url = info.html_url.clone();
                let has_html = !html_url.is_empty();
                let notes = if info.body.trim().is_empty() {
                    SharedString::from("暂无更新说明。")
                } else {
                    SharedString::from(info.body)
                };
                let header_title = format!("发现新版本 v{}", info.version);
                hud_dialog(
                    store,
                    header_title,
                    HudAccent::Cyan,
                    620.0,
                    view()
                        .flex_col()
                        .gap(px(10.0))
                        .child(
                            text(format!("当前版本 v{}，可立即更新或跳过此版本。", store.version()))
                                .text_size(px(SIZE_BODY))
                                .text_color(move || palette_of(store).text),
                        )
                        .child(
                            scroll()
                                .w_full()
                                .max_h(px(260.0))
                                .p(px(10.0))
                                .rounded(px(RADIUS))
                                .border_1()
                                .border_color(move || palette_of(store).border)
                                .bg(move || palette_of(store).panel_sunk)
                                .child(
                                    text(notes)
                                        .font_family(FONT_MONO)
                                        .text_size(px(SIZE_LABEL))
                                        .selectable(true)
                                        .text_color(move || palette_of(store).text_dim),
                                ),
                        )
                        .child(when(
                            move || store.update_progress.with(|p| p.is_some()),
                            move || {
                                view()
                                    .flex_col()
                                    .gap(px(6.0))
                                    .child(hud_progress(
                                        store,
                                        move || {
                                            store
                                                .update_progress
                                                .get()
                                                .unwrap_or(0.0)
                                                .clamp(0.0, 1.0)
                                                as f32
                                                * 100.0
                                        },
                                        move || {
                                            store
                                                .update_progress
                                                .get()
                                                .is_some_and(|v| v < 0.0)
                                        },
                                        HudAccent::Cyan,
                                        6.0,
                                    ))
                                    .child(
                                        text(move || store.update_progress_text.get())
                                            .text_size(px(SIZE_MICRO))
                                            .text_color(move || palette_of(store).text_dim),
                                    )
                            },
                        )),
                    view()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(10.0))
                        .child(when(
                            move || !dl_url.is_empty(),
                            move || {
                                hud_button(
                                    store,
                                    "立即下载更新",
                                    HudAccent::Green,
                                    Some(IconName::Update),
                                    true,
                                    move || store.start_update_download(),
                                )
                            },
                        ))
                        .child(when(
                            move || has_html,
                            move || {
                                let url = html_url.clone();
                                hud_button(
                                    store,
                                    "打开发布页",
                                    HudAccent::Cyan,
                                    Some(IconName::Globe),
                                    false,
                                    move || store.open_url(&url),
                                )
                            },
                        ))
                        .child(hud_button(
                            store,
                            "跳过此版本",
                            HudAccent::TextMuted,
                            None,
                            false,
                            move || store.skip_available_update(),
                        ))
                        .child(hud_button(
                            store,
                            "稍后",
                            HudAccent::Cyan,
                            None,
                            false,
                            move || store.close_modal(),
                        )),
                    move || store.close_modal(),
                )
                .into_element()
            }

            None => view().hidden().into_element(),
        })
    })
}

fn close_prompt_dialog(store: Store) -> impl IntoElement {
    let remember = signal(false);
    let choice = signal(store.config.with(|c| {
        if c.ui.close_action == "quit" {
            "quit".to_owned()
        } else {
            "tray".to_owned()
        }
    }));

    let native_tray = move || store.native_tray_active.get();
    let release = move || store.config.with(|c| c.ui.release_ui_on_close);
    let hint = move || {
        if native_tray() {
            SharedString::from(
                "关闭后整个界面进程退出，只留约 1 MB 的原生核心继续认证；点托盘图标可以重新打开窗口。",
            )
        } else if release() {
            SharedString::from(
                "关闭后界面进程会被释放（释放界面，保留 1 MB drcomd），认证继续在后台运行；点击托盘图标可以重新打开窗口。",
            )
        } else {
            SharedString::from("隐藏到托盘后，认证继续在后台运行，点击托盘图标可以再打开。")
        }
    };

    hud_dialog(
        store,
        "关闭窗口",
        HudAccent::Cyan,
        540.0,
        view()
            .flex_col()
            .gap(px(12.0))
            .child(
                text("要让程序退到后台继续认证，还是彻底退出？")
                    .text_size(px(SIZE_BODY))
                    .text_color(move || palette_of(store).text),
            )
            .child(hud_segmented(
                store,
                vec![
                    ("ask", "每次询问"),
                    ("tray", "最小化到托盘"),
                    ("quit", "直接退出"),
                ],
                move || choice.get(),
                move |val| choice.set(val.to_owned()),
            ))
            .child(
                text(hint)
                    .text_size(px(SIZE_MICRO))
                    .text_color(move || palette_of(store).text_muted),
            )
            .child(hud_checkbox(
                store,
                "记住我的选择（之后不再询问，可在「设置」里改）",
                move || remember.get(),
                move |checked| remember.set(checked),
            )),
        view()
            .flex_row()
            .flex_wrap()
            .gap(px(10.0))
            .child(hud_button(
                store,
                "最小化到托盘",
                HudAccent::Green,
                Some(IconName::Minimize),
                true,
                move || {
                    if remember.get_untracked() {
                        store.set_close_action("tray");
                    }
                    store.quit_app(true);
                },
            ))
            .child(hud_button(
                store,
                "退出程序",
                HudAccent::Amber,
                Some(IconName::Power),
                false,
                move || {
                    if remember.get_untracked() {
                        store.set_close_action("quit");
                    }
                    store.quit_app(false);
                },
            ))
            .child(hud_button(
                store,
                "取消",
                HudAccent::Cyan,
                None,
                false,
                move || store.close_modal(),
            )),
        move || store.close_modal(),
    )
}
