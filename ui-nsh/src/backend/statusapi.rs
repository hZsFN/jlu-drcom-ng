//! Optional loopback HTTP status API and atomic `status.json` writer.
//!
//! Endpoints:
//! - `GET  /status`, `GET /`   full JSON status snapshot
//! - `GET  /health`            compact `{"online": bool, "state": "..."}`
//! - `GET  /metrics`           Prometheus text exposition format
//! - `GET  /stats`             session/daily/weekly stats JSON
//! - `GET  /logs`              recent log lines JSON
//! - `GET  /diag`              diagnostic summary JSON
//! - `POST /login /logout /reconnect /probe` (requires `X-DrCOM-Token`, loopback peer,
//!   loopback `Host`, and same-site `Origin`; `OPTIONS` returns `405` with no CORS headers).

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use base64::Engine as _;
use serde_json::{Value, json};

pub const DEFAULT_API_HOST: &str = "127.0.0.1";
pub const DEFAULT_API_PORT: u16 = 8848;
pub const MAX_BODY: usize = 4096;

const ROUTES: &[&str] = &[
    "/status",
    "/health",
    "/metrics",
    "/stats",
    "/logs",
    "/diag",
    "/login",
    "/logout",
    "/reconnect",
    "/probe",
];

pub fn api_token_path(data_dir: &Path) -> PathBuf {
    data_dir.join("api-token.txt")
}

/// Atomic writer for `status.json`.
pub struct StatusWriter {
    pub path: PathBuf,
    pub enabled: bool,
}

impl StatusWriter {
    pub fn new(path: impl Into<PathBuf>, enabled: bool) -> Self {
        Self {
            path: path.into(),
            enabled,
        }
    }

    pub fn write_json(&self, json_text: &str) {
        if !self.enabled {
            return;
        }
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let tmp = self.path.with_extension("tmp");
        if std::fs::write(&tmp, json_text.as_bytes()).is_ok() {
            let _ = std::fs::rename(&tmp, &self.path);
        }
    }

    pub fn write_value(&self, value: &Value) {
        if !self.enabled {
            return;
        }
        if let Ok(text) = serde_json::to_string_pretty(value) {
            self.write_json(&text);
        }
    }
}

/// Escape a Prometheus label value (`\`, `"`, `\n`).
pub fn prometheus_escape(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

/// Render a status JSON payload into Prometheus exposition format.
pub fn render_metrics(payload: &Value) -> String {
    let mut out = String::new();
    let emit = |buf: &mut String, name: &str, value: String, help: &str, labels: &str| {
        buf.push_str(&format!("# HELP {name} {help}\n# TYPE {name} gauge\n"));
        if labels.is_empty() {
            buf.push_str(&format!("{name} {value}\n"));
        } else {
            buf.push_str(&format!("{name}{{{labels}}} {value}\n"));
        }
    };

    let online = if payload.get("online").and_then(Value::as_bool).unwrap_or(false) {
        1
    } else {
        0
    };
    emit(
        &mut out,
        "drcom_online",
        online.to_string(),
        "1 when the campus network session is online",
        "",
    );
    emit(
        &mut out,
        "drcom_uptime_seconds",
        num_str(payload.get("uptime_seconds")),
        "Current session uptime",
        "",
    );
    emit(
        &mut out,
        "drcom_consecutive_failures",
        num_str(payload.get("consecutive_failures")),
        "Consecutive failures",
        "",
    );

    if let Some(stats) = payload.get("stats").and_then(Value::as_object) {
        for key in [
            "today_seconds",
            "today_drops",
            "today_sessions",
            "week_seconds",
            "total_seconds",
            "total_drops",
        ] {
            if let Some(v) = stats.get(key) {
                emit(
                    &mut out,
                    &format!("drcom_{key}"),
                    num_str(Some(v)),
                    &format!("DrCOM stat: {key}"),
                    "",
                );
            }
        }
    }

    if let Some(traffic) = payload.get("traffic").and_then(Value::as_object) {
        for key in ["rx_rate", "tx_rate", "session_rx", "session_tx"] {
            if let Some(v) = traffic.get(key) {
                emit(
                    &mut out,
                    &format!("drcom_traffic_{key}"),
                    num_str(Some(v)),
                    &format!("Traffic: {key}"),
                    "",
                );
            }
        }
    }

    if let Some(quality) = payload.get("quality").and_then(Value::as_array) {
        for item in quality {
            let target = prometheus_escape(item.get("target").and_then(Value::as_str).unwrap_or(""));
            let labels = format!("target=\"{target}\"");
            if let Some(rtt) = item.get("rtt_ms").filter(|v| !v.is_null()) {
                emit(&mut out, "drcom_probe_rtt_ms", num_str(Some(rtt)), "Probe RTT", &labels);
            }
            if let Some(loss) = item.get("loss_percent").filter(|v| !v.is_null()) {
                emit(
                    &mut out,
                    "drcom_probe_loss_percent",
                    num_str(Some(loss)),
                    "Probe loss",
                    &labels,
                );
            }
        }
    }
    out
}

fn num_str(v: Option<&Value>) -> String {
    match v {
        Some(Value::Number(n)) => n.to_string(),
        _ => "0".to_owned(),
    }
}

/// Reject DNS-rebinding: `Host` header must name this loopback machine (or be empty for HTTP/1.0).
pub fn host_is_loopback(host: &str) -> bool {
    let trimmed = host.trim();
    if trimmed.is_empty() {
        return true;
    }
    let bare = if let Some(rest) = trimmed.strip_prefix('[') {
        match rest.split_once(']') {
            Some((addr, _)) => format!("[{addr}]"),
            None => return false,
        }
    } else if let Some((addr, port)) = trimmed.rsplit_once(':') {
        if port.chars().all(|c| c.is_ascii_digit()) {
            addr.to_owned()
        } else {
            trimmed.to_owned()
        }
    } else {
        trimmed.to_owned()
    };
    matches!(
        bare.to_ascii_lowercase().as_str(),
        "127.0.0.1" | "localhost" | "::1" | "[::1]"
    )
}

/// Validate `Origin` header strictly by scheme (`http`/`https`), no userinfo, and loopback host.
pub fn origin_is_same_site(origin: &str) -> bool {
    let val = origin.trim();
    if val.is_empty() || val == "null" {
        return true;
    }
    let Some((scheme, rest)) = val.split_once("://") else {
        return false;
    };
    if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https") {
        return false;
    }
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    let host = if let Some(r) = authority.strip_prefix('[') {
        match r.split_once(']') {
            Some((h, _)) => h,
            None => return false,
        }
    } else {
        authority.split(':').next().unwrap_or("")
    };
    matches!(
        host.to_ascii_lowercase().as_str(),
        "127.0.0.1" | "localhost" | "::1"
    )
}

/// Constant-time byte comparison to prevent token timing side-channels.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Parse `Content-Length` safely and clamp to `MAX_BODY`.
pub fn parse_content_length(raw: Option<&str>) -> usize {
    let Some(s) = raw else {
        return 0;
    };
    match s.trim().parse::<usize>() {
        Ok(n) => n.min(MAX_BODY),
        Err(_) => 0,
    }
}

pub fn peer_is_loopback(ip: IpAddr) -> bool {
    ip.is_loopback()
}

pub fn generate_token() -> String {
    let mut bytes = [0_u8; 24];
    let _ = getrandom::getrandom(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// Host callbacks wired by `Store` / controller.
pub trait StatusApiProvider: Send + Sync + 'static {
    fn status_payload(&self) -> Value;
    fn logs_lines(&self) -> Vec<String>;
    fn diagnostics_payload(&self) -> Value;
    fn request_login(&self);
    fn request_logout(&self);
    fn request_reconnect(&self);
    fn probe_now(&self) -> Value;
}

/// Multi-threaded loopback HTTP status & control server.
pub struct StatusServer {
    host: String,
    port: u16,
    bound_port: u16,
    control_token: String,
    data_dir: PathBuf,
    provider: Arc<dyn StatusApiProvider>,
    stop_flag: Arc<AtomicBool>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl StatusServer {
    pub fn new(
        host: impl Into<String>,
        port: u16,
        data_dir: impl Into<PathBuf>,
        provider: Arc<dyn StatusApiProvider>,
    ) -> Self {
        Self {
            host: host.into(),
            port,
            bound_port: port,
            control_token: generate_token(),
            data_dir: data_dir.into(),
            provider,
            stop_flag: Arc::new(AtomicBool::new(false)),
            handle: Mutex::new(None),
        }
    }

    pub fn token(&self) -> &str {
        &self.control_token
    }

    pub fn bound_port(&self) -> u16 {
        self.bound_port
    }

    pub fn is_loopback(&self) -> bool {
        matches!(
            self.host.trim().to_ascii_lowercase().as_str(),
            "127.0.0.1" | "localhost" | "::1"
        )
    }

    pub fn is_running(&self) -> bool {
        self.handle.lock().map(|g| g.is_some()).unwrap_or(false)
    }

    pub fn start(&mut self) -> Result<String, String> {
        if self.is_running() {
            return Ok(format!(
                "已在运行：http://{}:{}/status",
                self.host, self.bound_port
            ));
        }

        let _ = std::fs::create_dir_all(&self.data_dir);
        let tok_path = api_token_path(&self.data_dir);
        let _ = std::fs::write(&tok_path, format!("{}\n", self.control_token));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tok_path, std::fs::Permissions::from_mode(0o600));
        }

        let listener = TcpListener::bind((self.host.as_str(), self.port))
            .map_err(|e| format!("无法监听 {}:{} —— {e}", self.host, self.port))?;
        let actual_port = listener
            .local_addr()
            .map(|a| a.port())
            .unwrap_or(self.port);
        let _ = listener.set_nonblocking(true);
        self.bound_port = actual_port;
        self.stop_flag.store(false, Ordering::SeqCst);

        let stop = Arc::clone(&self.stop_flag);
        let provider = Arc::clone(&self.provider);
        let token = self.control_token.clone();

        let jh = thread::Builder::new()
            .name("drcom-api".to_owned())
            .spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, addr)) => {
                            let p = Arc::clone(&provider);
                            let t = token.clone();
                            let _ = thread::Builder::new()
                                .name("drcom-api-req".to_owned())
                                .spawn(move || handle_connection(stream, addr.ip(), &p, &t));
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(50));
                        }
                        Err(_) => {
                            thread::sleep(Duration::from_millis(50));
                        }
                    }
                }
            })
            .map_err(|e| format!("启动状态接口线程失败：{e}"))?;

        if let Ok(mut g) = self.handle.lock() {
            *g = Some(jh);
        }
        Ok(format!(
            "状态接口已启动：http://{}:{actual_port}/status",
            self.host
        ))
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Ok(mut g) = self.handle.lock()
            && let Some(jh) = g.take()
        {
            let _ = jh.join();
        }
    }
}

impl Drop for StatusServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn handle_connection(
    mut stream: TcpStream,
    peer: IpAddr,
    provider: &Arc<dyn StatusApiProvider>,
    expected_token: &str,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });

    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return;
    }
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        return;
    }
    let method = parts[0].to_ascii_uppercase();
    let raw_path = parts[1];
    let route = raw_path
        .split('?')
        .next()
        .unwrap_or("/")
        .trim_end_matches('/');
    let route = if route.is_empty() { "/" } else { route };

    let mut headers = BTreeMap::new();
    for _ in 0..64 {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }

    let host = headers.get("host").map(String::as_str).unwrap_or("");
    let origin = headers.get("origin").map(String::as_str).unwrap_or("");
    let supplied_token = headers
        .get("x-drcom-token")
        .map(String::as_str)
        .unwrap_or("");

    match method.as_str() {
        "OPTIONS" => {
            // Never grant CORS headers so cross-origin preflight fails.
            let resp = "HTTP/1.1 405 Method Not Allowed\r\n\
Allow: GET, POST\r\n\
Content-Length: 0\r\n\
Connection: close\r\n\r\n";
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
            let _ = stream.shutdown(std::net::Shutdown::Write);
        }
        "GET" => {
            if !host_is_loopback(host) {
                send_json(&mut stream, 403, &json!({ "error": "bad Host header" }));
                return;
            }
            let payload = provider.status_payload();
            match route {
                "/" | "/status" => send_json(&mut stream, 200, &payload),
                "/health" => send_json(
                    &mut stream,
                    200,
                    &json!({
                        "online": payload.get("online").and_then(Value::as_bool).unwrap_or(false),
                        "state": payload.get("state").and_then(Value::as_str).unwrap_or("idle"),
                    }),
                ),
                "/metrics" => {
                    let body = render_metrics(&payload);
                    send_response(&mut stream, 200, "text/plain", body.as_bytes());
                }
                "/stats" => {
                    let stats = payload.get("stats").cloned().unwrap_or_else(|| json!({}));
                    send_json(&mut stream, 200, &stats);
                }
                "/logs" => {
                    let lines = provider.logs_lines();
                    send_json(&mut stream, 200, &json!({ "lines": lines }));
                }
                "/diag" => {
                    send_json(&mut stream, 200, &provider.diagnostics_payload());
                }
                _ => send_json(
                    &mut stream,
                    404,
                    &json!({ "error": "unknown route", "routes": ROUTES }),
                ),
            }
        }
        "POST" => {
            if !peer_is_loopback(peer) {
                send_json(
                    &mut stream,
                    403,
                    &json!({ "error": "control endpoints are localhost-only" }),
                );
                return;
            }
            if !host_is_loopback(host) {
                send_json(
                    &mut stream,
                    403,
                    &json!({ "error": "bad Host header", "hint": "use 127.0.0.1 or localhost" }),
                );
                return;
            }
            if !origin_is_same_site(origin) {
                send_json(
                    &mut stream,
                    403,
                    &json!({ "error": "cross-site requests are refused" }),
                );
                return;
            }
            if supplied_token.is_empty()
                || !constant_time_eq(supplied_token.as_bytes(), expected_token.as_bytes())
            {
                send_json(
                    &mut stream,
                    403,
                    &json!({
                        "error": "missing or bad X-DrCOM-Token",
                        "hint": "the token is in api-token.txt in the data directory"
                    }),
                );
                return;
            }
            let len = parse_content_length(headers.get("content-length").map(String::as_str));
            if len > 0 {
                let mut sink = vec![0_u8; len];
                let _ = reader.read(&mut sink);
            }
            match route {
                "/login" => {
                    provider.request_login();
                    send_json(&mut stream, 200, &json!({ "ok": true, "action": "login" }));
                }
                "/logout" => {
                    provider.request_logout();
                    send_json(&mut stream, 200, &json!({ "ok": true, "action": "logout" }));
                }
                "/reconnect" => {
                    provider.request_reconnect();
                    send_json(
                        &mut stream,
                        200,
                        &json!({ "ok": true, "action": "reconnect" }),
                    );
                }
                "/probe" => {
                    let results = provider.probe_now();
                    send_json(&mut stream, 200, &json!({ "ok": true, "results": results }));
                }
                _ => send_json(
                    &mut stream,
                    404,
                    &json!({ "error": "unknown route", "routes": ROUTES }),
                ),
            }
        }
        _ => {
            send_json(&mut stream, 405, &json!({ "error": "method not allowed" }));
        }
    }
}

fn send_json(stream: &mut TcpStream, status: u16, value: &Value) {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    send_response(stream, status, "application/json", &body);
}

fn send_response(stream: &mut TcpStream, status: u16, content_type: &str, body: &[u8]) {
    let reason = match status {
        200 => "OK",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Error",
    };
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\n\
Content-Type: {content_type}; charset=utf-8\r\n\
Content-Length: {}\r\n\
Cache-Control: no-store\r\n\
Connection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
    let _ = stream.shutdown(std::net::Shutdown::Write);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct MockProvider {
        logins: AtomicUsize,
    }

    impl StatusApiProvider for MockProvider {
        fn status_payload(&self) -> Value {
            json!({
                "app": "JLU-DrCOM-NG",
                "online": true,
                "state": "online",
                "uptime_seconds": 123.5,
                "consecutive_failures": 0,
                "stats": { "today_seconds": 3600, "today_drops": 1 },
                "traffic": { "rx_rate": 1024.0, "tx_rate": 256.0 },
                "quality": [{ "target": "http://www.baidu.com", "rtt_ms": 25.4, "loss_percent": 0.0 }],
            })
        }
        fn logs_lines(&self) -> Vec<String> {
            vec!["12:00:00 INFO ok".to_owned()]
        }
        fn diagnostics_payload(&self) -> Value {
            json!({ "ok": true })
        }
        fn request_login(&self) {
            self.logins.fetch_add(1, Ordering::SeqCst);
        }
        fn request_logout(&self) {}
        fn request_reconnect(&self) {}
        fn probe_now(&self) -> Value {
            json!([])
        }
    }

    #[test]
    fn csrf_host_origin_and_token_checks() {
        assert!(host_is_loopback("127.0.0.1:8848"));
        assert!(host_is_loopback("localhost:8848"));
        assert!(host_is_loopback("[::1]:8848"));
        assert!(host_is_loopback(""));
        assert!(!host_is_loopback("evil.example:8848"));

        assert!(origin_is_same_site(""));
        assert!(origin_is_same_site("null"));
        assert!(origin_is_same_site("http://127.0.0.1:8848"));
        assert!(origin_is_same_site("https://localhost"));
        assert!(!origin_is_same_site("https://evil.example"));
        assert!(!origin_is_same_site("http://127.0.0.1@evil.example"));
        assert!(!origin_is_same_site("ftp://127.0.0.1"));

        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secr3t"));
        assert!(!constant_time_eq(b"short", b"longer"));

        assert_eq!(parse_content_length(Some("abc")), 0);
        assert_eq!(parse_content_length(Some("999999")), MAX_BODY);
    }

    #[test]
    fn prometheus_metrics_escaping_and_output() {
        assert_eq!(prometheus_escape("a\"b\\c\nd"), "a\\\"b\\\\c\\nd");
        let payload = json!({
            "online": true,
            "uptime_seconds": 42,
            "consecutive_failures": 0,
            "stats": { "today_seconds": 100 },
            "traffic": { "rx_rate": 512 },
            "quality": [{ "target": "http://bad\"quote", "rtt_ms": 12.3, "loss_percent": 0.0 }],
        });
        let text = render_metrics(&payload);
        assert!(text.contains("drcom_online 1"));
        assert!(text.contains("drcom_uptime_seconds 42"));
        assert!(text.contains("drcom_today_seconds 100"));
        assert!(text.contains("drcom_traffic_rx_rate 512"));
        assert!(text.contains("target=\"http://bad\\\"quote\""));
    }

    #[test]
    fn status_server_loopback_integration() {
        let dir = std::env::temp_dir().join(format!("drcom-api-test-{}", std::process::id()));
        let provider = Arc::new(MockProvider {
            logins: AtomicUsize::new(0),
        });
        let mut srv = StatusServer::new("127.0.0.1", 0, &dir, provider.clone());
        srv.start().expect("server starts");
        let port = srv.bound_port();
        let token = srv.token().to_owned();

        let send_raw = |req: &str| -> String {
            let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
            s.write_all(req.as_bytes()).unwrap();
            let mut buf = String::new();
            s.read_to_string(&mut buf).unwrap();
            buf
        };

        let r_health = send_raw(&format!("GET /health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"));
        assert!(r_health.starts_with("HTTP/1.1 200"));
        assert!(r_health.contains("\"online\":true"));

        let r_bad_host = send_raw("GET /health HTTP/1.1\r\nHost: evil.example\r\n\r\n");
        assert!(r_bad_host.starts_with("HTTP/1.1 403"));

        let r_no_tok = send_raw(&format!("POST /login HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"));
        assert!(r_no_tok.starts_with("HTTP/1.1 403"));

        let r_bad_orig = send_raw(&format!(
            "POST /login HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://evil.example\r\nX-DrCOM-Token: {token}\r\n\r\n"
        ));
        assert!(r_bad_orig.starts_with("HTTP/1.1 403"));

        let r_ok = send_raw(&format!(
            "POST /login HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-DrCOM-Token: {token}\r\n\r\n"
        ));
        assert!(r_ok.starts_with("HTTP/1.1 200"));
        assert_eq!(provider.logins.load(Ordering::SeqCst), 1);

        let r_opt = send_raw(&format!("OPTIONS /login HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"));
        assert!(r_opt.starts_with("HTTP/1.1 405"));
        assert!(!r_opt.contains("Access-Control-Allow"));

        srv.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_writer_writes_atomically() {
        let dir = std::env::temp_dir().join(format!("drcom-writer-test-{}", std::process::id()));
        let path = dir.join("status.json");
        let w = StatusWriter::new(&path, true);
        w.write_value(&json!({ "online": true }));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"online\": true"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
