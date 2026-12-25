//! Account page (`账号`) — credentials editor with DPAPI/Fernet note,
//! MAC detection, port diagnostics, and multi-account manager.

use nsh_core::prelude::*;

use crate::backend::netiface;
use crate::store::Store;
use crate::ui::controls::{hud_button, hud_button_sm, hud_input, hud_panel, hud_switch};
use crate::ui::icons::IconName;
use crate::ui::theme::{
    FONT_MONO, GAP, HudAccent, PAD, RADIUS, SIZE_BODY, SIZE_LABEL, SIZE_MICRO, palette_of,
};

pub fn view_account() -> impl IntoElement {
    let store = use_context::<Store>().expect("Store context missing");

    let initial = store.config.with_untracked(|c| c.active_account().cloned().unwrap_or_default());
    let account_sig = signal(initial.account.clone());
    let mac_sig = signal(initial.mac.clone());
    let label_sig = signal(initial.label.clone());
    let password_sig = signal(String::new());
    let auto_login_sig = signal(initial.auto_login);
    let last_active_id = stored(initial.id.clone());

    // Resync draft inputs when the active account switches (e.g. switch / add / delete),
    // without clobbering unsaved edits when unrelated config flags change.
    effect(move || {
        let current = store
            .config
            .with(|c| c.active_account().cloned().unwrap_or_default());
        if current.id != last_active_id.get() {
            last_active_id.replace(current.id.clone());
            account_sig.set(current.account);
            mac_sig.set(current.mac);
            label_sig.set(current.label);
            password_sig.set(String::new());
            auto_login_sig.set(current.auto_login);
        }
    });

    let form_panel = hud_panel(
        store,
        "账号与网卡",
        HudAccent::Cyan,
        view()
            .flex_col()
            .w_full()
            .gap(px(GAP))
            .child(
                text(
                    "凭据保存在本机配置中，密码在 Windows 使用 DPAPI、在 Linux/macOS 使用 Fernet 加密，配置文件里看不到明文。",
                )
                .text_size(px(SIZE_BODY))
                .text_color(move || palette_of(store).text_dim),
            )
            .child(hud_input(
                store,
                "学号 / 账号",
                account_sig,
                "例如 2023xxxxxxxx",
                false,
                true,
                None,
            ))
            .child(hud_input(
                store,
                "网卡 MAC",
                mac_sig,
                "AA:BB:CC:DD:EE:FF",
                false,
                true,
                None,
            ))
            .child(
                text(
                    "填什么都行，只要和开网时登记的那一个一致就能认证过；建议填自己物理网卡（有线或无线）的地址，别用虚拟网卡的。",
                )
                .text_size(px(SIZE_MICRO))
                .text_color(move || palette_of(store).text_dim),
            )
            .child(hud_input(
                store,
                "备注名（可选）",
                label_sig,
                "例如 宿舍以太网",
                false,
                false,
                None,
            ))
            .child(hud_input(
                store,
                "密码",
                password_sig,
                "留空表示不修改",
                true,
                true,
                Some(SharedString::from("留空表示不修改")),
            ))
            .child(hud_switch(
                store,
                "开机后自动登录此账号",
                move || auto_login_sig.get(),
                || false,
                move |next| auto_login_sig.set(next),
            ))
            .child(
                text(move || store.credential_note.get())
                    .font_family(FONT_MONO)
                    .text_size(px(SIZE_MICRO))
                    .text_color(move || palette_of(store).text_muted),
            )
            .child(
                view()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(10.0))
                    .pt(px(2.0))
                    .child(hud_button(
                        store,
                        "保存",
                        HudAccent::Green,
                        Some(IconName::Save),
                        true,
                        move || {
                            let acc = account_sig.get_untracked();
                            let mac = mac_sig.get_untracked();
                            let label = label_sig.get_untracked();
                            let pw = password_sig.get_untracked();
                            let auto = auto_login_sig.get_untracked();
                            let pw_opt = if pw.is_empty() { None } else { Some(pw) };
                            let valid_for_clear = !acc.trim().is_empty()
                                && (mac.trim().is_empty()
                                    || netiface::parse_mac(mac.trim()).is_ok());
                            store.save_account(acc, mac, label, pw_opt, auto);
                            if valid_for_clear {
                                password_sig.set(String::new());
                            }
                        },
                    ))
                    .child(hud_button(
                        store,
                        "自动识别 MAC",
                        HudAccent::Cyan,
                        Some(IconName::Search),
                        false,
                        move || {
                            if let Some(detected) = store.detect_mac() {
                                mac_sig.set(detected);
                            }
                        },
                    ))
                    .child(hud_button(
                        store,
                        "测试端口占用",
                        HudAccent::Violet,
                        Some(IconName::Medical),
                        false,
                        move || store.diagnose_ports(),
                    )),
            ),
    );

    let list_panel = accounts_panel(store);

    scroll().flex_1().w_full().min_h(px(0.0)).child(
        view()
            .flex_col()
            .w_full()
            .gap(px(GAP))
            .pb(px(PAD))
            .child(form_panel)
            .child(list_panel),
    )
}

fn accounts_panel(store: Store) -> impl IntoElement {
    let header = view()
        .flex_row()
        .items_center()
        .justify_between()
        .w_full()
        .gap(px(8.0))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(
                    view()
                        .w(px(3.0))
                        .h(px(13.0))
                        .bg(move || palette_of(store).cyan),
                )
                .child(
                    text(move || {
                        let count = store.config.with(|c| c.accounts.len());
                        SharedString::from(format!("账号列表（{count}）"))
                    })
                    .font_family(FONT_MONO)
                    .text_size(px(SIZE_LABEL))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(move || palette_of(store).cyan),
                ),
        )
        .child(hud_button_sm(
            store,
            "新增账号",
            HudAccent::Green,
            Some(IconName::Plus),
            move || store.add_account(),
        ));

    let rows = view().flex_col().w_full().gap(px(8.0)).child(when(
        move || store.config.with(|c| c.accounts.is_empty()),
        move || {
            text("暂无账号。")
                .text_size(px(SIZE_BODY))
                .text_color(move || palette_of(store).text_muted)
        },
    )).child(each(
        move || store.config.with(|c| c.accounts.clone()),
        |acc| acc.id.clone(),
        move |acc, _idx| {
            let is_active = move || {
                let id = acc.with(|a| a.id.clone());
                store.config.with(|c| c.active_account_id == id)
            };
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .w_full()
                .gap(px(12.0))
                .p(px(10.0))
                .rounded(px(RADIUS))
                .border_1()
                .border_color(move || palette_of(store).border)
                .bg(move || {
                    let p = palette_of(store);
                    if is_active() {
                        p.panel_alt
                    } else {
                        transparent_black()
                    }
                })
                .child(
                    view()
                        .w(px(8.0))
                        .h(px(8.0))
                        .flex_shrink_0()
                        .rounded_full()
                        .bg(move || {
                            let p = palette_of(store);
                            if is_active() { p.green } else { p.border }
                        }),
                )
                .child(
                    text(move || SharedString::from(acc.with(|a| a.display_name())))
                        .text_size(px(SIZE_BODY))
                        .text_color(move || palette_of(store).text),
                )
                .child(
                    text(move || {
                        acc.with(|a| {
                            if a.mac.is_empty() {
                                SharedString::from("(无 MAC)")
                            } else {
                                SharedString::from(a.mac.clone())
                            }
                        })
                    })
                    .font_family(FONT_MONO)
                    .text_size(px(SIZE_MICRO))
                    .text_color(move || palette_of(store).text_muted),
                )
                .child(
                    text(move || {
                        acc.with(|a| {
                            SharedString::from(if a.has_password() {
                                "已存密码"
                            } else {
                                "无密码"
                            })
                        })
                    })
                    .text_size(px(SIZE_MICRO))
                    .text_color(move || palette_of(store).text_muted),
                )
                .child(view().flex_1())
                .child(hud_button_sm(
                    store,
                    "切换",
                    HudAccent::Cyan,
                    None,
                    move || {
                        let id = acc.with_untracked(|a| a.id.clone());
                        store.activate_account(&id);
                    },
                ))
                .child(hud_button_sm(
                    store,
                    "删除",
                    HudAccent::Danger,
                    Some(IconName::Trash),
                    move || {
                        let id = acc.with_untracked(|a| a.id.clone());
                        store.delete_account(&id);
                    },
                ))
        },
    ));

    view()
        .flex_col()
        .w_full()
        .gap(px(GAP))
        .p(px(PAD))
        .rounded(px(RADIUS))
        .border_1()
        .border_color(move || palette_of(store).border)
        .bg(move || palette_of(store).panel)
        .child(header)
        .child(rows)
}
