//! Native core (`drcomd.exe`) HTTP API client and process manager.
//!
//! 100% compatible with `native/main.c` (`127.0.0.1:61441`):
//! - Loopback TCP HTTP/1.1 client with strict timeouts (zero TLS overhead).
//! - Attaches `X-DrCOM-Token` from `core-token.txt` on `POST` and `/logs`, retrying once on HTTP 403.
//! - Spawns `drcomd.exe --config ... --token-file ... --api-port 61441 --tray --gui <self_exe>`.
//! - Reads `core-shutdown.flag` to distinguish intentional exit (`tray_quit`/`api`/`signal`) from crash.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde_json::Value;

pub const DEFAULT_API_PORT: u16 = 61441;
pub const START_TIMEOUT: Duration = Duration::from_secs(6);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EngineState {
    #[default]
    Idle,
    Binding,
    Challenging,
    Authenticating,
    Online,
    RetryWait,
    Fatal,
    Stopped,
}

impl EngineState {
    pub fn from_api(s: &str) -> Self {
        match s {
            "idle" => Self::Idle,
            "binding" => Self::Binding,
            "challenging" => Self::Challenging,
            "authenticating" => Self::Authenticating,
            "online" => Self::Online,
            "retry_wait" => Self::RetryWait,
            "fatal" => Self::Fatal,
            "stopped" => Self::Stopped,
            _ => Self::Idle,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Binding => "binding",
            Self::Challenging => "challenging",
            Self::Authenticating => "authenticating",
            Self::Online => "online",
            Self::RetryWait => "retry_wait",
            Self::Fatal => "fatal",
            Self::Stopped => "stopped",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "待机",
            Self::Binding => "绑定端口",
            Self::Challenging => "获取挑战码",
            Self::Authenticating => "认证中",
            Self::Online => "在线",
            Self::RetryWait => "等待重试",
            Self::Fatal => "需处理",
            Self::Stopped => "已停止",
        }
    }

    pub fn is_online(self) -> bool {
        self == Self::Online
    }
}

#[derive(Debug, Clone, Default)]
pub struct DaemonStatus {
    pub pid: u32,
    pub state: EngineState,
    pub online: bool,
    pub ip: String,
    pub account: String,
    pub server: String,
    pub uptime_seconds: f64,
    pub session_id: u64,
    pub online_since: f64,
    pub traffic_if_index: u32,
    pub traffic_rx_base: u64,
    pub traffic_tx_base: u64,
    pub session_rx: u64,
    pub session_tx: u64,
    pub last_reason: String,
    pub consecutive_failures: u32,
    pub shutting_down: bool,
    pub shutdown_reason: String,
}

#[derive(Debug, Clone, Default)]
pub struct LogsResponse {
    pub next_seq: Option<u64>,
    pub lines: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ShutdownFlag {
    pub intentional: bool,
    pub pid: Option<u32>,
    pub timestamp: Option<f64>,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct DaemonEvent {
    pub kind: String,
    pub state: EngineState,
    pub message: String,
    pub detail: String,
    pub advice: String,
    pub ip: String,
    pub attached: bool,
    pub intentional: bool,
    pub exit_code: Option<i32>,
    pub status: Option<DaemonStatus>,
}

pub fn token_path_for(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("core-token.txt")
}

pub fn shutdown_flag_path_for(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("core-shutdown.flag")
}

pub fn read_core_token(config_path: &Path) -> String {
    fs::read_to_string(token_path_for(config_path))
        .map(|s| s.trim().to_owned())
        .unwrap_or_default()
}

pub fn read_shutdown_flag(
    config_path: &Path,
    expected_pid: Option<u32>,
    started_at_epoch: f64,
) -> Option<ShutdownFlag> {
    #[derive(Deserialize)]
    struct RawFlag {
        #[serde(default)]
        intentional: bool,
        pid: Option<u32>,
        timestamp: Option<f64>,
        #[serde(default)]
        reason: String,
    }
    let text = fs::read_to_string(shutdown_flag_path_for(config_path)).ok()?;
    let raw: RawFlag = serde_json::from_str(&text).ok()?;
    if !raw.intentional {
        return None;
    }
    if let (Some(exp), Some(got)) = (expected_pid, raw.pid)
        && exp != got
    {
        return None;
    }
    if let Some(ts) = raw.timestamp
        && ts < started_at_epoch - 2.0
    {
        return None;
    }
    Some(ShutdownFlag {
        intentional: raw.intentional,
        pid: raw.pid,
        timestamp: raw.timestamp,
        reason: raw.reason,
    })
}

pub fn daemon_candidates(exe_dir: Option<&Path>, cwd: Option<&Path>) -> Vec<PathBuf> {
    let exe_name = if cfg!(target_os = "windows") {
        "drcomd.exe"
    } else {
        "drcomd"
    };
    let mut candidates = Vec::new();
    if let Some(dir) = exe_dir {
        // 1) Portable / installed release layout
        candidates.push(dir.join(exe_name));
        // 2) Bundled NSH / PyInstaller layouts
        candidates.push(dir.join("assets").join(exe_name));
        candidates.push(dir.join("nsh").join("assets").join(exe_name));
        candidates.push(dir.join("nsh").join(exe_name));
        candidates.push(dir.join("_internal").join(exe_name));
        // 3) Ancestor dev paths (e.g. ui-nsh/target/release or ui-nsh/target/debug)
        candidates.push(dir.join("..").join("..").join("assets").join(exe_name));
        candidates.push(
            dir.join("..")
                .join("..")
                .join("..")
                .join("native")
                .join(exe_name),
        );
        candidates.push(
            dir.join("..")
                .join("..")
                .join("..")
                .join("ui-nsh")
                .join("assets")
                .join(exe_name),
        );
    }
    // 4) Working directory fallbacks
    if let Some(dir) = cwd {
        candidates.push(dir.join("assets").join(exe_name));
        candidates.push(dir.join("native").join(exe_name));
        candidates.push(dir.join("..").join("native").join(exe_name));
    }
    candidates
}

pub fn daemon_path_from(exe_dir: Option<&Path>, cwd: Option<&Path>) -> Option<PathBuf> {
    daemon_candidates(exe_dir, cwd)
        .into_iter()
        .find(|p| p.is_file())
}

pub fn daemon_path() -> Option<PathBuf> {
    let exe_path = std::env::current_exe().ok();
    let exe_dir = exe_path.as_deref().and_then(Path::parent);
    let cwd = std::env::current_dir().ok();
    daemon_path_from(exe_dir, cwd.as_deref())
}

/// Low-level loopback HTTP/1.1 call returning `(status_code, body_string)`.
fn http_call_once(
    port: u16,
    method: &str,
    path: &str,
    token: &str,
    timeout: Duration,
) -> Option<(u16, String)> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, timeout).ok()?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n");
    if !token.is_empty() {
        req.push_str(&format!("X-DrCOM-Token: {token}\r\n"));
    }
    if method == "POST" {
        req.push_str("Content-Length: 0\r\n");
    }
    req.push_str("Connection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).ok()?;

    let mut buf = Vec::with_capacity(4096);
    stream.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf).into_owned();
    let (head, body) = text.split_once("\r\n\r\n")?;
    let status_line = head.lines().next()?;
    let status_code: u16 = status_line.split_whitespace().nth(1)?.parse().ok()?;
    Some((status_code, body.to_owned()))
}

pub fn request_json(
    port: u16,
    method: &str,
    path: &str,
    timeout: Duration,
    config_path: Option<&Path>,
) -> Option<Value> {
    let need_token = method == "POST" || path.starts_with("/logs");
    let first_tok = if need_token {
        config_path.map(read_core_token).unwrap_or_default()
    } else {
        String::new()
    };
    let (code, body) = http_call_once(port, method, path, &first_tok, timeout)?;
    let body = if code == 403 && need_token {
        let fresh = config_path.map(read_core_token).unwrap_or_default();
        if !fresh.is_empty() && fresh != first_tok {
            let (code2, body2) = http_call_once(port, method, path, &fresh, timeout)?;
            if !(200..300).contains(&code2) {
                return None;
            }
            body2
        } else {
            return None;
        }
    } else if !(200..300).contains(&code) {
        return None;
    } else {
        body
    };
    if body.trim().is_empty() {
        return Some(Value::Object(Default::default()));
    }
    serde_json::from_str(&body).ok()
}

pub fn daemon_is_up(port: u16) -> bool {
    request_json(port, "GET", "/health", Duration::from_millis(600), None).is_some()
}

pub fn daemon_status(port: u16) -> Option<DaemonStatus> {
    let val = request_json(port, "GET", "/status", Duration::from_millis(600), None)?;
    Some(parse_status(&val))
}

pub fn parse_status(val: &Value) -> DaemonStatus {
    let state_str = val.get("state").and_then(Value::as_str).unwrap_or("idle");
    DaemonStatus {
        pid: val.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32,
        state: EngineState::from_api(state_str),
        online: val.get("online").and_then(Value::as_bool).unwrap_or(false),
        ip: val.get("ip").and_then(Value::as_str).unwrap_or("").to_owned(),
        account: val.get("account").and_then(Value::as_str).unwrap_or("").to_owned(),
        server: val.get("server").and_then(Value::as_str).unwrap_or("").to_owned(),
        uptime_seconds: val.get("uptime_seconds").and_then(Value::as_f64).unwrap_or(0.0),
        session_id: val.get("session_id").and_then(Value::as_u64).unwrap_or(0),
        online_since: val.get("online_since").and_then(Value::as_f64).unwrap_or(0.0),
        traffic_if_index: val.get("traffic_if_index").and_then(Value::as_u64).unwrap_or(0) as u32,
        traffic_rx_base: val.get("traffic_rx_base").and_then(Value::as_u64).unwrap_or(0),
        traffic_tx_base: val.get("traffic_tx_base").and_then(Value::as_u64).unwrap_or(0),
        session_rx: val.get("session_rx").and_then(Value::as_u64).unwrap_or(0),
        session_tx: val.get("session_tx").and_then(Value::as_u64).unwrap_or(0),
        last_reason: val
            .get("last_reason")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        consecutive_failures: val
            .get("consecutive_failures")
            .and_then(Value::as_u64)
            .unwrap_or(0) as u32,
        shutting_down: val
            .get("shutting_down")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        shutdown_reason: val
            .get("shutdown_reason")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
    }
}

pub fn fetch_logs(port: u16, since: u64, config_path: &Path) -> Option<LogsResponse> {
    let query = if since > 0 {
        format!("/logs?since={since}")
    } else {
        "/logs".to_owned()
    };
    let val = request_json(
        port,
        "GET",
        &query,
        Duration::from_millis(1200),
        Some(config_path),
    )?;
    let next_seq = val.get("next_seq").and_then(Value::as_u64);
    let lines = val
        .get("lines")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    Some(LogsResponse { next_seq, lines })
}

pub fn post_login(port: u16, config_path: &Path) -> bool {
    request_json(
        port,
        "POST",
        "/login",
        Duration::from_millis(2000),
        Some(config_path),
    )
    .and_then(|v| v.get("ok").and_then(Value::as_bool))
    .unwrap_or(false)
}

pub fn post_logout(port: u16, config_path: &Path) -> bool {
    request_json(
        port,
        "POST",
        "/logout",
        Duration::from_secs(6),
        Some(config_path),
    )
    .and_then(|v| v.get("ok").and_then(Value::as_bool))
    .unwrap_or(false)
}

pub fn post_reconnect(port: u16, config_path: &Path) -> bool {
    request_json(
        port,
        "POST",
        "/reconnect",
        Duration::from_secs(6),
        Some(config_path),
    )
    .and_then(|v| v.get("ok").and_then(Value::as_bool))
    .unwrap_or(false)
}

pub fn post_reload(port: u16, config_path: &Path) -> bool {
    request_json(
        port,
        "POST",
        "/reload",
        Duration::from_secs(2),
        Some(config_path),
    )
    .and_then(|v| v.get("ok").and_then(Value::as_bool))
    .unwrap_or(false)
}

pub fn post_shutdown(port: u16, config_path: &Path) -> bool {
    request_json(
        port,
        "POST",
        "/shutdown",
        Duration::from_secs(2),
        Some(config_path),
    )
    .and_then(|v| v.get("ok").and_then(Value::as_bool))
    .unwrap_or(false)
}

/// Request `drcomd` to shut down and wait up to `timeout` for its HTTP port to stop answering.
pub fn shutdown_and_wait(port: u16, config_path: &Path, timeout: Duration) -> bool {
    if !daemon_is_up(port) {
        return true;
    }
    let _ = post_shutdown(port, config_path);
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !daemon_is_up(port) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    !daemon_is_up(port)
}

/// Build the command-line argument list passed to `drcomd.exe`.
pub fn build_daemon_args(
    config_path: &Path,
    api_port: u16,
    enable_tray: bool,
    gui_exe: Option<&Path>,
    start_idle: bool,
) -> Vec<String> {
    let tok_path = token_path_for(config_path);
    let mut args = vec![
        "--config".to_owned(),
        config_path.to_string_lossy().into_owned(),
        "--token-file".to_owned(),
        tok_path.to_string_lossy().into_owned(),
        "--api-port".to_owned(),
        api_port.to_string(),
    ];
    if cfg!(target_os = "windows") && enable_tray {
        args.push("--tray".to_owned());
        if let Some(gui) = gui_exe {
            args.push("--gui".to_owned());
            args.push(gui.to_string_lossy().into_owned());
        }
    }
    if start_idle {
        args.push("--idle".to_owned());
    }
    args
}

/// Spawn `drcomd.exe` detached with stdout/stderr redirected to `logs/drcomd-core.log`.
pub fn spawn_daemon(
    config_path: &Path,
    api_port: u16,
    enable_tray: bool,
) -> Result<Child, String> {
    spawn_daemon_with_mode(config_path, api_port, enable_tray, false)
}

/// Spawn `drcomd.exe` detached, optionally in `--idle` mode (API + tray without auto-login).
pub fn spawn_daemon_with_mode(
    config_path: &Path,
    api_port: u16,
    enable_tray: bool,
    start_idle: bool,
) -> Result<Child, String> {
    let exe = daemon_path().ok_or_else(|| "找不到原生核心 drcomd.exe".to_owned())?;
    let self_exe = std::env::current_exe().ok();
    let args = build_daemon_args(config_path, api_port, enable_tray, self_exe.as_deref(), start_idle);
    let mut cmd = Command::new(&exe);
    cmd.args(&args);

    if let Some(data_dir) = config_path.parent() {
        let log_dir = data_dir.join("logs");
        let _ = fs::create_dir_all(&log_dir);
        let core_log = log_dir.join("drcomd-core.log");
        if let Ok(meta) = fs::metadata(&core_log)
            && meta.len() > 2 * 1024 * 1024
        {
            let _ = fs::rename(&core_log, log_dir.join("drcomd-core.log.1"));
        }
        if let Ok(file) = OpenOptions::new().create(true).append(true).open(&core_log)
            && let Ok(err_file) = file.try_clone()
        {
            cmd.stdout(Stdio::from(file)).stderr(Stdio::from(err_file));
        } else {
            cmd.stdout(Stdio::null()).stderr(Stdio::null());
        }
    } else {
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
    }
    cmd.stdin(Stdio::null());

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("启动 drcomd 失败：{e}"))?;

    let deadline = Instant::now() + START_TIMEOUT;
    while Instant::now() < deadline {
        if daemon_is_up(api_port) {
            return Ok(child);
        }
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!("drcomd 启动后立即退出（退出码 {:?}）", status.code()));
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    Err(format!("drcomd 在 {} 秒内没有响应", START_TIMEOUT.as_secs()))
}

pub fn now_epoch_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn reason_text(reason: &str) -> &'static str {
    match reason {
        "user_logout" => "你点了注销",
        "bind_failed" => "UDP 端口绑定失败",
        "challenge_failed" => "没有拿到挑战码",
        "login_failed" => "服务器拒绝了登录",
        "timeout" => "等待服务器回应超时",
        "keepalive_failed" => "保活失败，会话已断开",
        "stopped" => "已经停止",
        _ => "",
    }
}

pub fn reason_advice(reason: &str) -> &'static str {
    match reason {
        "bind_failed" => "端口被别的程序占了，或者落在 Windows/系统的保留区间：点「端口诊断」看是谁占用，关掉它，或在设置里换一个绑定端口。",
        "challenge_failed" => "服务器没回应：确认连着校园网、没有 TUN/VPN 代理抢路由，再试一次。",
        "login_failed" => "核对账号密码；仍不行就把日志里的错误码发出来（0x03 密码错 / 0x0B MAC 不符 / 0x07 IP 不符 / 0x17 需要 DHCP）。",
        "timeout" => "校园网这边丢包严重或被劫持：换有线/无线再试，先关掉代理软件。",
        "keepalive_failed" => "会话已经掉了：点「重新连接」。",
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    fn spawn_mock_drcomd(token: &'static str) -> (u16, Arc<AtomicBool>, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        listener.set_nonblocking(true).unwrap();

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut s, _)) => {
                        let mut buf = [0u8; 2048];
                        let n = s.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let first = req.lines().next().unwrap_or("");
                        let has_tok = req
                            .lines()
                            .any(|l| l.to_ascii_lowercase().starts_with("x-drcom-token:") && l.contains(token));
                        let (status, body) = if first.starts_with("GET /health ") {
                            ("200 OK", r#"{"online":true,"state":"online","shutting_down":false}"#)
                        } else if first.starts_with("GET /status ") {
                            (
                                "200 OK",
                                r#"{"pid":4242,"state":"online","online":true,"ip":"10.67.1.2","account":"20****26","server":"10.100.61.3","uptime_seconds":12.5,"session_id":9,"online_since":1700000000,"traffic_if_index":3,"traffic_rx_base":100,"traffic_tx_base":50,"session_rx":400,"session_tx":200,"last_reason":"","consecutive_failures":0,"shutting_down":false,"shutdown_reason":""}"#,
                            )
                        } else if first.starts_with("GET /logs") {
                            if has_tok {
                                ("200 OK", r#"{"next_seq":3,"lines":["packet -> challenge len=20","info online"]}"#)
                            } else {
                                ("403 Forbidden", r#"{"error":"bad token"}"#)
                            }
                        } else if first.starts_with("POST /login ")
                            || first.starts_with("POST /reconnect ")
                            || first.starts_with("POST /logout ")
                            || first.starts_with("POST /reload ")
                            || first.starts_with("POST /shutdown ")
                        {
                            if has_tok {
                                ("200 OK", r#"{"ok":true}"#)
                            } else {
                                ("403 Forbidden", r#"{"error":"bad token"}"#)
                            }
                        } else {
                            ("404 Not Found", r#"{"error":"not found"}"#)
                        };
                        let resp = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = s.write_all(resp.as_bytes());
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        (port, stop, handle)
    }

    #[test]
    fn mock_drcomd_api_roundtrip_and_token_auth() {
        let dir = std::env::temp_dir().join(format!("drcom_daemon_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let cfg_path = dir.join("config.json");
        fs::write(token_path_for(&cfg_path), "secret-tok-123\n").unwrap();

        let (port, stop, handle) = spawn_mock_drcomd("secret-tok-123");
        assert!(daemon_is_up(port));
        let st = daemon_status(port).expect("status ok");
        assert!(st.online);
        assert_eq!(st.state, EngineState::Online);
        assert_eq!(st.ip, "10.67.1.2");
        assert_eq!(st.session_id, 9);
        assert_eq!(st.session_rx, 400);

        let logs = fetch_logs(port, 0, &cfg_path).expect("logs ok");
        assert_eq!(logs.next_seq, Some(3));
        assert_eq!(logs.lines.len(), 2);

        assert!(post_login(port, &cfg_path));
        assert!(post_reconnect(port, &cfg_path));
        assert!(post_reload(port, &cfg_path));
        assert!(post_logout(port, &cfg_path));
        assert!(post_shutdown(port, &cfg_path));

        // Wrong token fails with 403 -> None
        fs::write(token_path_for(&cfg_path), "wrong-tok\n").unwrap();
        assert!(fetch_logs(port, 0, &cfg_path).is_none());

        stop.store(true, Ordering::Relaxed);
        let _ = handle.join();
        assert!(shutdown_and_wait(port, &cfg_path, Duration::from_millis(500)));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn shutdown_flag_distinguishes_intentional_exit() {
        let dir = std::env::temp_dir().join(format!("drcom_flag_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let cfg_path = dir.join("config.json");
        let now = now_epoch_secs();
        fs::write(
            shutdown_flag_path_for(&cfg_path),
            format!(r#"{{"intentional":true,"pid":1234,"timestamp":{now},"reason":"tray_quit"}}"#),
        )
        .unwrap();

        assert!(read_shutdown_flag(&cfg_path, Some(9999), now - 5.0).is_none());
        let flag = read_shutdown_flag(&cfg_path, Some(1234), now - 5.0).expect("matches");
        assert!(flag.intentional);
        assert_eq!(flag.reason, "tray_quit");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn daemon_path_finds_portable_and_dev_layouts() {
        let exe_name = if cfg!(target_os = "windows") {
            "drcomd.exe"
        } else {
            "drcomd"
        };
        let root = std::env::temp_dir().join(format!("drcom_dpath_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);

        // 1) Portable layout: <exe_dir>/drcomd.exe
        let portable_dir = root.join("portable");
        fs::create_dir_all(&portable_dir).unwrap();
        let portable_bin = portable_dir.join(exe_name);
        fs::write(&portable_bin, b"stub").unwrap();
        assert_eq!(
            daemon_path_from(Some(&portable_dir), None),
            Some(portable_bin.clone())
        );

        // 2) Bundled nsh/assets layout
        let nsh_dir = root.join("bundled");
        let nsh_bin = nsh_dir.join("nsh").join("assets").join(exe_name);
        fs::create_dir_all(nsh_bin.parent().unwrap()).unwrap();
        fs::write(&nsh_bin, b"stub").unwrap();
        assert_eq!(daemon_path_from(Some(&nsh_dir), None), Some(nsh_bin));

        // 3) Dev ancestor layout: repo/ui-nsh/target/release -> repo/ui-nsh/assets/drcomd.exe
        let dev_exe_dir = root.join("repo").join("ui-nsh").join("target").join("release");
        let dev_asset = root.join("repo").join("ui-nsh").join("assets").join(exe_name);
        fs::create_dir_all(&dev_exe_dir).unwrap();
        fs::create_dir_all(dev_asset.parent().unwrap()).unwrap();
        fs::write(&dev_asset, b"stub").unwrap();
        let found = daemon_path_from(Some(&dev_exe_dir), None).expect("should find ancestor asset");
        assert_eq!(
            fs::canonicalize(found).unwrap(),
            fs::canonicalize(&dev_asset).unwrap()
        );

        // 4) Dev ancestor fallback: repo/native/drcomd.exe
        let _ = fs::remove_file(&dev_asset);
        let dev_native = root.join("repo").join("native").join(exe_name);
        fs::create_dir_all(dev_native.parent().unwrap()).unwrap();
        fs::write(&dev_native, b"stub").unwrap();
        let found2 =
            daemon_path_from(Some(&dev_exe_dir), None).expect("should find ancestor native");
        assert_eq!(
            fs::canonicalize(found2).unwrap(),
            fs::canonicalize(&dev_native).unwrap()
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn build_daemon_args_handles_idle_and_tray_flags() {
        let cfg = Path::new(r"C:\data\config.json");
        let gui = Path::new(r"C:\app\JLU-DrCOM-NG.exe");
        let idle_args = build_daemon_args(cfg, 61455, true, Some(gui), true);
        assert!(idle_args.windows(2).any(|w| w == ["--config", r"C:\data\config.json"]));
        assert!(idle_args.windows(2).any(|w| w == ["--api-port", "61455"]));
        assert!(idle_args.contains(&"--idle".to_owned()));
        if cfg!(target_os = "windows") {
            assert!(idle_args.contains(&"--tray".to_owned()));
            assert!(idle_args.windows(2).any(|w| w == ["--gui", r"C:\app\JLU-DrCOM-NG.exe"]));
        }

        let login_args = build_daemon_args(cfg, 61441, true, Some(gui), false);
        assert!(!login_args.contains(&"--idle".to_owned()));
    }
}
