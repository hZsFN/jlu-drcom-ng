//! End-to-end headless UI integration tests for JLU DrCOM NG (Pure Rust NSH).
//!
//! Runs the real `App` root component on `nsh_testing::Headless` against an
//! isolated temporary data directory and a mock `drcomd` loopback HTTP server
//! on an ephemeral port (never touching `%APPDATA%\JLU-DrCOM-NG` or port 61441).

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use nsh_core::platform::Os;
use nsh_engine::{ColorScheme, EngineConfig, Environment, Points, Root, Size};
use nsh_testing::Headless;

use nsh_app_ui_nsh::backend::config::{Account, AppConfig, ConfigStore};

/// Serialize tests that configure process-wide `DRCOM_*` env vars.
fn env_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

struct MockDaemonState {
    token: String,
    online: AtomicBool,
    state: Mutex<String>,
    ip: Mutex<String>,
    uptime_secs: Mutex<f64>,
    session_id: AtomicU64,
    login_calls: AtomicUsize,
    logout_calls: AtomicUsize,
    reconnect_calls: AtomicUsize,
    reload_calls: AtomicUsize,
    logs: Mutex<Vec<(u64, String)>>,
    next_seq: AtomicU64,
    stop: AtomicBool,
}

impl MockDaemonState {
    fn new(token: String) -> Arc<Self> {
        Arc::new(Self {
            token,
            online: AtomicBool::new(false),
            state: Mutex::new("idle".to_owned()),
            ip: Mutex::new(String::new()),
            uptime_secs: Mutex::new(0.0),
            session_id: AtomicU64::new(0),
            login_calls: AtomicUsize::new(0),
            logout_calls: AtomicUsize::new(0),
            reconnect_calls: AtomicUsize::new(0),
            reload_calls: AtomicUsize::new(0),
            logs: Mutex::new(vec![
                (1, "boot mock drcomd ready".to_owned()),
                (2, "packet tx challenge 01020304".to_owned()),
            ]),
            next_seq: AtomicU64::new(2),
            stop: AtomicBool::new(false),
        })
    }

    fn push_log(&self, line: impl Into<String>) {
        let seq = self.next_seq.fetch_add(1, Ordering::SeqCst) + 1;
        if let Ok(mut logs) = self.logs.lock() {
            logs.push((seq, line.into()));
        }
    }

    fn set_online(&self, ip: &str, uptime: f64) {
        self.online.store(true, Ordering::SeqCst);
        *self.state.lock().unwrap() = "online".to_owned();
        *self.ip.lock().unwrap() = ip.to_owned();
        *self.uptime_secs.lock().unwrap() = uptime;
        self.session_id.fetch_add(1, Ordering::SeqCst);
    }

    fn set_offline(&self, st: &str) {
        self.online.store(false, Ordering::SeqCst);
        *self.state.lock().unwrap() = st.to_owned();
        *self.ip.lock().unwrap() = String::new();
        *self.uptime_secs.lock().unwrap() = 0.0;
    }
}

struct MockDaemon {
    port: u16,
    state: Arc<MockDaemonState>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockDaemon {
    fn start(data_dir: &PathBuf) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock drcomd");
        listener.set_nonblocking(true).expect("set_nonblocking");
        let port = listener.local_addr().unwrap().port();

        let token = format!("test-token-{port}");
        fs::create_dir_all(data_dir).unwrap();
        fs::write(data_dir.join("core-token.txt"), format!("{token}\n")).unwrap();

        let state = MockDaemonState::new(token);
        let st = Arc::clone(&state);

        let handle = thread::spawn(move || {
            while !st.stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _addr)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        if n == 0 {
                            continue;
                        }
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let first_line = req.lines().next().unwrap_or("");
                        let mut parts = first_line.split_whitespace();
                        let method = parts.next().unwrap_or("");
                        let path_q = parts.next().unwrap_or("/");
                        let (path, query) = path_q.split_once('?').unwrap_or((path_q, ""));

                        let has_token = req.lines().any(|line| {
                            line.to_ascii_lowercase().starts_with("x-drcom-token:")
                                && line
                                    .split_once(':')
                                    .map(|(_, v)| v.trim() == st.token)
                                    .unwrap_or(false)
                        });

                        let (code, body) = match (method, path) {
                            ("GET", "/health") => (
                                200,
                                format!(
                                    r#"{{"online":{},"state":"{}","shutting_down":false}}"#,
                                    st.online.load(Ordering::SeqCst),
                                    st.state.lock().unwrap()
                                ),
                            ),
                            ("GET", "/status") => {
                                let online = st.online.load(Ordering::SeqCst);
                                let s = st.state.lock().unwrap().clone();
                                let ip = st.ip.lock().unwrap().clone();
                                let up = *st.uptime_secs.lock().unwrap();
                                let sid = st.session_id.load(Ordering::SeqCst);
                                (
                                    200,
                                    format!(
                                        r#"{{"app":"JLU-DrCOM-NG","core":"native","version":"2.3.0","pid":99999,"state":"{s}","online":{online},"ip":"{ip}","account":"20******26","server":"10.100.61.3","uptime_seconds":{up:.1},"session_id":{sid},"online_since":0,"traffic_if_index":1,"traffic_rx_base":1000,"traffic_tx_base":500,"session_rx":25293,"session_tx":15872,"last_reason":"","consecutive_failures":0,"shutting_down":false,"shutdown_reason":"","timestamp":1700000000}}"#
                                    ),
                                )
                            }
                            ("GET", "/logs") => {
                                if !has_token {
                                    (403, r#"{"error":"bad token"}"#.to_owned())
                                } else {
                                    let since: u64 = query
                                        .strip_prefix("since=")
                                        .and_then(|v| v.parse().ok())
                                        .unwrap_or(0);
                                    let next = st.next_seq.load(Ordering::SeqCst);
                                    let lines: Vec<String> = st
                                        .logs
                                        .lock()
                                        .unwrap()
                                        .iter()
                                        .filter(|(seq, _)| *seq > since)
                                        .map(|(_, l)| serde_json::to_string(l).unwrap())
                                        .collect();
                                    (
                                        200,
                                        format!(
                                            r#"{{"next_seq":{next},"lines":[{}]}}"#,
                                            lines.join(",")
                                        ),
                                    )
                                }
                            }
                            ("POST", "/login") => {
                                if !has_token {
                                    (403, r#"{"error":"bad token"}"#.to_owned())
                                } else {
                                    st.login_calls.fetch_add(1, Ordering::SeqCst);
                                    st.set_online("10.100.61.88", 42.0);
                                    st.push_log("online 10.100.61.88");
                                    (200, r#"{"ok":true}"#.to_owned())
                                }
                            }
                            ("POST", "/logout") => {
                                if !has_token {
                                    (403, r#"{"error":"bad token"}"#.to_owned())
                                } else {
                                    st.logout_calls.fetch_add(1, Ordering::SeqCst);
                                    st.set_offline("stopped");
                                    st.push_log("stopped user_logout");
                                    (200, r#"{"ok":true}"#.to_owned())
                                }
                            }
                            ("POST", "/reconnect") => {
                                if !has_token {
                                    (403, r#"{"error":"bad token"}"#.to_owned())
                                } else {
                                    st.reconnect_calls.fetch_add(1, Ordering::SeqCst);
                                    st.set_online("10.100.61.99", 5.0);
                                    st.push_log("reconnected 10.100.61.99");
                                    (200, r#"{"ok":true}"#.to_owned())
                                }
                            }
                            ("POST", "/reload") => {
                                if !has_token {
                                    (403, r#"{"error":"bad token"}"#.to_owned())
                                } else {
                                    st.reload_calls.fetch_add(1, Ordering::SeqCst);
                                    (200, r#"{"ok":true}"#.to_owned())
                                }
                            }
                            _ => (404, r#"{"error":"not found"}"#.to_owned()),
                        };

                        let resp = format!(
                            "HTTP/1.1 {code} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(15));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            port,
            state,
            handle: Some(handle),
        }
    }

    fn stop_server(&mut self) {
        self.state.stop.store(true, Ordering::SeqCst);
        let _ = std::net::TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], self.port)));
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for MockDaemon {
    fn drop(&mut self) {
        self.stop_server();
    }
}

fn make_temp_dir(name: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "jlu_drcom_nsh_e2e_{}_{}_{}",
        std::process::id(),
        name,
        n
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn seed_config(data_dir: &PathBuf, with_account: bool) {
    let store = ConfigStore::new(data_dir);
    let mut cfg = AppConfig::default();
    cfg.version = 2;
    cfg.ui.auto_login_on_launch = false;
    cfg.probe.enabled = false;
    cfg.update.auto_check = false;
    cfg.api.enabled = false;
    cfg.api.status_file = false;
    // Use an ephemeral free bind_port so port diagnostics & selfcheck never collide with host 61440
    let free_port = std::net::UdpSocket::bind("127.0.0.1:0")
        .map(|s| s.local_addr().unwrap().port())
        .unwrap_or(55440);
    cfg.auth.bind_port = free_port;
    cfg.auth.port = free_port;

    if with_account {
        let mut acc = Account::default();
        acc.id = "acc-primary".to_owned();
        acc.account = "2023000026".to_owned();
        acc.mac = "AA:BB:CC:DD:EE:FF".to_owned();
        acc.label = "宿舍有线".to_owned();
        acc.auto_login = false;
        cfg.active_account_id = acc.id.clone();
        cfg.accounts.push(acc);
        store
            .set_password(&mut cfg, "acc-primary", "TestPass#2026")
            .expect("encrypt test password");
    } else {
        cfg.ensure_account();
    }
    store.save(&cfg).expect("save seeded config");
}

fn start_headless_app(data_dir: &PathBuf, api_port: u16) -> Headless {
    // SAFETY: Caller holds `env_lock()` across the entire test.
    unsafe {
        std::env::set_var("DRCOM_DATA_DIR", data_dir);
        std::env::set_var("DRCOM_API_PORT", api_port.to_string());
        std::env::set_var("DRCOM_NO_SPAWN", "1");
    }
    let env = Environment {
        os: Os::Windows,
        color_scheme: ColorScheme::Dark,
        ..Environment::default()
    };
    let mut app = Headless::start(EngineConfig {
        viewport: Size::new(Points(1120.0), Points(780.0)),
        environment: env,
        ..EngineConfig::new(Root::of::<nsh_app_ui_nsh::App>())
    })
    .expect("Headless::start failed");
    app.first_render().expect("first_render failed");
    app
}

fn clear_env() {
    unsafe {
        std::env::remove_var("DRCOM_DATA_DIR");
        std::env::remove_var("DRCOM_API_PORT");
        std::env::remove_var("DRCOM_NO_SPAWN");
    }
}

#[test]
fn e2e_tabs_and_login_logout_reconnect_with_mock_daemon() -> Result<(), String> {
    let _guard = env_lock().lock().unwrap();
    let dir = make_temp_dir("login_flow");
    seed_config(&dir, true);
    let mock = MockDaemon::start(&dir);

    let mut app = start_headless_app(&dir, mock.port);

    // Header & Dashboard visible
    app.wait_for("DrCOM · JLU")?;
    app.wait_for("role:tab[状态]")?;
    app.wait_for("role:tab[日志]")?;
    app.wait_for("role:tab[账号]")?;
    app.wait_for("role:tab[设置]")?;
    app.wait_for("role:tab[关于]")?;
    app.wait_for("role:button[登录]")?;
    app.wait_for("今日在线")?;
    app.wait_for("本次流量")?;

    // 1. Login against mock drcomd
    app.press("role:button[登录]")?;
    app.wait_for_within("10.100.61.88", Duration::from_secs(6))?;
    assert!(
        mock.state.login_calls.load(Ordering::SeqCst) >= 1,
        "expected POST /login to mock drcomd"
    );
    assert!(app.shows("在线"));
    assert!(app.shows("00:00:42"));

    // 2. Reconnect updates IP via mock drcomd
    app.press("role:button[重新连接]")?;
    app.wait_for_within("10.100.61.99", Duration::from_secs(6))?;
    assert!(
        mock.state.reconnect_calls.load(Ordering::SeqCst) >= 1,
        "expected POST /reconnect to mock drcomd"
    );

    // 3. Logout transitions back to stopped
    app.press("role:button[注销]")?;
    app.wait_for_within("已停止", Duration::from_secs(4))?;
    app.wait_until(
        "POST /logout called",
        Duration::from_secs(4),
        |_| mock.state.logout_calls.load(Ordering::SeqCst) >= 1,
    )?;

    // 4. Switch through all 5 tabs and verify key content
    app.press("role:tab[日志]")?;
    app.wait_for("role:button[暂停刷新]")?;
    app.wait_for("账号在写入日志前已脱敏（形如 20****26）；密码从不写入日志。")?;

    app.press("role:tab[账号]")?;
    app.wait_for("账号与网卡")?;
    app.wait_for("账号列表（1）")?;

    app.press("role:tab[设置]")?;
    app.wait_for("重连与节流")?;
    app.wait_for("启动与窗口")?;
    app.wait_for("界面与无障碍")?;
    app.wait_for("协议参数（高级）")?;

    app.press("role:tab[关于]")?;
    app.wait_for("运行环境")?;
    app.wait_for("实现说明")?;
    app.wait_for("遇到问题")?;

    drop(app);
    drop(mock);
    clear_env();
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn e2e_logs_pause_virtualized_list_and_protocol_hex() -> Result<(), String> {
    let _guard = env_lock().lock().unwrap();
    let dir = make_temp_dir("logs_flow");
    seed_config(&dir, true);
    let mock = MockDaemon::start(&dir);

    let mut app = start_headless_app(&dir, mock.port);
    app.press("role:tab[日志]")?;
    app.wait_for("role:button[暂停刷新]")?;

    // Wait for daemon-forwarded log lines to render inside the virtualized list
    app.wait_for_within("text:/boot mock drcomd ready/", Duration::from_secs(5))?;

    // Pause log refresh, inject new log line from mock daemon, verify pending count increments
    app.press("role:button[暂停刷新]")?;
    app.wait_for("text:/^继续/")?;
    mock.state.push_log("paused-event-sentinel-9988");
    // Wait long enough for the 1s daemon poller + 250ms UI loop to buffer the line while paused
    app.wait(Duration::from_millis(2200))?;
    app.wait_for_within("text:/继续（\\+[2-9]/", Duration::from_secs(6))?;
    assert!(
        !app.shows("core: paused-event-sentinel-9988"),
        "log line should not appear while paused"
    );

    // Resume log refresh and verify buffered line flushes into virtualized list
    app.press("text:/^继续/")?;
    app.wait_for_within("text:/paused-event-sentinel-9988/", Duration::from_secs(6))?;

    // Toggle protocol_hex switch and verify POST /reload is sent to mock drcomd
    app.press("协议转储：开")?;
    app.wait_for("协议转储：关")?;
    app.wait_until(
        "POST /reload called",
        Duration::from_secs(4),
        |_| mock.state.reload_calls.load(Ordering::SeqCst) >= 1,
    )?;

    drop(app);
    drop(mock);
    clear_env();
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn e2e_account_crud_and_validation() -> Result<(), String> {
    let _guard = env_lock().lock().unwrap();
    let dir = make_temp_dir("account_flow");
    seed_config(&dir, true);
    let mock = MockDaemon::start(&dir);

    let mut app = start_headless_app(&dir, mock.port);
    app.press("role:tab[账号]")?;
    app.wait_for("账号列表（1）")?;

    // Blocking deletion of the only remaining account
    app.press("role:button[删除]")?;
    app.wait_for("至少保留一个账号")?;

    // Add a second account
    app.press("role:button[新增账号]")?;
    app.wait_for("账号列表（2）")?;

    // Validation error: saving empty account
    app.press("role:button[保存]")?;
    app.wait_for("账号不能为空")?;

    // Validation error: invalid MAC format
    app.type_text("label:学号 / 账号", "2024001122")?;
    app.type_text("label:网卡 MAC", "NOT-A-MAC")?;
    app.press("role:button[保存]")?;
    app.wait_for("text:/MAC/")?;

    // Valid edit + save
    app.clear("label:网卡 MAC")?;
    app.type_text("label:网卡 MAC", "11:22:33:44:55:66")?;
    app.clear("label:备注名（可选）")?;
    app.type_text("label:备注名（可选）", "实验室无线")?;
    app.type_text("label:密码", "LabSecret99")?;
    app.press("role:button[保存]")?;
    app.wait_for("实验室无线")?;
    app.wait_for("11:22:33:44:55:66")?;

    // Switch back to primary account
    app.press("role:button[切换] >> nth=0")?;
    app.wait_for("已切换到 宿舍有线")?;

    // Dismiss toast (verifies toast close button) so bottom-right row button is uncovered
    app.press("label:关闭提示")?;
    app.wait_for_gone("已切换到 宿舍有线", Duration::from_secs(3))?;

    // Delete the second account -> count returns to 1
    app.press("role:button[删除] >> nth=1")?;
    app.wait_for("账号列表（1）")?;

    drop(app);
    drop(mock);
    clear_env();
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn e2e_settings_toggles_close_action_and_accessibility() -> Result<(), String> {
    let _guard = env_lock().lock().unwrap();
    let dir = make_temp_dir("settings_flow");
    seed_config(&dir, true);
    let mock = MockDaemon::start(&dir);

    let mut app = start_headless_app(&dir, mock.port);
    app.press("role:tab[设置]")?;
    app.wait_for("点击窗口右上角关闭按钮时：")?;

    // 3-way close action segmented control
    app.press("role:button[最小化到托盘]")?;
    app.wait_for("关闭窗口时：最小化到托盘")?;

    app.press("role:button[直接退出]")?;
    app.wait_for("关闭即退出程序，认证会中断。")?;

    app.press("role:button[每次询问]")?;
    app.wait_for("每次点关闭都会询问，并可选「记住我的选择」。")?;

    // Live High-Contrast toggle
    app.press("label:高对比度模式（关闭发光、加亮文字）")?;
    app.wait_for("界面设置已应用")?;

    // Live Reduce-Motion toggle disables scanline animation switch
    app.press("label:减少动态效果（关闭扫描线扫过动画）")?;
    app.wait_for("界面设置已应用")?;
    assert!(
        !app.screen()
            .enabled("label:扫描线扫过动画（默认关，开了会更耗电）")
            .unwrap_or(true),
        "scanline animation switch must be disabled when reduce_motion is enabled"
    );

    // Persisted into config.json cleanly
    let saved = fs::read_to_string(dir.join("config.json")).expect("read config.json");
    let parsed: serde_json::Value = serde_json::from_str(&saved).expect("valid json");
    assert_eq!(parsed["ui"]["high_contrast"], true);
    assert_eq!(parsed["ui"]["reduce_motion"], true);
    assert_eq!(parsed["ui"]["close_action"], "ask");

    drop(app);
    drop(mock);
    clear_env();
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn e2e_about_selfcheck_and_troubleshooting_markdown_modal() -> Result<(), String> {
    let _guard = env_lock().lock().unwrap();
    let dir = make_temp_dir("about_flow");
    seed_config(&dir, true);
    let mock = MockDaemon::start(&dir);

    let mut app = start_headless_app(&dir, mock.port);
    app.press("role:tab[关于]")?;
    app.wait_for("AGPL-3.0（源码公开，网络服务同样受约束）")?;

    // 1. Troubleshooting guide Markdown modal
    app.press("role:button[排障指南]")?;
    app.wait_for_within("常见故障排障指南", Duration::from_secs(4))?;
    app.press("role:button[知道了]")?;
    app.wait_for_gone("常见故障排障指南", Duration::from_secs(3))?;

    // 2. Async self-check modal
    app.press("role:button[常见错误检测]")?;
    app.wait_for_within("role:button[知道了]", Duration::from_secs(15))?;
    assert!(
        app.shows("账号与凭据") || app.shows("常见错误检测"),
        "expected self-check report modal content"
    );
    app.press("role:button[知道了]")?;
    app.wait_for_gone("role:button[知道了]", Duration::from_secs(3))?;

    drop(app);
    drop(mock);
    clear_env();
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn v3_release_asset_matching_works_for_portable_and_installer() {
    use nsh_app_ui_nsh::backend::updater::{ReleaseAsset, select_asset};

    let assets = vec![
        ReleaseAsset {
            name: "SHA256SUMS.txt".to_owned(),
            url: "https://example.invalid/SHA256SUMS.txt".to_owned(),
            size: 256,
            sha256: String::new(),
        },
        ReleaseAsset {
            name: "JLU-DrCOM-NG-3.0.0-windows-x64.zip".to_owned(),
            url: "https://example.invalid/JLU-DrCOM-NG-3.0.0-windows-x64.zip".to_owned(),
            size: 13_437_470,
            sha256: String::new(),
        },
        ReleaseAsset {
            name: "JLU-DrCOM-NG-3.0.0-windows-x64-setup.exe".to_owned(),
            url: "https://example.invalid/JLU-DrCOM-NG-3.0.0-windows-x64-setup.exe".to_owned(),
            size: 11_385_003,
            sha256: String::new(),
        },
    ];

    let portable = select_asset(&assets, "windows_portable", "x86_64").expect("portable asset");
    assert_eq!(portable.name, "JLU-DrCOM-NG-3.0.0-windows-x64.zip");

    let installer = select_asset(&assets, "windows_installer", "x86_64").expect("installer asset");
    assert_eq!(installer.name, "JLU-DrCOM-NG-3.0.0-windows-x64-setup.exe");
}

#[test]
fn e2e_default_auto_login_enabled_and_settings_switch_syncs_account() -> Result<(), String> {
    let _guard = env_lock().lock().unwrap();
    let dir = make_temp_dir("default_autologin");
    let mock = MockDaemon::start(&dir);

    // Fresh empty directory (no pre-seeded config.json): defaults must enable auto-login
    let mut app = start_headless_app(&dir, mock.port);
    app.press("role:tab[设置]")?;
    app.wait_for("label:启动后自动登录")?;

    // Toggle 启动后自动登录 OFF (from default true -> false)
    app.press("label:启动后自动登录")?;
    app.wait_for("界面设置已应用")?;

    let saved = fs::read_to_string(dir.join("config.json")).expect("config.json saved");
    let parsed: serde_json::Value = serde_json::from_str(&saved).expect("valid json");
    assert_eq!(parsed["ui"]["auto_login_on_launch"], false);
    assert_eq!(parsed["accounts"][0]["auto_login"], false);

    // Toggle back ON -> syncs both ui.auto_login_on_launch and active account.auto_login
    app.press("label:启动后自动登录")?;
    app.wait(Duration::from_millis(200))?;
    let saved2 = fs::read_to_string(dir.join("config.json")).expect("config.json saved 2");
    let parsed2: serde_json::Value = serde_json::from_str(&saved2).expect("valid json 2");
    assert_eq!(parsed2["ui"]["auto_login_on_launch"], true);
    assert_eq!(parsed2["accounts"][0]["auto_login"], true);

    drop(app);
    drop(mock);
    clear_env();
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
