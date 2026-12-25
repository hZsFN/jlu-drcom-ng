//! Logs page (`日志`) — virtualized native log console with pause/resume,
//! live `protocol_hex` dump toggle, log export, and privacy masking note.

use nsh_core::prelude::*;

use crate::store::Store;
use crate::ui::controls::{hud_button, hud_button_dyn};
use crate::ui::icons::IconName;
use crate::ui::theme::{FONT_MONO, GAP, HudAccent, HudPalette, RADIUS, SIZE_BODY, SIZE_MICRO, palette_of};

fn level_color(p: HudPalette, level: &str, is_packet: bool) -> Hsla {
    if is_packet || level == "PACKET" {
        return p.violet;
    }
    match level {
        "ERROR" | "CRITICAL" => p.danger,
        "WARNING" => p.amber,
        _ => p.text_dim,
    }
}

pub fn view_logs() -> impl IntoElement {
    let store = use_context::<Store>().expect("Store context missing");

    let pause_btn = hud_button_dyn(
        store,
        move || {
            if store.log_paused.get() {
                let pending = store.pending_log_count.get();
                if pending > 0 {
                    SharedString::from(format!("继续（+{pending}）"))
                } else {
                    SharedString::from("继续刷新")
                }
            } else {
                SharedString::from("暂停刷新")
            }
        },
        || HudAccent::Amber,
        Some(Box::new(move || {
            if store.log_paused.get() {
                IconName::Play
            } else {
                IconName::Pause
            }
        })),
        false,
        || false,
        move || store.toggle_log_pause(),
    );

    let hex_btn = hud_button_dyn(
        store,
        move || {
            let on = store.config.with(|c| c.logging.protocol_hex);
            SharedString::from(if on {
                "协议转储：开"
            } else {
                "协议转储：关"
            })
        },
        || HudAccent::Cyan,
        Some(Box::new(|| IconName::Terminal)),
        false,
        || false,
        move || store.toggle_protocol_hex(),
    );

    let toolbar = view()
        .flex_row()
        .flex_wrap()
        .w_full()
        .items_center()
        .gap(px(GAP))
        .child(pause_btn)
        .child(hex_btn)
        .child(hud_button(
            store,
            "导出日志",
            HudAccent::Green,
            Some(IconName::Save),
            false,
            move || store.export_logs(),
        ))
        .child(hud_button(
            store,
            "打开日志目录",
            HudAccent::Violet,
            Some(IconName::Folder),
            false,
            move || store.open_log_dir(),
        ));

    // Virtualized log console: NEVER create `signal()` inside the row builder
    // and NEVER snapshot row data into locals; read reactively via `at.index()`
    // with bounds-safe `.get(i)` and stable `.key_at(...)`.
    let log_list = list(
        move || store.logs.with(|rows| rows.len()),
        move |at| {
            view()
                .flex_row()
                .items_start()
                .w_full()
                .px(px(10.0))
                .py(px(2.0))
                .gap(px(8.0))
                .child(
                    text(move || {
                        let i = at.index();
                        store
                            .logs
                            .with(|rows| rows.get(i).map(|r| r.clock.clone()).unwrap_or_default())
                    })
                    .w(px(64.0))
                    .flex_shrink_0()
                    .font_family(FONT_MONO)
                    .text_size(px(SIZE_MICRO))
                    .tabular_nums()
                    .text_color(move || palette_of(store).text_muted),
                )
                .child(
                    text(move || {
                        let i = at.index();
                        store.logs.with(|rows| {
                            rows.get(i)
                                .map(|r| SharedString::from(format!("{:<7}", r.level)))
                                .unwrap_or_default()
                        })
                    })
                    .w(px(62.0))
                    .flex_shrink_0()
                    .font_family(FONT_MONO)
                    .text_size(px(SIZE_MICRO))
                    .text_color(move || {
                        let p = palette_of(store);
                        let i = at.index();
                        store.logs.with(|rows| match rows.get(i) {
                            Some(r) => level_color(p, &r.level, r.is_packet),
                            None => p.text_dim,
                        })
                    }),
                )
                .child(
                    text(move || {
                        let i = at.index();
                        store
                            .logs
                            .with(|rows| rows.get(i).map(|r| r.message.clone()).unwrap_or_default())
                    })
                    .flex_1()
                    .font_family(FONT_MONO)
                    .text_size(px(SIZE_MICRO))
                    .selectable(true)
                    .text_color(move || {
                        let p = palette_of(store);
                        let i = at.index();
                        store.logs.with(|rows| match rows.get(i) {
                            Some(r) => level_color(p, &r.level, r.is_packet),
                            None => p.text_dim,
                        })
                    }),
                )
        },
    )
    .key_at(move |i| store.logs.with(|rows| rows.get(i).map(|r| r.seq).unwrap_or(0)))
    .estimated_item_size(px(22.0))
    .initial_scroll_at_end()
    .flex_1()
    .w_full()
    .min_h(px(0.0))
    .py(px(6.0))
    .empty(
        view()
            .flex_1()
            .items_center()
            .justify_center()
            .p(px(24.0))
            .child(
                text("暂无日志输出。")
                    .font_family(FONT_MONO)
                    .text_size(px(SIZE_BODY))
                    .text_color(move || palette_of(store).text_muted),
            ),
    );

    let console_panel = view()
        .flex_col()
        .flex_1()
        .w_full()
        .min_h(px(0.0))
        .rounded(px(RADIUS))
        .border_1()
        .border_color(move || palette_of(store).border)
        .bg(move || palette_of(store).panel_sunk)
        .overflow_hidden()
        .child(log_list);

    let footer = view()
        .flex_col()
        .w_full()
        .gap(px(4.0))
        .child(
            text(move || {
                let path = store.log_file_str.get();
                SharedString::from(format!("日志文件：{path}"))
            })
            .font_family(FONT_MONO)
            .text_size(px(SIZE_MICRO))
            .selectable(true)
            .text_color(move || palette_of(store).text_muted),
        )
        .child(
            text("账号在写入日志前已脱敏（形如 20****26）；密码从不写入日志。")
                .text_size(px(SIZE_MICRO))
                .text_color(move || palette_of(store).text_muted),
        );

    view()
        .flex_col()
        .flex_1()
        .w_full()
        .min_h(px(0.0))
        .gap(px(GAP))
        .child(toolbar)
        .child(console_panel)
        .child(footer)
}
