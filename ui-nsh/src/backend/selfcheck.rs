//! Complete offline/diagnostic self-check matching `drcom/selfcheck.py`.
//!
//! Two strict rules:
//! 1. Never requires elevation; inaccessible checks report `跳过`, NEVER `正常`.
//! 2. Never re-probes a port held by our own active session.

use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use crate::backend::autostart;
use crate::backend::binding;
use crate::backend::config::AppConfig;
use crate::backend::daemon;
use crate::backend::netiface;

pub const STATUS_OK: &str = "正常";
pub const STATUS_WARN: &str = "注意";
pub const STATUS_FAIL: &str = "异常";
pub const STATUS_SKIP: &str = "跳过";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckItem {
    pub key: String,
    pub title: String,
    pub status: String,
    pub detail: String,
    pub advice: String,
}

impl CheckItem {
    pub fn new(
        key: &str,
        title: &str,
        status: &str,
        detail: impl Into<String>,
        advice: impl Into<String>,
    ) -> Self {
        Self {
            key: key.to_owned(),
            title: title.to_owned(),
            status: status.to_owned(),
            detail: detail.into(),
            advice: advice.into(),
        }
    }

    pub fn to_line(&self) -> String {
        let head = format!("[{}] {}：{}", self.status, self.title, self.detail);
        if self.advice.is_empty() {
            head
        } else {
            format!("{head}\n          → {}", self.advice)
        }
    }
}

fn status_rank(status: &str) -> u8 {
    match status {
        STATUS_FAIL => 0,
        STATUS_WARN => 1,
        STATUS_SKIP => 2,
        STATUS_OK => 3,
        _ => 9,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SelfCheckReport {
    pub checks: Vec<CheckItem>,
    pub context: Vec<(String, String)>,
}

impl SelfCheckReport {
    pub fn add(&mut self, item: CheckItem) {
        self.checks.push(item);
    }

    pub fn of(&self, key: &str) -> Option<&CheckItem> {
        self.checks.iter().find(|c| c.key == key)
    }

    pub fn counts(&self) -> (usize, usize, usize, usize) {
        let (mut ok, mut warn, mut fail, mut skip) = (0, 0, 0, 0);
        for c in &self.checks {
            match c.status.as_str() {
                STATUS_OK => ok += 1,
                STATUS_WARN => warn += 1,
                STATUS_FAIL => fail += 1,
                STATUS_SKIP => skip += 1,
                _ => {}
            }
        }
        (ok, warn, fail, skip)
    }

    pub fn headline(&self) -> String {
        let (_ok, warn, fail, _skip) = self.counts();
        if fail > 0 {
            if warn > 0 {
                format!("发现 {fail} 项异常，另有 {warn} 项需要注意")
            } else {
                format!("发现 {fail} 项异常")
            }
        } else if warn > 0 {
            format!("没有发现异常，但有 {warn} 项需要注意")
        } else {
            "各项检查通过".to_owned()
        }
    }

    pub fn to_text(&self) -> String {
        let mut lines = vec![self.headline(), String::new()];
        for c in &self.checks {
            lines.push(c.to_line());
        }
        if !self.context.is_empty() {
            lines.push(String::new());
            for (k, v) in &self.context {
                lines.push(format!("{k}：{v}"));
            }
        }
        lines.join("\n")
    }
}

/// Returns `true` if the current process has Administrator / root privileges.
pub fn is_elevated() -> bool {
    #[cfg(target_os = "windows")]
    {
        #[link(name = "shell32")]
        unsafe extern "system" {
            fn IsUserAnAdmin() -> i32;
        }
        unsafe { IsUserAnAdmin() != 0 }
    }
    #[cfg(not(target_os = "windows"))]
    {
        unsafe extern "C" {
            fn geteuid() -> u32;
        }
        unsafe { geteuid() == 0 }
    }
}

fn run_hidden(program: &str, args: &[&str]) -> String {
    let mut cmd = Command::new(program);
    cmd.args(args);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    match cmd.output() {
        Ok(out) => binding::decode_console_output(&out.stdout),
        Err(_) => String::new(),
    }
}

/// Detect whether a default gateway belongs to `198.18.0.0/15` (typical TUN/VPN gateway).
pub fn looks_like_tunnel(next_hop: &str) -> bool {
    let parts: Vec<&str> = next_hop.trim().split('.').collect();
    if parts.len() != 4 {
        return false;
    }
    let Ok(p0) = parts[0].parse::<u8>() else {
        return false;
    };
    let Ok(p1) = parts[1].parse::<u8>() else {
        return false;
    };
    p0 == 198 && (18..=19).contains(&p1)
}

fn default_routes() -> Vec<(String, String, String)> {
    #[cfg(target_os = "windows")]
    {
        let out = run_hidden(
            "powershell",
            &[
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Get-NetRoute -DestinationPrefix '0.0.0.0/0' -ErrorAction SilentlyContinue | \
                 ForEach-Object { \"$($_.InterfaceIndex)`t$($_.NextHop)`t$($_.RouteMetric)\" }",
            ],
        );
        let mut routes = Vec::new();
        for line in out.lines() {
            let parts: Vec<&str> = line.split('\t').map(str::trim).collect();
            if parts.len() >= 3 && !parts[0].is_empty() && parts[0].chars().all(|c| c.is_ascii_digit())
            {
                routes.push((
                    parts[0].to_owned(),
                    parts[1].to_owned(),
                    parts[2].to_owned(),
                ));
            }
        }
        routes
    }
    #[cfg(not(target_os = "windows"))]
    {
        let mut routes = Vec::new();
        let out = run_hidden("ip", &["-4", "route", "show", "default"]);
        for line in out.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.first() != Some(&"default") {
                continue;
            }
            let mut gw = String::new();
            let mut dev = String::new();
            let mut metric = "0".to_owned();
            let mut i = 0;
            while i + 1 < parts.len() {
                match parts[i] {
                    "via" => gw = parts[i + 1].to_owned(),
                    "dev" => dev = parts[i + 1].to_owned(),
                    "metric" => metric = parts[i + 1].to_owned(),
                    _ => {}
                }
                i += 1;
            }
            if !dev.is_empty() || !gw.is_empty() {
                routes.push((
                    if dev.is_empty() { "?".to_owned() } else { dev },
                    if gw.is_empty() { "direct".to_owned() } else { gw },
                    metric,
                ));
            }
        }
        if !routes.is_empty() {
            return routes;
        }
        if let Ok(text) = std::fs::read_to_string("/proc/net/route") {
            for line in text.lines().skip(1) {
                let cols: Vec<&str> = line.split_whitespace().collect();
                if cols.len() >= 7
                    && cols[1] == "00000000"
                    && let Ok(gw_int) = u32::from_str_radix(cols[2], 16)
                {
                    let b = gw_int.to_le_bytes();
                    let gw = format!("{}.{}.{}.{}", b[0], b[1], b[2], b[3]);
                    routes.push((cols[0].to_owned(), gw, cols[6].to_owned()));
                }
            }
        }
        routes
    }
}

fn firewall_state() -> Vec<(String, String)> {
    #[cfg(target_os = "windows")]
    {
        let out = run_hidden(
            "powershell",
            &[
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Get-NetFirewallProfile -ErrorAction SilentlyContinue | \
                 ForEach-Object { \"$($_.Name)`t$($_.Enabled)\" }",
            ],
        );
        let mut state = Vec::new();
        for line in out.lines() {
            let parts: Vec<&str> = line.split('\t').map(str::trim).collect();
            if parts.len() < 2 || parts[0].is_empty() {
                continue;
            }
            let val = parts[1].to_ascii_lowercase();
            if val == "true" {
                state.push((parts[0].to_ascii_lowercase(), "ON".to_owned()));
            } else if val == "false" {
                state.push((parts[0].to_ascii_lowercase(), "OFF".to_owned()));
            }
        }
        state
    }
    #[cfg(not(target_os = "windows"))]
    {
        let mut state = Vec::new();
        let ufw = run_hidden("ufw", &["status"]);
        for line in ufw.lines() {
            let low = line.trim().to_ascii_lowercase();
            if low.starts_with("status:") {
                if low.contains("active") && !low.contains("inactive") {
                    state.push(("ufw".to_owned(), "ON".to_owned()));
                } else if low.contains("inactive") {
                    state.push(("ufw".to_owned(), "OFF".to_owned()));
                }
            }
        }
        if state.is_empty() {
            let fw = run_hidden("firewall-cmd", &["--state"])
                .trim()
                .to_ascii_lowercase();
            if fw == "running" {
                state.push(("firewalld".to_owned(), "ON".to_owned()));
            } else if !fw.is_empty() {
                state.push(("firewalld".to_owned(), "OFF".to_owned()));
            }
        }
        state
    }
}

fn core_api_reachable(port: u16) -> bool {
    let addr = format!("127.0.0.1:{port}");
    let Ok(mut addrs) = addr.to_socket_addrs() else {
        return false;
    };
    let Some(sock_addr) = addrs.next() else {
        return false;
    };
    TcpStream::connect_timeout(&sock_addr, Duration::from_millis(300)).is_ok()
}

/// Primary self-check entry point (signature matches `store.rs`).
pub fn run_self_check(cfg: &AppConfig, has_password: bool, online: bool) -> SelfCheckReport {
    run_self_check_full(
        cfg,
        has_password,
        online,
        Some(&crate::backend::config::default_data_dir()),
        None,
        61441,
        crate::backend::APP_VERSION,
    )
}

/// Detailed self-check with explicit paths, daemon API port, and app version.
pub fn run_self_check_full(
    cfg: &AppConfig,
    has_password: bool,
    online: bool,
    data_dir: Option<&Path>,
    log_file: Option<&Path>,
    daemon_api_port: u16,
    version: &str,
) -> SelfCheckReport {
    let mut report = SelfCheckReport::default();
    report.context.push(("版本".to_owned(), version.to_owned()));
    report.context.push((
        "认证服务器".to_owned(),
        format!("{}:{}", cfg.auth.server, cfg.auth.port),
    ));

    // 1. Privileges
    let elevated = is_elevated();
    report.context.push((
        "运行权限".to_owned(),
        if elevated {
            "管理员".to_owned()
        } else {
            "标准用户".to_owned()
        },
    ));
    report.add(CheckItem::new(
        "elevation",
        "运行权限",
        STATUS_OK,
        if elevated {
            "以管理员身份运行"
        } else {
            "以标准用户身份运行"
        },
        if elevated {
            ""
        } else {
            "标准用户下部分检查（防火墙状态）无法读取，会标为「跳过」；需要修改路由、防火墙或计划任务时，请右键以管理员身份运行。"
        },
    ));

    // 2. Account
    if let Some(acc) = cfg.active_account() {
        let mut problems = Vec::new();
        if acc.account.trim().is_empty() {
            problems.push("账号为空");
        }
        if !has_password && !acc.has_password() {
            problems.push("没有保存密码");
        }
        if acc.mac.trim().is_empty() {
            problems.push("没有填写 MAC 地址");
        } else if netiface::parse_mac(&acc.mac).is_err() {
            problems.push("MAC 地址格式无效");
        }
        let masked = acc.masked_account();
        if problems.is_empty() {
            report.add(CheckItem::new(
                "account",
                "账号配置",
                STATUS_OK,
                format!("{masked}，密码与 MAC 已保存"),
                "密码已加密存放，日志里不会出现明文。",
            ));
        } else {
            report.add(CheckItem::new(
                "account",
                "账号配置",
                STATUS_FAIL,
                format!("{masked}：{}", problems.join("、")),
                "在「账号」页补齐后重新登录；MAC 必须是本机网卡的物理地址。",
            ));
        }
    } else {
        report.add(CheckItem::new(
            "account",
            "账号配置",
            STATUS_FAIL,
            "还没有配置账号",
            "在「账号」页填写学号、密码与 MAC 地址。",
        ));
    }

    // 3. Bind port (never probe when session is active)
    let port = cfg.auth.bind_port;
    let bind_addr = if cfg.auth.bind_address.trim().is_empty() {
        "0.0.0.0"
    } else {
        cfg.auth.bind_address.trim()
    };
    if online {
        report.add(CheckItem::new(
            "bind",
            "绑定端口",
            STATUS_OK,
            format!("UDP {port} 由当前在线会话占用"),
            "已在运行，跳过探测以免抢走保活回包。",
        ));
    } else if let Some(code) = binding::probe_bind(port, bind_addr) {
        let diag = binding::diagnose_bind_error(port, code, bind_addr);
        let mut advice = diag.to_text();
        if !diag.free_alternatives.is_empty() {
            let list = diag
                .free_alternatives
                .iter()
                .map(|p| p.to_string())
                .collect::<Vec<_>>()
                .join("、");
            advice.push_str(&format!("\n附近可用端口：{list}"));
        }
        report.add(CheckItem::new(
            "bind",
            "绑定端口",
            STATUS_FAIL,
            format!("UDP {port} 绑定失败（错误码 {code}）"),
            advice,
        ));
    } else {
        report.add(CheckItem::new(
            "bind",
            "绑定端口",
            STATUS_OK,
            format!("UDP {port} 可用（地址 {bind_addr}）"),
            "",
        ));
    }

    // 4. Reserved / excluded port ranges
    let ranges = binding::read_excluded_port_ranges();
    if ranges.is_empty() {
        if !cfg!(target_os = "windows")
            && Path::new("/proc/sys/net/ipv4/ip_local_reserved_ports").exists()
        {
            report.add(CheckItem::new(
                "reserved",
                "系统保留端口",
                STATUS_OK,
                format!("未设置内核保留端口区间，{port} 可正常使用"),
                "",
            ));
        } else {
            report.add(CheckItem::new(
                "reserved",
                "系统保留端口",
                STATUS_SKIP,
                if cfg!(target_os = "windows") {
                    "读不到系统的保留端口区间（可能需管理员权限或系统未返回区间）"
                } else {
                    "读不到系统的保留端口区间"
                },
                if cfg!(target_os = "windows") {
                    "以管理员身份运行可补上这一项。"
                } else {
                    ""
                },
            ));
        }
    } else if let Some(&(lo, hi)) = ranges.iter().find(|&&(lo, hi)| lo <= port && port <= hi) {
        let hint = if cfg!(target_os = "windows") {
            format!(
                "{}\n（注意：不建议仅靠改绑定端口绕过，因为多数服务端只向 61440 回包。）",
                binding::windows_reserved_port_remediation(port)
            )
        } else {
            "检查 `/proc/sys/net/ipv4/ip_local_reserved_ports` 并用 `sysctl` 移除对应端口区间。".to_owned()
        };
        report.add(CheckItem::new(
            "reserved",
            "系统保留端口",
            STATUS_FAIL,
            format!("UDP {port} 落在系统保留区间 {lo}-{hi}"),
            hint,
        ));
    } else {
        report.add(CheckItem::new(
            "reserved",
            "系统保留端口",
            STATUS_OK,
            format!("UDP {port} 不在保留区间内（共 {} 段）", ranges.len()),
            "",
        ));
    }

    // 5. Default routes
    let local_ip = netiface::get_default_route_ip(&cfg.auth.server, cfg.auth.port);
    report.context.push((
        "本机出口地址".to_owned(),
        if local_ip.is_empty() {
            "（无法确定）".to_owned()
        } else {
            local_ip.clone()
        },
    ));
    let mut routes = default_routes();
    if routes.is_empty() {
        report.add(CheckItem::new(
            "route",
            "出口网卡",
            STATUS_SKIP,
            "读不到默认路由",
            "以管理员身份运行或检查网络栈可补上这一项。",
        ));
    } else if routes.len() == 1 {
        let (idx, gw, metric) = &routes[0];
        let ip_label = if local_ip.is_empty() { "未知" } else { &local_ip };
        report.add(CheckItem::new(
            "route",
            "出口网卡",
            STATUS_OK,
            format!("只有一条默认路由（接口 {idx}，网关 {gw}，metric {metric}），到 {} 的出口是 {ip_label}", cfg.auth.server),
            "",
        ));
    } else {
        routes.sort_by_key(|r| r.2.parse::<u32>().unwrap_or(9999));
        let top = &routes[0];
        let tunnel = looks_like_tunnel(&top.1);
        let listing = routes
            .iter()
            .map(|(i, h, m)| format!("  接口 {i} → 网关 {h}（metric {m}）"))
            .collect::<Vec<_>>()
            .join("\n");
        let ip_label = if local_ip.is_empty() { "未知" } else { &local_ip };
        let tunnel_hint = if tunnel {
            "当前最高优先级那条看起来是代理/VPN 的虚拟网卡（网关 198.18.x.x 是典型特征）：关掉它再试，或把校园网段设为直连。"
        } else {
            "断开热点/VPN 后重试，或临时调高有线网卡的优先级。"
        };
        report.add(CheckItem::new(
            "route",
            "出口网卡",
            STATUS_WARN,
            format!("有 {} 条默认路由，优先走接口 {}（网关 {}，metric {}）；到 {} 的出口地址是 {ip_label}", routes.len(), top.0, top.1, top.2, cfg.auth.server),
            format!("校园网认证只认有线宿舍网：手机热点、VPN、代理软件或无线网卡优先级更高时，挑战码根本发不到服务器。{tunnel_hint}\n{listing}"),
        ));
    }

    // 6. Candidate bind addresses
    let candidates = netiface::candidate_bind_addresses(&cfg.auth.server, cfg.auth.port);
    report.context.push((
        "绑定地址候选".to_owned(),
        if candidates.is_empty() {
            "（无）".to_owned()
        } else {
            candidates.join("、")
        },
    ));
    report.add(CheckItem::new(
        "candidates",
        "可用绑定地址",
        if candidates.is_empty() {
            STATUS_WARN
        } else {
            STATUS_OK
        },
        format!("可用于绑定 {port} 的本机地址：{} 个", candidates.len()),
        if candidates.is_empty() {
            "没有可用的 IPv4 地址：网线没插好，或者网卡被禁用。"
        } else {
            ""
        },
    ));

    // 7. Native core
    if !cfg.auth.native_core {
        report.add(CheckItem::new(
            "core",
            "原生核心",
            STATUS_OK,
            "当前配置未启用原生核心",
            "",
        ));
    } else if core_api_reachable(daemon_api_port) {
        report.add(CheckItem::new(
            "core",
            "原生核心",
            STATUS_OK,
            format!("drcomd 状态接口 {daemon_api_port} 有响应"),
            "",
        ));
    } else {
        report.add(CheckItem::new(
            "core",
            "原生核心",
            STATUS_WARN,
            format!("drcomd 状态接口 {daemon_api_port} 无响应"),
            "核心没在跑：点击「登录」或重新打开客户端即可拉起；若反复失败，请导出日志查看 drcomd-core.log。",
        ));
    }

    // 8. Autostart
    check_autostart(&mut report);

    // 9. Firewall
    let fw = firewall_state();
    if fw.is_empty() {
        report.add(CheckItem::new(
            "firewall",
            "防火墙",
            STATUS_SKIP,
            "读取防火墙状态需要管理员权限或系统未提供状态接口",
            "以管理员身份运行可以补上这一项；程序只需要出站 UDP，默认不受拦截。",
        ));
    } else {
        let off: Vec<&str> = fw
            .iter()
            .filter(|(_, v)| v != "ON")
            .map(|(n, _)| n.as_str())
            .collect();
        let summary = fw
            .iter()
            .map(|(n, v)| format!("{n}={v}"))
            .collect::<Vec<_>>()
            .join("、");
        if off.is_empty() {
            report.add(CheckItem::new(
                "firewall",
                "防火墙",
                STATUS_OK,
                "各配置的防火墙均开启",
                summary,
            ));
        } else {
            report.add(CheckItem::new(
                "firewall",
                "防火墙",
                STATUS_WARN,
                format!("以下配置的防火墙未开启：{}", off.join("、")),
                summary,
            ));
        }
    }

    // 10. Files & core binary
    if let Some(dir) = data_dir {
        let writable = std::fs::create_dir_all(dir).is_ok() && {
            let probe = dir.join(".selfcheck-write");
            let ok = std::fs::write(&probe, b"ok").is_ok();
            let _ = std::fs::remove_file(&probe);
            ok
        };
        report.add(CheckItem::new(
            "files",
            "数据目录",
            if writable { STATUS_OK } else { STATUS_FAIL },
            if writable {
                format!("数据目录可写：{}", dir.display())
            } else {
                format!("数据目录不可写：{}", dir.display())
            },
            if writable {
                ""
            } else {
                "换一个数据目录，或以管理员身份运行。"
            },
        ));
    }
    match daemon::daemon_path() {
        Some(exe) => {
            let size = std::fs::metadata(&exe).map(|m| m.len()).unwrap_or(0);
            let name = exe
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("drcomd");
            report.add(CheckItem::new(
                "corefile",
                "核心文件",
                STATUS_OK,
                format!("{name}（{size} 字节）"),
                "",
            ));
        }
        None => {
            report.add(CheckItem::new(
                "corefile",
                "核心文件",
                STATUS_WARN,
                "找不到 drcomd 可执行文件",
                "安装目录可能不完整：重新安装，或确认 drcomd.exe 与主程序在同一目录。",
            ));
        }
    }

    // 11. Log file
    if let Some(path) = log_file {
        report.context
            .push(("日志文件".to_owned(), path.to_string_lossy().into_owned()));
        match std::fs::metadata(path) {
            Ok(meta) => report.add(CheckItem::new(
                "log",
                "日志",
                STATUS_OK,
                format!("{}（{} 字节）", path.display(), meta.len()),
                "",
            )),
            Err(_) => report.add(CheckItem::new(
                "log",
                "日志",
                STATUS_WARN,
                format!("日志文件还不存在：{}", path.display()),
                "登录一次后会生成。",
            )),
        }
    }

    report.checks.sort_by_key(|c| status_rank(&c.status));
    report
}

fn check_autostart(report: &mut SelfCheckReport) {
    #[cfg(target_os = "windows")]
    {
        let has_task = autostart::task_exists();
        let has_run = autostart::legacy_run_exists();
        let cmd = if has_task {
            autostart::task_command()
        } else {
            String::new()
        };
        report.context.push((
            "计划任务".to_owned(),
            if cmd.is_empty() {
                "（未注册）".to_owned()
            } else {
                cmd.clone()
            },
        ));
        if has_task && has_run {
            report.add(CheckItem::new(
                "autostart",
                "开机自启",
                STATUS_WARN,
                "计划任务与注册表 Run 值同时存在",
                "两项都会在登录时拉起客户端。在「设置」页关掉再打开一次开机自启即可保留计划任务并清掉旧的 Run 值。",
            ));
        } else if has_task {
            report.add(CheckItem::new(
                "autostart",
                "开机自启",
                STATUS_OK,
                "由计划任务拉起（比 Run 键更早）",
                cmd,
            ));
        } else if has_run {
            report.add(CheckItem::new(
                "autostart",
                "开机自启",
                STATUS_WARN,
                "只有注册表 Run 值（计划任务注册失败时的退路）",
                "如果希望开机更早完成认证，在「设置」页重新打开开机自启。",
            ));
        } else {
            report.add(CheckItem::new(
                "autostart",
                "开机自启",
                STATUS_SKIP,
                "没有设置开机自启",
                "需要时在「设置」页打开。",
            ));
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let has_systemd = autostart::systemd_service_exists();
        let has_desktop = autostart::xdg_desktop_exists();
        if has_systemd && has_desktop {
            report.add(CheckItem::new(
                "autostart",
                "开机自启",
                STATUS_WARN,
                "systemd 用户服务与 XDG autostart 同时存在",
                "在「设置」页关掉再打开一次开机自启，程序会保留其中一项并清理重复项。",
            ));
        } else if has_systemd {
            report.add(CheckItem::new(
                "autostart",
                "开机自启",
                STATUS_OK,
                "已启用 systemd --user 自启服务",
                autostart::systemd_service_command(),
            ));
        } else if has_desktop {
            report.add(CheckItem::new(
                "autostart",
                "开机自启",
                STATUS_OK,
                "已启用桌面 XDG autostart (.desktop)",
                "",
            ));
        } else {
            report.add(CheckItem::new(
                "autostart",
                "开机自启",
                STATUS_SKIP,
                "没有设置开机自启",
                "需要时在「设置」页打开。",
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tunnel_gateway_detection() {
        assert!(looks_like_tunnel("198.18.0.1"));
        assert!(looks_like_tunnel("198.19.255.254"));
        assert!(!looks_like_tunnel("192.168.1.1"));
        assert!(!looks_like_tunnel("10.100.61.1"));
        assert!(!looks_like_tunnel("not-an-ip"));
    }

    #[test]
    fn report_headline_and_ordering() {
        let mut r = SelfCheckReport::default();
        r.add(CheckItem::new("a", "A", STATUS_OK, "ok", ""));
        r.add(CheckItem::new("b", "B", STATUS_SKIP, "skip", ""));
        assert_eq!(r.headline(), "各项检查通过");
        r.add(CheckItem::new("c", "C", STATUS_WARN, "warn", "fix"));
        assert_eq!(r.headline(), "没有发现异常，但有 1 项需要注意");
        r.add(CheckItem::new("d", "D", STATUS_FAIL, "fail", "fix now"));
        assert_eq!(r.headline(), "发现 1 项异常，另有 1 项需要注意");
        r.checks.sort_by_key(|c| status_rank(&c.status));
        assert_eq!(r.checks[0].key, "d");
        assert_eq!(r.checks[3].key, "a");
        assert!(r.to_text().contains("→ fix now"));
    }

    #[test]
    fn self_check_reports_missing_account_as_fail() {
        let sock = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind ephemeral");
        let free_port = sock.local_addr().expect("local addr").port();
        drop(sock);

        let mut cfg = AppConfig::default();
        cfg.auth.bind_port = free_port;
        cfg.auth.bind_address = "127.0.0.1".to_owned();
        let report = run_self_check_full(&cfg, false, false, None, None, 65500, "2.3.0");
        assert_eq!(report.of("account").unwrap().status, STATUS_FAIL);
        assert_eq!(report.of("bind").unwrap().status, STATUS_OK);
    }
}
