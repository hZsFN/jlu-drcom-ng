//! Dashboard page (`状态`) — faithfully matching `screenshot-idle.png` and
//! `screenshot-online.png`.

use nsh_core::prelude::*;

use crate::hud::hud_view;
use crate::store::Store;
use crate::ui::controls::{format_bytes, format_uptime, hud_button, hud_panel_plain};
use crate::ui::icons::{IconName, icon};
use crate::ui::theme::{
    FONT_MONO, GAP, HudAccent, HudPalette, RADIUS, SIZE_BODY, SIZE_HERO, SIZE_LABEL, SIZE_MICRO,
    palette_of,
};

pub fn view_dashboard() -> impl IntoElement {
    let store = use_context::<Store>().expect("Store context missing");

    // Hero 4-column readout card
    let hero = hud_panel_plain(
        store,
        view()
            .flex_row()
            .flex_wrap()
            .w_full()
            .gap(px(GAP))
            // Col 1: 状态
            .child(
                view()
                    .flex_col()
                    .flex_1()
                    .min_w(px(160.0))
                    .gap(px(3.0))
                    .child(readout_label(store, "状态"))
                    .child(
                        text(move || store.engine_state.get().label())
                            .font_family(FONT_MONO)
                            .text_size(px(SIZE_HERO))
                            .font_weight(FontWeight::BOLD)
                            .text_color(move || palette_of(store).state_color(store.engine_state.get())),
                    ),
            )
            // Col 2: 本机 IP
            .child(
                view()
                    .flex_col()
                    .flex_1()
                    .min_w(px(180.0))
                    .gap(px(3.0))
                    .child(readout_label(store, "本机 IP"))
                    .child(
                        text(move || {
                            let ip = store.ip.get();
                            if ip.is_empty() {
                                SharedString::from("—")
                            } else {
                                ip
                            }
                        })
                        .font_family(FONT_MONO)
                        .text_size(px(22.0))
                        .tabular_nums()
                        .selectable(true)
                        .text_color(move || palette_of(store).text),
                    ),
            )
            // Col 3: 在线时长
            .child(
                view()
                    .flex_col()
                    .flex_1()
                    .min_w(px(160.0))
                    .gap(px(3.0))
                    .child(readout_label(store, "在线时长"))
                    .child(
                        text(move || format_uptime(store.uptime_seconds.get()))
                            .font_family(FONT_MONO)
                            .text_size(px(22.0))
                            .tabular_nums()
                            .text_color(move || palette_of(store).cyan),
                    ),
            )
            // Col 4: 账号 (with MAC tooltip)
            .child(
                view()
                    .flex_col()
                    .flex_1()
                    .min_w(px(160.0))
                    .gap(px(3.0))
                    .child(readout_label(store, "账号"))
                    .child(
                        text(move || store.active_account_masked())
                            .font_family(FONT_MONO)
                            .text_size(px(16.0))
                            .text_color(move || palette_of(store).text_dim)
                            .tooltip(
                                view()
                                    .px(px(8.0))
                                    .py(px(4.0))
                                    .rounded(px(RADIUS))
                                    .border_1()
                                    .border_color(move || palette_of(store).border)
                                    .bg(move || palette_of(store).panel_alt)
                                    .child(
                                        text(move || {
                                            let acc = store.active_account();
                                            let mac = if acc.mac.is_empty() {
                                                "(未设置)"
                                            } else {
                                                acc.mac.as_str()
                                            };
                                            SharedString::from(format!("MAC {mac}"))
                                        })
                                        .font_family(FONT_MONO)
                                        .text_size(px(SIZE_MICRO))
                                        .text_color(move || palette_of(store).text),
                                    ),
                            ),
                    ),
            ),
    );

    // Conditional alert banner (full width!)
    let show_alert = move || {
        store.online.get()
            || !store.last_error.with(|e| e.is_empty())
            || !store.last_advice.with(|a| a.is_empty())
    };
    let alert_accent = move || {
        let p = palette_of(store);
        if !store.last_error.with(|e| e.is_empty()) {
            HudPalette::state_accent(store.engine_state.get())
                .color(p)
        } else if store.online.get() {
            p.green
        } else {
            p.cyan
        }
    };
    let alert_msg = move || {
        let err = store.last_error.get();
        if !err.is_empty() {
            return err;
        }
        if store.online.get() {
            let ip = store.ip.get();
            if ip.is_empty() {
                SharedString::from("已上线")
            } else {
                SharedString::from(format!("已上线 · {ip}"))
            }
        } else {
            SharedString::from("")
        }
    };
    let alert_advice = move || {
        let adv = store.last_advice.get();
        if !adv.is_empty() {
            return adv;
        }
        if store.online.get() && store.last_error.with(|e| e.is_empty()) {
            SharedString::from("保活循环运行中。")
        } else {
            SharedString::from("")
        }
    };

    let alert_banner = when(show_alert, move || {
        view()
            .flex_col()
            .w_full()
            .gap(px(4.0))
            .px(px(14.0))
            .py(px(10.0))
            .rounded(px(RADIUS))
            .border_l(px(3.0))
            .border_l_color(alert_accent)
            .bg(move || palette_of(store).panel_alt)
            .child(
                text(alert_msg)
                    .text_size(px(SIZE_BODY))
                    .text_color(move || {
                        if !store.last_error.with(|e| e.is_empty()) {
                            alert_accent()
                        } else {
                            palette_of(store).text_dim
                        }
                    }),
            )
            .child(when(
                move || !alert_advice().is_empty(),
                move || {
                    text(alert_advice)
                        .text_size(px(SIZE_BODY))
                        .text_color(move || palette_of(store).amber)
                },
            ))
    });

    // 5 Action buttons
    let actions = view()
        .flex_row()
        .flex_wrap()
        .w_full()
        .gap(px(10.0))
        .child(hud_button(
            store,
            "登录",
            HudAccent::Green,
            Some(IconName::Power),
            true,
            move || store.request_login(),
        ))
        .child(hud_button(
            store,
            "注销",
            HudAccent::Amber,
            Some(IconName::Logout),
            false,
            move || store.request_logout(),
        ))
        .child(hud_button(
            store,
            "重新连接",
            HudAccent::Cyan,
            Some(IconName::Refresh),
            false,
            move || store.request_reconnect(),
        ))
        .child(hud_button(
            store,
            "端口诊断",
            HudAccent::Violet,
            Some(IconName::Medical),
            false,
            move || store.diagnose_ports(),
        ))
        .child(hud_button(
            store,
            "导出日志",
            HudAccent::TextDim,
            Some(IconName::Save),
            false,
            move || store.export_logs(),
        ));

    // 6-column bottom stats row
    let stats_row = view()
        .flex_row()
        .flex_wrap()
        .w_full()
        .gap(px(GAP))
        .child(stat_cell(store, "今日在线", move || {
            SharedString::from(format_uptime(store.stats_view.with(|s| s.today_seconds)))
        }))
        .child(stat_cell(store, "本周在线", move || {
            SharedString::from(format_uptime(store.stats_view.with(|s| s.week_seconds)))
        }))
        .child(stat_cell(store, "掉线次数", move || {
            SharedString::from(store.stats_view.with(|s| s.today_drops.to_string()))
        }))
        .child(stat_cell(store, "延迟", move || {
            SharedString::from(match store.stats_view.with(|s| s.rtt_ms) {
                Some(ms) => format!("{ms:.0} ms"),
                None => "—".to_owned(),
            })
        }))
        .child(stat_cell(store, "丢包", move || {
            SharedString::from(match store.stats_view.with(|s| s.loss_pct) {
                Some(pct) => format!("{pct:.0}%"),
                None => "—".to_owned(),
            })
        }))
        .child(
            view()
                .flex_col()
                .flex_1()
                .min_w(px(140.0))
                .gap(px(2.0))
                .child(
                    text("本次流量")
                        .font_family(FONT_MONO)
                        .text_size(px(SIZE_MICRO))
                        .text_color(move || palette_of(store).text_muted),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0))
                        .child(icon(IconName::ArrowDown, 13.0, move || {
                            palette_of(store).cyan
                        }))
                        .child(
                            text(move || {
                                SharedString::from(format_bytes(
                                    store.stats_view.with(|s| s.session_rx),
                                ))
                            })
                            .font_family(FONT_MONO)
                            .text_size(px(15.0))
                            .tabular_nums()
                            .text_color(move || palette_of(store).text),
                        )
                        .child(view().w(px(4.0)))
                        .child(icon(IconName::ArrowUp, 13.0, move || {
                            palette_of(store).green
                        }))
                        .child(
                            text(move || {
                                SharedString::from(format_bytes(
                                    store.stats_view.with(|s| s.session_tx),
                                ))
                            })
                            .font_family(FONT_MONO)
                            .text_size(px(15.0))
                            .tabular_nums()
                            .text_color(move || palette_of(store).text),
                        ),
                ),
        );

    view()
        .flex_col()
        .flex_1()
        .w_full()
        .gap(px(GAP))
        .child(hud_view(store))
        .child(hero)
        .child(alert_banner)
        .child(actions)
        .child(stats_row)
}

fn readout_label(store: Store, label: &'static str) -> impl IntoElement {
    text(label)
        .font_family(FONT_MONO)
        .text_size(px(SIZE_LABEL))
        .text_color(move || palette_of(store).text_muted)
}

fn stat_cell(
    store: Store,
    label: &'static str,
    value: impl Fn() -> SharedString + 'static,
) -> impl IntoElement {
    view()
        .flex_col()
        .flex_1()
        .min_w(px(110.0))
        .gap(px(2.0))
        .child(
            text(label)
                .font_family(FONT_MONO)
                .text_size(px(SIZE_MICRO))
                .text_color(move || palette_of(store).text_muted),
        )
        .child(
            text(value)
                .font_family(FONT_MONO)
                .text_size(px(15.0))
                .tabular_nums()
                .text_color(move || palette_of(store).text),
        )
}
