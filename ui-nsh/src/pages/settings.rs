//! Settings page (`设置`) — all 8 scrollable panels matching the original Flet UI.

use nsh_core::prelude::*;

use crate::store::Store;
use crate::ui::controls::{hud_button, hud_input, hud_panel, hud_segmented, hud_switch};
use crate::ui::icons::IconName;
use crate::ui::theme::{GAP, HudAccent, PAD, SIZE_BODY, SIZE_MICRO, palette_of};

pub fn view_settings() -> impl IntoElement {
    let store = use_context::<Store>().expect("Store context missing");
    let cfg = store.config.get_untracked();

    // --- 1. Reconnect & throttle draft signals ---
    let min_delay_sig = signal(format_num(cfg.reconnect.min_delay));
    let max_delay_sig = signal(format_num(cfg.reconnect.max_delay));
    let quiet_start_sig = signal(cfg.reconnect.quiet_hours_start.clone());
    let quiet_end_sig = signal(cfg.reconnect.quiet_hours_end.clone());

    let save_reconnect_now = move |enabled: bool, quiet_enabled: bool| {
        let min_raw = min_delay_sig.get_untracked();
        let max_raw = max_delay_sig.get_untracked();
        let min_d = if min_raw.trim().is_empty() {
            5.0
        } else {
            match min_raw.trim().parse::<f64>() {
                Ok(v) => v,
                Err(_) => {
                    store.flash("重试间隔必须是数字", false);
                    return;
                }
            }
        };
        let max_d = if max_raw.trim().is_empty() {
            300.0
        } else {
            match max_raw.trim().parse::<f64>() {
                Ok(v) => v,
                Err(_) => {
                    store.flash("重试间隔必须是数字", false);
                    return;
                }
            }
        };
        store.save_reconnect(
            enabled,
            min_d,
            max_d,
            quiet_enabled,
            quiet_start_sig.get_untracked(),
            quiet_end_sig.get_untracked(),
        );
    };

    let reconnect_panel = hud_panel(
        store,
        "重连与节流",
        HudAccent::Cyan,
        view()
            .flex_col()
            .w_full()
            .gap(px(GAP))
            .child(hud_switch(
                store,
                "掉线后自动重连",
                move || store.config.with(|c| c.reconnect.enabled),
                || false,
                move |next| {
                    let quiet = store.config.with_untracked(|c| c.reconnect.quiet_hours_enabled);
                    save_reconnect_now(next, quiet);
                },
            ))
            .child(
                view()
                    .flex_row()
                    .flex_wrap()
                    .w_full()
                    .gap(px(10.0))
                    .child(view().flex_1().min_w(px(180.0)).child(hud_input(
                        store,
                        "最小重试间隔（秒）",
                        min_delay_sig,
                        "5",
                        false,
                        true,
                        None,
                    )))
                    .child(view().flex_1().min_w(px(180.0)).child(hud_input(
                        store,
                        "最大重试间隔（秒）",
                        max_delay_sig,
                        "300",
                        false,
                        true,
                        None,
                    ))),
            )
            .child(hud_switch(
                store,
                "启用夜间静默（重连间隔放宽）",
                move || store.config.with(|c| c.reconnect.quiet_hours_enabled),
                || false,
                move |next| {
                    let enabled = store.config.with_untracked(|c| c.reconnect.enabled);
                    save_reconnect_now(enabled, next);
                },
            ))
            .child(
                view()
                    .flex_row()
                    .flex_wrap()
                    .w_full()
                    .gap(px(10.0))
                    .child(view().flex_1().min_w(px(180.0)).child(hud_input(
                        store,
                        "静默开始（HH:MM）",
                        quiet_start_sig,
                        "01:00",
                        false,
                        true,
                        None,
                    )))
                    .child(view().flex_1().min_w(px(180.0)).child(hud_input(
                        store,
                        "静默结束（HH:MM）",
                        quiet_end_sig,
                        "06:00",
                        false,
                        true,
                        None,
                    ))),
            )
            .child(view().flex_row().child(hud_button(
                store,
                "保存重连策略",
                HudAccent::Cyan,
                None,
                false,
                move || {
                    let (enabled, quiet) = store
                        .config
                        .with_untracked(|c| (c.reconnect.enabled, c.reconnect.quiet_hours_enabled));
                    save_reconnect_now(enabled, quiet);
                },
            ))),
    );

    // --- 2. Startup & window ---
    let has_tray = move || cfg!(target_os = "windows") || store.native_tray_active.get();
    let autostart_label = if cfg!(target_os = "windows") {
        "开机自动启动"
    } else {
        "开机自动启动（当前环境无系统托盘）"
    };
    let startup_panel = hud_panel(
        store,
        "启动与窗口",
        HudAccent::Cyan,
        view()
            .flex_col()
            .w_full()
            .gap(px(8.0))
            .child(hud_switch(
                store,
                autostart_label,
                move || store.autostart_enabled.get(),
                || false,
                move |next| store.toggle_autostart(next),
            ))
            .child(hud_switch(
                store,
                "启动后自动登录",
                move || store.config.with(|c| c.ui.auto_login_on_launch),
                || false,
                move |next| store.set_ui_flag("auto_login_on_launch", next),
            ))
            .child(
                text("点击窗口右上角关闭按钮时：")
                    .pt(px(2.0))
                    .text_size(px(SIZE_BODY))
                    .text_color(move || palette_of(store).text_dim),
            )
            .child(hud_segmented(
                store,
                vec![
                    ("ask", "每次询问"),
                    ("tray", "最小化到托盘"),
                    ("quit", "直接退出"),
                ],
                move || store.config.with(|c| c.ui.close_action.clone()),
                move |val| store.set_close_action(val),
            ))
            .child(
                text(move || {
                    let action = store.config.with(|c| c.ui.close_action.clone());
                    let native_tray = store.native_tray_active.get();
                    let native_core = store.native_core_active.get();
                    let release = store.config.with(|c| c.ui.release_ui_on_close);
                    SharedString::from(match action.as_str() {
                        "ask" => "每次点关闭都会询问，并可选「记住我的选择」。",
                        "tray" => {
                            if native_tray {
                                "关闭即整个界面进程退出（只留约 1 MB 的原生核心），认证不断；点托盘图标可重新打开窗口。"
                            } else if has_tray() {
                                if release {
                                    "关闭即释放界面进程并退到托盘，可回收一百多 MB 内存；认证继续在后台运行，点击托盘图标重新打开（约 1 秒）。"
                                } else {
                                    "关闭即隐藏到托盘，认证继续在后台运行；要真正退出请用托盘菜单的「退出」，或在「设置」里改回。"
                                }
                            } else if native_core {
                                "当前桌面未检测到系统托盘，关闭即退出界面进程并由原生核心 drcomd 在后台继续认证；可从应用菜单重新打开窗口。"
                            } else {
                                "当前环境无可用系统托盘，关闭窗口将改为最小化到任务栏，认证不中断。"
                            }
                        }
                        _ => "关闭即退出程序，认证会中断。",
                    })
                })
                .text_size(px(SIZE_MICRO))
                .text_color(move || {
                    let p = palette_of(store);
                    if store.config.with(|c| c.ui.close_action == "quit") {
                        p.amber
                    } else {
                        p.text_muted
                    }
                }),
            )
            .child(when(
                move || store.native_tray_active.get(),
                move || {
                    hud_switch(
                        store,
                        "关闭窗口时释放界面内存（原生核心模式下界面进程整体退出）",
                        || true,
                        || true,
                        |_| {},
                    )
                },
            ))
            .child(when(
                move || !store.native_tray_active.get(),
                move || {
                    hud_switch(
                        store,
                        "关闭窗口时释放界面内存（约 100–190 MB，重新打开约需 1 秒）",
                        move || store.config.with(|c| c.ui.release_ui_on_close),
                        move || !has_tray(),
                        move |next| store.set_ui_flag("release_ui_on_close", next),
                    )
                },
            )),
    );

    // --- 3. HUD & accessibility (all take effect IMMEDIATELY) ---
    let accessibility_panel = hud_panel(
        store,
        "界面与无障碍",
        HudAccent::Cyan,
        view()
            .flex_col()
            .w_full()
            .gap(px(6.0))
            .child(hud_switch(
                store,
                "减少动态效果（关闭扫描线扫过动画）",
                move || store.config.with(|c| c.ui.reduce_motion),
                || false,
                move |next| store.set_ui_flag("reduce_motion", next),
            ))
            .child(hud_switch(
                store,
                "高对比度模式（关闭发光、加亮文字）",
                move || store.config.with(|c| c.ui.high_contrast),
                || false,
                move |next| store.set_ui_flag("high_contrast", next),
            ))
            .child(hud_switch(
                store,
                "显示 HUD 装饰层（网格 / 扫描线）",
                move || store.config.with(|c| c.ui.hud_decorations),
                || false,
                move |next| store.set_ui_flag("hud_decorations", next),
            ))
            .child(hud_switch(
                store,
                "扫描线扫过动画（默认关，开了会更耗电）",
                move || store.config.with(|c| c.ui.scanline_animation),
                move || store.reduce_motion(),
                move |next| store.set_ui_flag("scanline_animation", next),
            ))
            .child(
                text(
                    "所有正文颜色与背景的对比度均已实测 ≥ 4.5:1（WCAG AA）。本程序不降低窗口整体不透明度——HUD 质感来自不透明深色底 + 半透明装饰层，这样文字不会被桌面内容冲淡。",
                )
                .pt(px(2.0))
                .text_size(px(SIZE_MICRO))
                .text_color(move || palette_of(store).text_muted),
            ),
    );

    // --- 4. Notifications ---
    let webhook_sig = signal(cfg.notify.webhook.clone());
    let hook_cmd_sig = signal(cfg.notify.command.clone());

    let notify_panel = hud_panel(
        store,
        "通知",
        HudAccent::Cyan,
        view()
            .flex_col()
            .w_full()
            .gap(px(GAP))
            .child(hud_switch(
                store,
                "桌面通知",
                move || store.config.with(|c| c.notify.desktop),
                || false,
                move |next| {
                    store.save_notify(
                        next,
                        webhook_sig.get_untracked(),
                        hook_cmd_sig.get_untracked(),
                    );
                },
            ))
            .child(hud_input(
                store,
                "Webhook URL（可选）",
                webhook_sig,
                "POST JSON 到该地址",
                false,
                true,
                None,
            ))
            .child(hud_input(
                store,
                "外部命令（可选）",
                hook_cmd_sig,
                "例如 notify.bat \"{event}\"",
                false,
                true,
                None,
            ))
            .child(view().flex_row().child(hud_button(
                store,
                "保存通知设置",
                HudAccent::Cyan,
                None,
                false,
                move || {
                    let desktop = store.config.with_untracked(|c| c.notify.desktop);
                    store.save_notify(
                        desktop,
                        webhook_sig.get_untracked(),
                        hook_cmd_sig.get_untracked(),
                    );
                },
            ))),
    );

    // --- 5. Local status API ---
    let api_port_sig = signal(cfg.api.port.to_string());

    let parse_api_port = move || -> Option<u16> {
        let raw = api_port_sig.get_untracked();
        let trimmed = raw.trim();
        let parsed = if trimmed.is_empty() {
            8848_u16
        } else {
            match trimmed.parse::<u16>() {
                Ok(p) if p >= 1 => p,
                _ => {
                    store.flash("端口必须是 1–65535 的数字", false);
                    return None;
                }
            }
        };
        Some(parsed)
    };

    let api_panel = hud_panel(
        store,
        "本地状态接口",
        HudAccent::Cyan,
        view()
            .flex_col()
            .w_full()
            .gap(px(GAP))
            .child(hud_switch(
                store,
                "启用本地状态接口（HTTP）",
                move || store.config.with(|c| c.api.enabled),
                || false,
                move |next| store.toggle_api(next),
            ))
            .child(hud_input(
                store,
                "接口端口",
                api_port_sig,
                "8848",
                false,
                true,
                None,
            ))
            .child(hud_switch(
                store,
                "同时写状态文件",
                move || store.config.with(|c| c.api.status_file),
                || false,
                move |next| {
                    let (enabled, port) =
                        store.config.with_untracked(|c| (c.api.enabled, c.api.port));
                    store.save_api(enabled, port, next);
                },
            ))
            .child(
                text(move || {
                    let dir = store.data_dir_str.get();
                    let status = store.status_file_str.get();
                    let sep = if dir.contains('\\') { "\\" } else { "/" };
                    SharedString::from(format!(
                        "GET /status /health /metrics /stats /logs /diag 开放读取。\n\
                         POST /login /logout /reconnect /probe 需要 X-DrCOM-Token 头（否则你浏览的网页可以跨站调用本机接口）。\n\
                         令牌写在 {dir}{sep}api-token.txt，「关于」页也会显示。\n\
                         状态文件：{status}"
                    ))
                })
                .text_size(px(SIZE_MICRO))
                .selectable(true)
                .text_color(move || palette_of(store).text_muted),
            )
            .child(view().flex_row().child(hud_button(
                store,
                "保存接口设置",
                HudAccent::Cyan,
                None,
                false,
                move || {
                    if let Some(port) = parse_api_port() {
                        let (enabled, status_file) = store
                            .config
                            .with_untracked(|c| (c.api.enabled, c.api.status_file));
                        store.save_api(enabled, port, status_file);
                    }
                },
            ))),
    );

    // --- 6. Probe & traffic ---
    let probe_targets_sig = signal(cfg.probe.targets.join(", "));

    let probe_panel = hud_panel(
        store,
        "探测与流量",
        HudAccent::Cyan,
        view()
            .flex_col()
            .w_full()
            .gap(px(GAP))
            .child(hud_switch(
                store,
                "启用网络质量探测（延迟 / 丢包）",
                move || store.config.with(|c| c.probe.enabled),
                || false,
                move |next| store.toggle_probe(next),
            ))
            .child(hud_input(
                store,
                "探测目标（逗号分隔）",
                probe_targets_sig,
                "http://www.baidu.com, http://www.bing.com, 10.100.61.3",
                false,
                true,
                None,
            ))
            .child(hud_switch(
                store,
                "启用流量统计",
                move || store.config.with(|c| c.traffic.enabled),
                || false,
                move |next| {
                    let enabled = store.config.with_untracked(|c| c.probe.enabled);
                    store.save_probe(enabled, probe_targets_sig.get_untracked(), next);
                },
            ))
            .child(view().flex_row().child(hud_button(
                store,
                "保存探测设置",
                HudAccent::Cyan,
                None,
                false,
                move || {
                    let (enabled, traffic) = store
                        .config
                        .with_untracked(|c| (c.probe.enabled, c.traffic.enabled));
                    store.save_probe(enabled, probe_targets_sig.get_untracked(), traffic);
                },
            ))),
    );

    // --- 7. Auto-update ---
    let mirror_sig = signal(cfg.update.mirror_prefix.clone());

    let update_panel = hud_panel(
        store,
        "自动更新",
        HudAccent::Cyan,
        view()
            .flex_col()
            .w_full()
            .gap(px(GAP))
            .child(hud_switch(
                store,
                "联网后自动检查更新（GitHub Releases，仅在校园网认证上线后请求）",
                move || store.config.with(|c| c.update.auto_check),
                || false,
                move |next| store.save_update(next, mirror_sig.get_untracked()),
            ))
            .child(hud_input(
                store,
                "下载加速镜像前缀（可选，仅限 https://，留空直连 GitHub）",
                mirror_sig,
                "例如 https://ghproxy.net",
                false,
                true,
                None,
            ))
            .child(view().flex_row().child(hud_button(
                store,
                "保存更新设置",
                HudAccent::Cyan,
                None,
                false,
                move || {
                    let auto = store.config.with_untracked(|c| c.update.auto_check);
                    store.save_update(auto, mirror_sig.get_untracked());
                },
            ))),
    );

    // --- 8. Protocol parameters (advanced) ---
    let server_sig = signal(cfg.auth.server.clone());
    let port_sig = signal(cfg.auth.port.to_string());
    let timeout_sig = signal(cfg.auth.timeout_ms.to_string());
    let keepalive_sig = signal((cfg.auth.keepalive_interval as i64).to_string());
    let bind_sig = signal(cfg.auth.bind_address.clone());

    let core_bin = if cfg!(target_os = "windows") {
        "drcomd.exe"
    } else {
        "drcomd"
    };

    let save_protocol_with = move |fallback: bool, alt_port: bool, native_core: bool| {
        let port = match parse_or_default_u16(&port_sig.get_untracked(), 61440) {
            Some(v) => v,
            None => {
                store.flash("端口/超时必须为数字", false);
                return;
            }
        };
        let timeout = match parse_or_default_u32(&timeout_sig.get_untracked(), 3000) {
            Some(v) => v,
            None => {
                store.flash("端口/超时必须为数字", false);
                return;
            }
        };
        let keepalive = match parse_or_default_f64(&keepalive_sig.get_untracked(), 20.0) {
            Some(v) => v,
            None => {
                store.flash("端口/超时必须为数字", false);
                return;
            }
        };
        store.save_protocol(
            server_sig.get_untracked(),
            port,
            timeout,
            keepalive,
            bind_sig.get_untracked(),
            fallback,
            alt_port,
            native_core,
        );
    };

    let protocol_panel = hud_panel(
        store,
        "协议参数（高级）",
        HudAccent::Amber,
        view()
            .flex_col()
            .w_full()
            .gap(px(GAP))
            .child(hud_input(
                store,
                "认证服务器",
                server_sig,
                "10.100.61.3",
                false,
                true,
                None,
            ))
            .child(
                view()
                    .flex_row()
                    .flex_wrap()
                    .w_full()
                    .gap(px(10.0))
                    .child(view().flex_1().min_w(px(140.0)).child(hud_input(
                        store,
                        "认证端口",
                        port_sig,
                        "61440",
                        false,
                        true,
                        None,
                    )))
                    .child(view().flex_1().min_w(px(140.0)).child(hud_input(
                        store,
                        "收包超时（毫秒）",
                        timeout_sig,
                        "3000",
                        false,
                        true,
                        None,
                    )))
                    .child(view().flex_1().min_w(px(140.0)).child(hud_input(
                        store,
                        "保活间隔（秒）",
                        keepalive_sig,
                        "20",
                        false,
                        true,
                        None,
                    ))),
            )
            .child(hud_input(
                store,
                "本地绑定地址（留空＝自动）",
                bind_sig,
                "留空自动选择；填 0.0.0.0 也等同于自动",
                false,
                true,
                None,
            ))
            .child(
                text(
                    "留空＝自动：交给系统选路，单网卡（只插网线或只连 WiFi）时最省事。填成具体 IP＝固定用该网卡，例如有线 172.18.x.x、无线 10.67.x.x。",
                )
                .text_size(px(SIZE_MICRO))
                .text_color(move || palette_of(store).text_muted),
            )
            .child(hud_switch(
                store,
                "收不到回应时改用本机各网卡地址重试（多网卡/VPN 抢路由时才需要）",
                move || store.config.with(|c| c.auth.auto_interface_fallback),
                || false,
                move |next| {
                    let (alt, native) = store
                        .config
                        .with_untracked(|c| (c.auth.allow_alternate_port, c.auth.native_core));
                    save_protocol_with(next, alt, native);
                },
            ))
            .child(
                view()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(10.0))
                    .child(hud_button(
                        store,
                        "保存协议参数",
                        HudAccent::Amber,
                        None,
                        false,
                        move || {
                            let (fallback, alt, native) = store.config.with_untracked(|c| {
                                (
                                    c.auth.auto_interface_fallback,
                                    c.auth.allow_alternate_port,
                                    c.auth.native_core,
                                )
                            });
                            save_protocol_with(fallback, alt, native);
                        },
                    ))
                    .child(hud_button(
                        store,
                        "查看本机可选地址",
                        HudAccent::Cyan,
                        Some(IconName::Search),
                        false,
                        move || store.detect_bind_addresses(),
                    )),
            )
            .child(hud_switch(
                store,
                "允许备选源端口自愈（61440 被占用时改用邻近端口）",
                move || store.config.with(|c| c.auth.allow_alternate_port),
                || false,
                move |next| {
                    let (fallback, native) = store
                        .config
                        .with_untracked(|c| (c.auth.auto_interface_fallback, c.auth.native_core));
                    save_protocol_with(fallback, next, native);
                },
            ))
            .child(hud_switch(
                store,
                format!("使用原生认证核心（{core_bin}，常驻约 1 MB）"),
                move || store.config.with(|c| c.auth.native_core),
                move || !store.daemon_present.get(),
                move |next| {
                    let (fallback, alt) = store.config.with_untracked(|c| {
                        (c.auth.auto_interface_fallback, c.auth.allow_alternate_port)
                    });
                    save_protocol_with(fallback, alt, next);
                },
            ))
            .child(
                text(move || {
                    if store.daemon_present.get() {
                        SharedString::from(format!(
                            "开着：认证跑在独立的 {core_bin} 里，重新打开窗口会无缝接回原会话，不中断在线；切换或修改协议参数后立即热更新生效。"
                        ))
                    } else {
                        SharedString::from(format!(
                            "找不到 {core_bin}，无法启用独立原生核心。"
                        ))
                    }
                })
                .text_size(px(SIZE_MICRO))
                .text_color(move || palette_of(store).text_dim),
            ),
    );

    scroll().flex_1().w_full().min_h(px(0.0)).child(
        view()
            .flex_col()
            .w_full()
            .gap(px(GAP))
            .pb(px(PAD))
            .child(reconnect_panel)
            .child(startup_panel)
            .child(accessibility_panel)
            .child(notify_panel)
            .child(api_panel)
            .child(probe_panel)
            .child(update_panel)
            .child(protocol_panel),
    )
}

fn format_num(v: f64) -> String {
    if v.fract() == 0.0 {
        format!("{}", v as i64)
    } else {
        format!("{v}")
    }
}

fn parse_or_default_u16(raw: &str, default: u16) -> Option<u16> {
    let t = raw.trim();
    if t.is_empty() {
        Some(default)
    } else {
        t.parse::<u16>().ok().filter(|&p| p >= 1)
    }
}

fn parse_or_default_u32(raw: &str, default: u32) -> Option<u32> {
    let t = raw.trim();
    if t.is_empty() {
        Some(default)
    } else {
        t.parse::<u32>().ok()
    }
}

fn parse_or_default_f64(raw: &str, default: f64) -> Option<f64> {
    let t = raw.trim();
    if t.is_empty() {
        Some(default)
    } else {
        t.parse::<f64>().ok()
    }
}
