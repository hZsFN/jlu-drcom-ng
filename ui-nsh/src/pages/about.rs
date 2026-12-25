//! About page (`关于`) — runtime environment, implementation & AGPL-3.0 notes,
//! update check / dialog trigger, data directory, log export, port diagnostics,
//! self-check, troubleshooting guide Markdown modal, and online docs link.

use nsh_core::prelude::*;

use crate::backend::REPO_URL;
use crate::store::Store;
use crate::ui::controls::{hud_button, hud_button_dyn, hud_button_sm, hud_panel};
use crate::ui::icons::IconName;
use crate::ui::theme::{FONT_MONO, GAP, HudAccent, PAD, SIZE_BODY, SIZE_LABEL, SIZE_MICRO, palette_of};

const IMPLEMENTATION_NOTES: [&str; 5] = [
    "协议实现按「挑战 → 登录 → keepalive1 → keepalive2」四段报文循环工作，报文构造已与可用实现的真实抓包逐字节比对一致。",
    "注销说明：本变体的 Dr.COM 没有客户端注销报文，「注销」等于停止保活并关闭套接字，服务端在超时后释放会话。",
    "密码在 Windows 使用 DPAPI（绑定当前系统账号）加密、在 Linux/macOS 使用 Fernet 加密后以 Base64 存储；两者均不可用时才降级为可逆混淆并在界面明确告警。",
    "账号写入日志前会脱敏，密码任何时候都不写日志。",
    "本程序以 AGPL-3.0 分发：原版客户端实现按 GPL-3.0 发布，依 GPLv3 第 13 条与 AGPLv3 的组合条款，整体改用 AGPL-3.0；用它对外提供网络服务时，修改后的源码同样要公开。",
];

fn env_row(
    store: Store,
    key: &'static str,
    value: impl Fn() -> SharedString + 'static,
) -> impl IntoElement {
    view()
        .flex_row()
        .items_start()
        .w_full()
        .gap(px(10.0))
        .child(
            text(key)
                .w(px(120.0))
                .flex_shrink_0()
                .font_family(FONT_MONO)
                .text_size(px(SIZE_LABEL))
                .text_color(move || palette_of(store).text_muted),
        )
        .child(
            text(value)
                .flex_1()
                .font_family(FONT_MONO)
                .text_size(px(SIZE_BODY))
                .selectable(true)
                .text_color(move || palette_of(store).text),
        )
}

pub fn view_about() -> impl IntoElement {
    let store = use_context::<Store>().expect("Store context missing");

    let env_panel = hud_panel(
        store,
        "运行环境",
        HudAccent::Cyan,
        view()
            .flex_col()
            .w_full()
            .gap(px(8.0))
            .child(env_row(store, "版本", move || {
                SharedString::from(store.version())
            }))
            .child(env_row(store, "许可证", || {
                SharedString::from("AGPL-3.0（源码公开，网络服务同样受约束）")
            }))
            .child(env_row(store, "项目主页", || SharedString::from(REPO_URL)))
            .child(env_row(store, "认证服务器", move || {
                store
                    .config
                    .with(|c| SharedString::from(format!("{}:{}", c.auth.server, c.auth.port)))
            }))
            .child(env_row(store, "本地绑定端口", move || {
                store
                    .config
                    .with(|c| SharedString::from(c.auth.bind_port.to_string()))
            }))
            .child(env_row(store, "数据目录", move || store.data_dir_str.get()))
            .child(env_row(store, "日志文件", move || store.log_file_str.get()))
            .child(env_row(store, "状态文件", move || store.status_file_str.get()))
            .child(when(
                move || store.config.with(|c| c.api.enabled),
                move || {
                    env_row(store, "控制令牌", move || {
                        if store.api_running.get() {
                            store.api_token.get()
                        } else {
                            SharedString::from("（接口未运行）")
                        }
                    })
                },
            )),
    );

    let notes_col = IMPLEMENTATION_NOTES.into_iter().fold(
        view().flex_col().w_full().gap(px(8.0)),
        |col, note| {
            col.child(
                text(note)
                    .text_size(px(SIZE_BODY))
                    .selectable(true)
                    .text_color(move || palette_of(store).text_dim),
            )
        },
    );
    let notes_panel = hud_panel(store, "实现说明", HudAccent::Cyan, notes_col);

    let actions_row = view()
        .flex_row()
        .flex_wrap()
        .w_full()
        .gap(px(10.0))
        .child(hud_button(
            store,
            "检查更新",
            HudAccent::Cyan,
            Some(IconName::Update),
            false,
            move || store.check_updates(),
        ))
        .child(hud_button(
            store,
            "打开数据目录",
            HudAccent::Cyan,
            Some(IconName::Folder),
            false,
            move || store.open_data_dir(),
        ))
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
            "端口诊断",
            HudAccent::Violet,
            Some(IconName::Medical),
            false,
            move || store.diagnose_ports(),
        ));

    let update_status_row = view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .w_full()
        .gap(px(10.0))
        .child(
            text(move || store.update_status_text.get())
                .font_family(FONT_MONO)
                .text_size(px(SIZE_MICRO))
                .selectable(true)
                .text_color(move || {
                    let p = palette_of(store);
                    if store.available_update.with(|u| u.is_some()) {
                        p.cyan
                    } else {
                        p.text_muted
                    }
                }),
        )
        .child(when(
            move || store.available_update.with(|u| u.is_some()),
            move || {
                hud_button_sm(
                    store,
                    "查看更新",
                    HudAccent::Cyan,
                    Some(IconName::Update),
                    move || store.open_update_dialog(),
                )
            },
        ));

    let troubleshoot_panel = hud_panel(
        store,
        "遇到问题",
        HudAccent::Amber,
        view()
            .flex_col()
            .w_full()
            .gap(px(10.0))
            .child(
                text(
                    "连不上、卡在获取挑战码、报端口被占——先跑一次自检，它会把账号、端口、路由、核心、自启、权限逐项查一遍；需要管理员权限的项目会明确标为「跳过」，不会假装通过。",
                )
                .text_size(px(SIZE_BODY))
                .text_color(move || palette_of(store).text_dim),
            )
            .child(
                view()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(10.0))
                    .child(hud_button_dyn(
                        store,
                        move || {
                            if store.selfcheck_running.get() {
                                SharedString::from("正在检测…")
                            } else {
                                SharedString::from("常见错误检测")
                            }
                        },
                        || HudAccent::Amber,
                        Some(Box::new(|| IconName::Troubleshoot)),
                        false,
                        move || store.selfcheck_running.get(),
                        move || store.run_selfcheck(),
                    ))
                    .child(hud_button(
                        store,
                        "排障指南",
                        HudAccent::Cyan,
                        Some(IconName::Book),
                        false,
                        move || store.show_guide_dialog(),
                    ))
                    .child(hud_button(
                        store,
                        "在线文档",
                        HudAccent::Violet,
                        Some(IconName::Globe),
                        false,
                        move || store.open_guide_online(),
                    )),
            ),
    );

    scroll().flex_1().w_full().min_h(px(0.0)).child(
        view()
            .flex_col()
            .w_full()
            .gap(px(GAP))
            .pb(px(PAD))
            .child(env_panel)
            .child(notes_panel)
            .child(actions_row)
            .child(update_status_row)
            .child(troubleshoot_panel),
    )
}
