//! UDP socket bind probe, excluded port range parsing, conflict suspect detection,
//! and human-readable Chinese diagnostics matching `drcom/binding.py`.

use std::collections::{BTreeMap, BTreeSet};
use std::net::UdpSocket;
use std::process::Command;
use std::time::{Duration, Instant};

use regex::Regex;

pub const WSAEACCES: i32 = 10013;
pub const WSAEADDRINUSE: i32 = 10048;

pub const BIND_KIND_RESERVED: &str = "reserved";
pub const BIND_KIND_IN_USE: &str = "in_use";
pub const BIND_KIND_PERMISSION: &str = "permission";
pub const BIND_KIND_ADDRESS: &str = "address";
pub const BIND_KIND_UNKNOWN: &str = "unknown";

const KNOWN_SUSPECTS: &[(&str, &str)] = &[
    ("clash-verge", "Clash Verge（TUN 模式会随机圈占大段保留端口）"),
    ("clash", "Clash 内核"),
    ("verge-mihomo", "Clash Verge 的 mihomo 内核（TUN 模式）"),
    ("mihomo", "mihomo 内核（TUN 模式）"),
    ("PgyVisitor", "蒲公英 VPN"),
    ("winnat", "Windows 网络地址转换服务（Hyper-V/WSL/Docker 会触发）"),
    ("wsl", "WSL"),
    ("vmmem", "WSL/Hyper-V 虚拟机进程"),
    ("ldremote", "雷电模拟器"),
    ("dnplayer", "雷电模拟器"),
    ("Ld9BoxHeadless", "雷电模拟器"),
    ("vmware", "VMware"),
    ("vbox", "VirtualBox"),
    ("openvpn", "OpenVPN"),
    ("wireguard", "WireGuard"),
    ("tailscale", "Tailscale"),
    ("EasyConnect", "深信服 EasyConnect VPN"),
    ("SangForPromote", "深信服 VPN 服务"),
    ("AnyConnect", "Cisco AnyConnect"),
    ("Surge", "Surge"),
    ("sing-box", "sing-box（TUN 模式）"),
    ("v2ray", "v2ray"),
    ("xray", "Xray"),
    ("dockerd", "Docker 守护进程"),
    ("tailscaled", "Tailscale 守护进程"),
    ("wg-quick", "WireGuard"),
    ("clash-meta", "Clash Meta / mihomo"),
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BindDiagnosis {
    pub port: u16,
    pub errno: i32,
    pub kind: String,
    pub headline: String,
    pub explanation: String,
    pub advice: Vec<String>,
    pub holders: Vec<String>,
    pub suspects: Vec<String>,
    pub blocked_range: Option<(u16, u16)>,
    pub free_alternatives: Vec<u16>,
}

impl BindDiagnosis {
    pub fn to_text(&self) -> String {
        let mut lines = vec![self.headline.clone(), String::new(), self.explanation.clone()];
        if let Some((lo, hi)) = self.blocked_range {
            lines.push(format!(
                "\n实测：本机 {} 落在被占用的连续区间 [{lo}, {hi}]（共 {} 个端口）内。",
                self.port,
                (hi as u32) - (lo as u32) + 1
            ));
        }
        if !self.holders.is_empty() {
            lines.push("\n占用该端口的进程：".to_owned());
            for h in &self.holders {
                lines.push(format!("  - {h}"));
            }
        }
        if !self.suspects.is_empty() {
            lines.push("\n检测到以下可能做端口保留的程序正在运行：".to_owned());
            for s in &self.suspects {
                lines.push(format!("  - {s}"));
            }
        }
        if !self.advice.is_empty() {
            lines.push("\n处置建议：".to_owned());
            for (i, a) in self.advice.iter().enumerate() {
                lines.push(format!("  {}. {a}", i + 1));
            }
        }
        lines.join("\n")
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PortScan {
    pub start: u16,
    pub end: u16,
    pub blocked: BTreeMap<u16, i32>,
    pub free: Vec<u16>,
}

impl PortScan {
    pub fn blocked_ranges(&self) -> Vec<(u16, u16)> {
        let mut out = Vec::new();
        let mut run_start: Option<u16> = None;
        let mut prev: u16 = 0;
        for &port in self.blocked.keys() {
            match run_start {
                None => {
                    run_start = Some(port);
                    prev = port;
                }
                Some(_) if port == prev.saturating_add(1) => {
                    prev = port;
                }
                Some(rs) => {
                    out.push((rs, prev));
                    run_start = Some(port);
                    prev = port;
                }
            }
        }
        if let Some(rs) = run_start {
            out.push((rs, prev));
        }
        out
    }

    pub fn range_containing(&self, port: u16) -> Option<(u16, u16)> {
        self.blocked_ranges()
            .into_iter()
            .find(|&(lo, hi)| lo <= port && port <= hi)
    }
}

/// Probe binding a UDP port with `SO_REUSEADDR` set before `bind()`.
/// Returns `None` on success, or the platform error code on failure.
pub fn probe_bind(port: u16, address: &str) -> Option<i32> {
    probe_bind_impl(port, address, true, false)
}

/// Probe binding with `SO_EXCLUSIVEADDRUSE` on Windows (rejects reuse-stolen ports).
pub fn probe_bind_exclusive(port: u16, address: &str) -> Option<i32> {
    probe_bind_impl(port, address, false, true)
}

fn probe_bind_impl(port: u16, address: &str, reuse: bool, exclusive: bool) -> Option<i32> {
    let bind_addr = if address.trim().is_empty() {
        "0.0.0.0"
    } else {
        address.trim()
    };
    #[cfg(target_os = "windows")]
    {
        win_probe_bind(port, bind_addr, reuse, exclusive)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (reuse, exclusive);
        match UdpSocket::bind((bind_addr, port)) {
            Ok(sock) => {
                drop(sock);
                None
            }
            Err(err) => Some(err.raw_os_error().unwrap_or(-1)),
        }
    }
}

#[cfg(target_os = "windows")]
fn win_probe_bind(port: u16, bind_addr: &str, reuse: bool, exclusive: bool) -> Option<i32> {
    use std::mem::size_of;
    use std::net::Ipv4Addr;

    const AF_INET: i32 = 2;
    const SOCK_DGRAM: i32 = 2;
    const IPPROTO_UDP: i32 = 17;
    const SOL_SOCKET: i32 = 0xFFFF;
    const SO_REUSEADDR: i32 = 0x0004;
    const SO_EXCLUSIVEADDRUSE: i32 = !SO_REUSEADDR;
    const INVALID_SOCKET: usize = !0;

    #[repr(C)]
    struct SockaddrIn {
        sin_family: u16,
        sin_port: u16,
        sin_addr: [u8; 4],
        sin_zero: [u8; 8],
    }

    #[link(name = "ws2_32")]
    unsafe extern "system" {
        fn socket(af: i32, sock_type: i32, protocol: i32) -> usize;
        fn setsockopt(s: usize, level: i32, optname: i32, optval: *const i8, optlen: i32) -> i32;
        fn bind(s: usize, name: *const SockaddrIn, namelen: i32) -> i32;
        fn closesocket(s: usize) -> i32;
        fn WSAGetLastError() -> i32;
    }

    // Ensure Winsock is initialized safely by creating a temporary std socket if needed.
    let _wsa_guard = UdpSocket::bind("127.0.0.1:0").ok();

    let ip: Ipv4Addr = bind_addr.parse().unwrap_or(Ipv4Addr::UNSPECIFIED);
    unsafe {
        let s = socket(AF_INET, SOCK_DGRAM, IPPROTO_UDP);
        if s == INVALID_SOCKET {
            return Some(WSAGetLastError());
        }
        let one: i32 = 1;
        if reuse {
            let _ = setsockopt(
                s,
                SOL_SOCKET,
                SO_REUSEADDR,
                (&one as *const i32).cast(),
                size_of::<i32>() as i32,
            );
        }
        if exclusive {
            let _ = setsockopt(
                s,
                SOL_SOCKET,
                SO_EXCLUSIVEADDRUSE,
                (&one as *const i32).cast(),
                size_of::<i32>() as i32,
            );
        }
        let sa = SockaddrIn {
            sin_family: AF_INET as u16,
            sin_port: port.to_be(),
            sin_addr: ip.octets(),
            sin_zero: [0; 8],
        };
        let rc = bind(s, &sa, size_of::<SockaddrIn>() as i32);
        let err = if rc == 0 { None } else { Some(WSAGetLastError()) };
        closesocket(s);
        err
    }
}

/// Probe `[center-radius, center+radius]` empirically.
pub fn scan_port_window(
    center: u16,
    radius: u16,
    address: &str,
    max_duration: Duration,
) -> PortScan {
    let start = center.saturating_sub(radius).max(1);
    let end = center.saturating_add(radius).min(65535);
    let mut blocked = BTreeMap::new();
    let mut free = Vec::new();
    let deadline = Instant::now() + max_duration;
    let mut actual_end = end;
    for port in start..=end {
        match probe_bind(port, address) {
            None => free.push(port),
            Some(code) => {
                blocked.insert(port, code);
            }
        }
        if Instant::now() > deadline {
            actual_end = port;
            break;
        }
    }
    PortScan {
        start,
        end: actual_end,
        blocked,
        free,
    }
}

/// Find nearby free UDP ports closest to `center`.
pub fn find_free_nearby(center: u16, radius: u16, limit: usize) -> Vec<u16> {
    let mut found = Vec::new();
    for offset in 1..=radius {
        let candidates = [
            center.checked_add(offset),
            center.checked_sub(offset).filter(|&p| p >= 1),
        ];
        for cand in candidates.into_iter().flatten() {
            if cand >= 1 && probe_bind(cand, "0.0.0.0").is_none() {
                found.push(cand);
                if found.len() >= limit {
                    return found;
                }
            }
        }
    }
    found
}

/// Decode console bytes (UTF-8, then GBK/CP936 fallback on Chinese Windows).
pub fn decode_console_output(raw: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(raw) {
        return s.to_owned();
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(s) = decode_codepage_windows(raw, 936) {
            return s;
        }
    }
    String::from_utf8_lossy(raw).into_owned()
}

#[cfg(target_os = "windows")]
fn decode_codepage_windows(raw: &[u8], codepage: u32) -> Option<String> {
    if raw.is_empty() {
        return Some(String::new());
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MultiByteToWideChar(
            code_page: u32,
            dw_flags: u32,
            lp_multi_byte_str: *const u8,
            cb_multi_byte: i32,
            lp_wide_char_str: *mut u16,
            cch_wide_char: i32,
        ) -> i32;
    }
    unsafe {
        let needed = MultiByteToWideChar(
            codepage,
            0,
            raw.as_ptr(),
            raw.len() as i32,
            std::ptr::null_mut(),
            0,
        );
        if needed <= 0 {
            return None;
        }
        let mut wide = vec![0_u16; needed as usize];
        let written = MultiByteToWideChar(
            codepage,
            0,
            raw.as_ptr(),
            raw.len() as i32,
            wide.as_mut_ptr(),
            needed,
        );
        if written <= 0 {
            return None;
        }
        wide.truncate(written as usize);
        Some(String::from_utf16_lossy(&wide))
    }
}

fn run_hidden(program: &str, args: &[&str]) -> String {
    let mut cmd = Command::new(program);
    cmd.args(args);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    match cmd.output() {
        Ok(out) => decode_console_output(&out.stdout),
        Err(_) => String::new(),
    }
}

/// Parse Windows `netsh interface ipv4 show excludedportrange protocol=udp` output.
pub fn parse_windows_excluded_port_ranges(output: &str) -> Vec<(u16, u16)> {
    let re = Regex::new(r"^\s*(\d+)\s+(\d+)(?:\s+\*)?\s*$").expect("valid regex");
    let mut ranges = Vec::new();
    for line in output.lines() {
        if let Some(caps) = re.captures(line)
            && let (Ok(lo), Ok(hi)) = (caps[1].parse::<u32>(), caps[2].parse::<u32>())
            && lo > 0
            && lo <= hi
            && hi <= 65535
        {
            let pair = (lo as u16, hi as u16);
            if !ranges.contains(&pair) {
                ranges.push(pair);
            }
        }
    }
    ranges
}

/// Parse Linux `/proc/sys/net/ipv4/ip_local_reserved_ports` contents.
pub fn parse_linux_reserved_ports(raw: &str) -> Vec<(u16, u16)> {
    let mut ranges = Vec::new();
    for token in raw.replace('\n', ",").split(',') {
        let part = token.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((lo_s, hi_s)) = part.split_once('-') {
            if let (Ok(lo), Ok(hi)) = (lo_s.trim().parse::<u32>(), hi_s.trim().parse::<u32>())
                && lo > 0
                && lo <= hi
                && hi <= 65535
            {
                ranges.push((lo as u16, hi as u16));
            }
        } else if let Ok(val) = part.parse::<u32>()
            && val > 0
            && val <= 65535
        {
            ranges.push((val as u16, val as u16));
        }
    }
    ranges
}

/// Read system excluded/reserved UDP port ranges.
pub fn read_excluded_port_ranges() -> Vec<(u16, u16)> {
    #[cfg(target_os = "windows")]
    {
        let out = run_hidden(
            "netsh",
            &["int", "ipv4", "show", "excludedportrange", "protocol=udp"],
        );
        parse_windows_excluded_port_ranges(&out)
    }
    #[cfg(not(target_os = "windows"))]
    {
        match std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_reserved_ports") {
            Ok(raw) => parse_linux_reserved_ports(&raw),
            Err(_) => Vec::new(),
        }
    }
}

/// Return `(start, num)` for `netsh int ipv4 set dynamicport udp` avoiding `port`.
pub fn dynamic_port_avoid_range(port: u16) -> (u16, u16) {
    if !(49152..=61151).contains(&port) {
        return (49152, 12000);
    }
    if port >= 50176 {
        return (49152, port - 49152);
    }
    let start = port.saturating_add(100);
    let num = 12000_u16.min(65535_u16.saturating_sub(start).saturating_add(1));
    (start, num)
}

/// Complete Administrator remediation steps for Windows `excludedportrange`.
pub fn windows_reserved_port_remediation(port: u16) -> String {
    let (start, num) = dynamic_port_avoid_range(port);
    let end = (start as u32) + (num as u32) - 1;
    format!(
        "请以管理员身份打开命令提示符（CMD）依次执行（先将 UDP 动态端口范围改到 {start}-{end} \
以避开 {port}，再重启 winnat 服务立即释放已保留区间）：\n\
  netsh int ipv4 set dynamicport udp start={start} num={num}\n\
  net stop winnat && net start winnat\n\
（仅改 dynamicport 不重启 winnat 不会立即释放已被 Hyper-V/WinNAT 占用的区间；\
若在旧版 PowerShell 中执行，请将 net stop winnat 与 net start winnat 分两行运行；\
若重启 winnat 后仍被 Hyper-V 占用未释放，请重启电脑使新动态端口范围生效。）"
    )
}

/// Match running process names against the known port-reservation suspect list.
pub fn match_suspect_processes<'a>(process_names: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let blob = process_names
        .into_iter()
        .map(|s| s.to_lowercase())
        .collect::<Vec<_>>()
        .join("\n");
    let mut found = Vec::new();
    for &(needle, desc) in KNOWN_SUSPECTS {
        if blob.contains(&needle.to_lowercase()) && !found.iter().any(|s| s == desc) {
            found.push(desc.to_owned());
        }
    }
    found
}

/// List running processes known to reserve UDP port ranges.
pub fn detect_conflict_suspects() -> Vec<String> {
    #[cfg(target_os = "windows")]
    {
        let names = windows_process_names();
        if !names.is_empty() {
            return match_suspect_processes(names.iter().map(String::as_str));
        }
        let out = run_hidden("tasklist", &["/FO", "CSV", "/NH"]);
        if out.is_empty() {
            return Vec::new();
        }
        match_suspect_processes(std::iter::once(out.as_str()))
    }
    #[cfg(not(target_os = "windows"))]
    {
        let mut names = Vec::new();
        if let Ok(entries) = std::fs::read_dir("/proc") {
            for entry in entries.flatten() {
                let fname = entry.file_name();
                let s = fname.to_string_lossy();
                if s.chars().all(|c| c.is_ascii_digit())
                    && let Ok(comm) = std::fs::read_to_string(entry.path().join("comm"))
                {
                    let trimmed = comm.trim();
                    if !trimmed.is_empty() {
                        names.push(trimmed.to_owned());
                    }
                }
            }
        }
        match_suspect_processes(names.iter().map(String::as_str))
    }
}

/// Best-effort lookup of processes holding UDP `port`.
pub fn find_port_holders(port: u16) -> Vec<String> {
    #[cfg(target_os = "windows")]
    {
        let holders = windows_udp_holders(port);
        if !holders.is_empty() {
            return holders;
        }
        windows_netstat_holders(port)
    }
    #[cfg(not(target_os = "windows"))]
    {
        posix_udp_holders(port)
    }
}

#[cfg(target_os = "windows")]
fn windows_process_map() -> BTreeMap<u32, String> {
    use std::mem::{size_of, zeroed};
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };

    let mut map = BTreeMap::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return map;
        }
        let mut entry: PROCESSENTRY32W = zeroed();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                let len = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
                map.insert(entry.th32ProcessID, name);
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    map
}

#[cfg(target_os = "windows")]
fn windows_process_names() -> Vec<String> {
    windows_process_map().into_values().collect()
}

#[cfg(target_os = "windows")]
fn windows_udp_holders(port: u16) -> Vec<String> {
    use std::ptr;

    const AF_INET: u32 = 2;
    const UDP_TABLE_OWNER_PID: i32 = 1;
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;

    #[repr(C)]
    struct MibUdpRowOwnerPid {
        local_addr: u32,
        local_port: u32,
        owning_pid: u32,
    }

    #[repr(C)]
    struct MibUdpTableOwnerPid {
        num_entries: u32,
        table: [MibUdpRowOwnerPid; 1],
    }

    #[link(name = "iphlpapi")]
    unsafe extern "system" {
        fn GetExtendedUdpTable(
            p_udp_table: *mut std::ffi::c_void,
            pdw_size: *mut u32,
            b_order: i32,
            ul_af: u32,
            table_class: i32,
            reserved: u32,
        ) -> u32;
    }

    let mut pids = BTreeSet::new();
    unsafe {
        let mut size: u32 = 0;
        let rc = GetExtendedUdpTable(ptr::null_mut(), &mut size, 0, AF_INET, UDP_TABLE_OWNER_PID, 0);
        if rc != ERROR_INSUFFICIENT_BUFFER || size == 0 {
            return Vec::new();
        }
        let words = ((size as usize) + 1024 + 3) / 4;
        let mut buf = vec![0_u32; words];
        let mut buf_size = (words * 4) as u32;
        if GetExtendedUdpTable(
            buf.as_mut_ptr().cast(),
            &mut buf_size,
            0,
            AF_INET,
            UDP_TABLE_OWNER_PID,
            0,
        ) != 0
        {
            return Vec::new();
        }
        let table = &*(buf.as_ptr().cast::<MibUdpTableOwnerPid>());
        let count = table.num_entries as usize;
        if count <= 65536 {
            let rows_ptr = ptr::addr_of!(table.table) as *const MibUdpRowOwnerPid;
            let rows = std::slice::from_raw_parts(rows_ptr, count);
            for row in rows {
                let p = u16::from_be((row.local_port & 0xFFFF) as u16);
                if p == port {
                    pids.insert(row.owning_pid);
                }
            }
        }
    }

    if pids.is_empty() {
        return Vec::new();
    }
    let procs = windows_process_map();
    pids.into_iter()
        .map(|pid| {
            if pid == 0 || pid == 4 {
                format!("PID {pid}（系统进程：WinNAT / 端口保留，通常看不到具体程序名）")
            } else if let Some(name) = procs.get(&pid) {
                format!("PID {pid} — {name}")
            } else {
                format!("PID {pid}")
            }
        })
        .collect()
}

#[cfg(target_os = "windows")]
fn windows_netstat_holders(port: u16) -> Vec<String> {
    let out = run_hidden("netstat", &["-ano", "-p", "udp"]);
    let needle = format!(":{port}");
    let mut pids = BTreeSet::new();
    for line in out.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 4
            && parts[0].to_uppercase().starts_with("UDP")
            && parts[1].ends_with(&needle)
            && let Some(last) = parts.last()
            && last.chars().all(|c| c.is_ascii_digit())
        {
            pids.insert((*last).to_owned());
        }
    }
    let mut holders = Vec::new();
    for pid in pids {
        if pid == "0" || pid == "4" {
            holders.push(format!(
                "PID {pid}（系统进程：WinNAT / 端口保留，通常看不到具体程序名）"
            ));
            continue;
        }
        let filter = format!("PID eq {pid}");
        let tl = run_hidden("tasklist", &["/FI", &filter, "/FO", "CSV", "/NH"]);
        let name = tl
            .trim()
            .split(',')
            .next()
            .map(|s| s.trim_matches('"').to_owned())
            .unwrap_or_default();
        if !name.is_empty() && name != "?" {
            holders.push(format!("PID {pid} — {name}"));
        } else {
            holders.push(format!("PID {pid}"));
        }
    }
    holders
}

#[cfg(not(target_os = "windows"))]
fn posix_udp_holders(port: u16) -> Vec<String> {
    let mut holders = Vec::new();
    let mut seen_pids = BTreeSet::new();
    let needle = format!(":{port}");
    let re = Regex::new(r#"\("([^"]+)",pid=(\d+)"#).expect("valid regex");
    let out = run_hidden("ss", &["-ulnp"]);
    if !out.is_empty() {
        for line in out.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 5 {
                continue;
            }
            if !parts.iter().take(6).any(|tok| tok.ends_with(&needle)) {
                continue;
            }
            for caps in re.captures_iter(line) {
                let name = &caps[1];
                let pid = &caps[2];
                if seen_pids.insert(pid.to_owned()) {
                    holders.push(format!("PID {pid} — {name}"));
                }
            }
        }
        if !holders.is_empty() {
            return holders;
        }
    }

    // Fallback: /proc/net/udp inode -> /proc/<pid>/fd/*
    let hex_port = format!(":{port:04X}");
    let mut inodes = BTreeSet::new();
    if let Ok(text) = std::fs::read_to_string("/proc/net/udp") {
        for line in text.lines().skip(1) {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() >= 10
                && cols[1].ends_with(&hex_port)
                && cols[9] != "0"
                && cols[9].chars().all(|c| c.is_ascii_digit())
            {
                inodes.insert(format!("socket:[{}]", cols[9]));
            }
        }
    }
    if inodes.is_empty() {
        return holders;
    }
    if let Ok(entries) = std::fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let pid = entry.file_name().to_string_lossy().into_owned();
            if !pid.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            if let Ok(fds) = std::fs::read_dir(entry.path().join("fd")) {
                for fd in fds.flatten() {
                    if let Ok(target) = std::fs::read_link(fd.path())
                        && inodes.contains(target.to_string_lossy().as_ref())
                        && seen_pids.insert(pid.clone())
                    {
                        let comm = std::fs::read_to_string(entry.path().join("comm"))
                            .map(|s| s.trim().to_owned())
                            .unwrap_or_default();
                        if !comm.is_empty() {
                            holders.push(format!("PID {pid} — {comm}"));
                        } else {
                            holders.push(format!("PID {pid}"));
                        }
                    }
                }
            }
        }
    }
    holders
}

fn classify(code: i32) -> (&'static str, String, String) {
    if code == WSAEACCES {
        return (
            BIND_KIND_RESERVED,
            format!("端口被独占（错误码 {WSAEACCES} = WSAEACCES，权限拒绝）"),
            "注意：这不是「端口已被占用」（那是 10048）。在 Windows 上 10013 有两种成因，\
本程序会在下面实测区分：\n\
  (a) 端口落在 Windows 的**排除端口区间（excluded port range）**里 —— \
Hyper-V / WSL / Docker（WinNAT 服务）会占用动态端口范围内的区段（可在 netsh 中查到），\
代理/VPN 的 TUN 模式与安卓模拟器也会在驱动层随机圈占大段端口（通常不显示在 netsh 中）；\n\
  (b) **另一个程序以独占方式绑定了这个端口** —— Windows 的独占绑定会让后续 \
SO_REUSEADDR 绑定返回 10013 而不是 10048，最常见的就是原版 Dr.COM 客户端还在后台运行。"
                .to_owned(),
        );
    }
    if code == WSAEADDRINUSE || code == 98 || code == 48 {
        let code_name = if code == WSAEADDRINUSE {
            "WSAEADDRINUSE"
        } else {
            "EADDRINUSE"
        };
        return (
            BIND_KIND_IN_USE,
            format!("端口已被其它程序占用（错误码 {code} = {code_name}）"),
            "确实有另一个程序绑定着 61440。最常见的原因是**本程序已经在运行**\
（重复启动会抢同一个端口），其次是另一个认证客户端/服务尚未退出。"
                .to_owned(),
        );
    }
    if code == 13 || code == 1 {
        return (
            BIND_KIND_PERMISSION,
            format!("没有权限绑定该端口（错误码 {code}）"),
            "低于 1024 的端口在类 Unix 系统上需要特权；61440 本身不需要，\
因此更可能是安全软件/策略拦截。"
                .to_owned(),
        );
    }
    if code == 99 || code == 49 || code == 10049 {
        return (
            BIND_KIND_ADDRESS,
            format!("绑定地址不可用（错误码 {code}）"),
            "指定的本地地址不属于本机网卡。请检查「绑定地址」设置，或改回 0.0.0.0。".to_owned(),
        );
    }
    (
        BIND_KIND_UNKNOWN,
        format!("绑定失败（错误码 {code}）"),
        "没有归类的绑定错误，请查看日志中的完整信息。".to_owned(),
    )
}

/// Turn a raw bind error code into a human-actionable Chinese diagnosis.
pub fn diagnose_bind_error(port: u16, errno: i32, address: &str) -> BindDiagnosis {
    diagnose_bind_error_opts(port, errno, address, true)
}

pub fn diagnose_bind_error_opts(port: u16, errno: i32, address: &str, deep: bool) -> BindDiagnosis {
    let (kind, headline, explanation) = classify(errno);
    let mut diag = BindDiagnosis {
        port,
        errno,
        kind: kind.to_owned(),
        headline,
        explanation,
        ..Default::default()
    };

    let mut excluded_covering = Vec::new();
    if deep && matches!(kind, BIND_KIND_RESERVED | BIND_KIND_IN_USE | BIND_KIND_UNKNOWN) {
        let scan = scan_port_window(port, 400, address, Duration::from_secs(6));
        diag.blocked_range = scan.range_containing(port);
        if diag.blocked_range.is_none() && !scan.blocked.is_empty() {
            let near: Vec<u16> = scan
                .blocked
                .keys()
                .copied()
                .filter(|&p| p.abs_diff(port) <= 32)
                .collect();
            if let (Some(&lo), Some(&hi)) = (near.iter().min(), near.iter().max()) {
                diag.blocked_range = Some((lo, hi));
            }
        }
        diag.holders = find_port_holders(port);
        diag.suspects = detect_conflict_suspects();
        diag.free_alternatives = find_free_nearby(port, 64, 8);
        if kind == BIND_KIND_RESERVED && cfg!(target_os = "windows") {
            excluded_covering = read_excluded_port_ranges()
                .into_iter()
                .filter(|&(lo, hi)| lo <= port && port <= hi)
                .collect();
        }
    }

    let range_span = diag
        .blocked_range
        .map(|(lo, hi)| (hi as u32) - (lo as u32) + 1)
        .unwrap_or(0);
    let held_exclusively = !diag.holders.is_empty() && range_span <= 3 && excluded_covering.is_empty();

    let mut advice = Vec::new();
    if kind == BIND_KIND_RESERVED && held_exclusively {
        diag.headline = format!("端口被另一个程序独占（错误码 {errno}，不是 10048）");
        advice.push("实测只有这一个端口不可用，并且已经查到占用它的进程（见上），所以这是「独占绑定」而不是大段端口保留。".to_owned());
        advice.push("最常见的原因：原版 Dr.COM 客户端还在后台运行。请在任务管理器里结束它（或在托盘图标上右键退出），然后点「重试」。".to_owned());
        advice.push("如果占用者就是本程序的另一个实例：本程序只允许单实例运行，检查系统托盘是否已有窗口。".to_owned());
        advice.push("提示：Windows 上独占绑定导致的失败会返回 10013 而不是 10048，所以错误码本身不足以区分原因 —— 本程序用实测端口扫描来区分。".to_owned());
    } else if kind == BIND_KIND_RESERVED {
        if let Some(&(lo, hi)) = excluded_covering.first() {
            advice.push(format!(
                "UDP {port} 落在 Windows 系统保留区间（excludedportrange）[{lo}, {hi}] 内，通常由 Hyper-V / WSL / Docker 的 WinNAT 服务分配。"
            ));
            advice.push(windows_reserved_port_remediation(port));
            advice.push("其它同类嫌疑程序（Clash Verge / mihomo TUN、蒲公英 VPN、Android 模拟器）如在运行也可先退出后点「重试」。".to_owned());
        } else {
            if let Some((lo, hi)) = diag.blocked_range {
                advice.push(format!(
                    "{port} 落在实测被阻断的区间 [{lo}, {hi}]（{range_span} 个端口）；这种大段连续保留通常由 TUN/VPN 适配器或 Windows 端口保留（WinNAT/Hyper-V）创建。"
                ));
            }
            advice.push("如果是 Clash Verge / mihomo 的 TUN 模式导致（此类占用通常不出现在 netsh excludedportrange 中）：先完全退出 Clash（不是只关代理开关，要退出程序），再启动本程序完成认证，最后重新打开 Clash —— 后启动的一方会自动避开已被占用的端口。".to_owned());
            advice.push(format!(
                "如果必须保持 Clash 常驻：在 Clash Verge 的 TUN 设置里把 TUN 关闭，改用系统代理模式；或在 mihomo 配置里用 tun.exclude-ports / 「保留端口」设置把 {port} 排除。"
            ));
            advice.push(format!(
                "如果是 Hyper-V / WSL / Docker（WinNAT）导致的系统保留区间（可用 `netsh int ipv4 show excludedportrange protocol=udp` 确认）：{}",
                windows_reserved_port_remediation(port)
            ));
            advice.push("其它同类嫌疑程序（蒲公英 VPN、WSL/Hyper-V、Docker Desktop、Android 模拟器）也可能占用保留端口，可逐个退出后点「重试」。".to_owned());
        }
        advice.push(format!(
            "本程序还支持「备选源端口」自愈：勾选后会在 {port} 被占用时改用邻近空闲端口尝试认证（多数 Dr.COM 服务器按报文源端口回包，因此通常可用；若失败请关闭此选项）。"
        ));
        advice.push(format!(
            "直接「以管理员身份运行本程序」对绕过端口保留无效（程序自身提权无法突破系统/驱动保留）；此外，若占用来自 Clash/VPN 的 TUN 驱动，或未先将动态端口范围避开 {port} 而仅执行 `net stop winnat`，单靠重启 `winnat` 同样无效。"
        ));
    } else if kind == BIND_KIND_IN_USE {
        if cfg!(target_os = "windows") {
            if !diag.holders.is_empty() {
                advice.push("先结束上面的进程，或用任务管理器按 PID 结束。".to_owned());
            }
            advice.push("本程序同一时间只能运行一个实例；如果你没看到窗口，检查一下系统托盘。".to_owned());
            advice.push("也可以确认一下「原版 Dr.COM 客户端」是否还在后台运行，退出后重试。".to_owned());
        } else {
            if !diag.holders.is_empty() {
                advice.push("先用 `kill <PID>` 结束上面的进程，或执行 `ss -ulnp | grep 61440` 确认占用者。".to_owned());
            } else {
                advice.push("请执行 `ss -ulnp | grep 61440`（必要时加 `sudo`）排查占用 UDP 61440 的进程，并用 `kill <PID>` 结束。".to_owned());
            }
            advice.push("本程序同一时间只能运行一个实例；如果你没看到窗口，检查一下系统托盘。".to_owned());
            advice.push("如后台还跑着 drcomd 或其它认证脚本，请先 `systemctl --user stop jlu-drcom-ng` 后重试。".to_owned());
        }
    } else if kind == BIND_KIND_PERMISSION {
        if !cfg!(target_os = "windows") {
            advice.push("请检查 SELinux/AppArmor 或内核参数 `net.ipv4.ip_local_reserved_ports` 是否限制了该端口。".to_owned());
        }
    } else if kind == BIND_KIND_ADDRESS {
        advice.push("把「绑定地址」改回 0.0.0.0（默认值）。".to_owned());
    } else {
        advice.push("重启本程序后再试；若持续失败请导出日志反馈。".to_owned());
    }

    diag.advice = advice;
    diag
}

/// Complete human-readable report for the UI "端口诊断" button.
/// Never re-probes a port already held by our own active session.
pub fn diagnose_port_report(port: u16, address: &str, is_holding: bool) -> (String, String) {
    let bind_addr = if address.trim().is_empty() {
        "0.0.0.0"
    } else {
        address.trim()
    };

    if is_holding {
        let mut lines = vec![
            format!("UDP {port} 当前由本程序（或 drcomd 原生核心）的在线会话占用。"),
            "已跳过重复绑定探测，以免抢走保活回包。".to_owned(),
        ];
        let excluded = read_excluded_port_ranges();
        let covering: Vec<_> = excluded
            .into_iter()
            .filter(|&(lo, hi)| lo <= port && port <= hi)
            .collect();
        if !covering.is_empty() {
            lines.push(format!(
                "\n提示：系统保留区间中包含 [{}, {}]，下次重启后可能出现 10013 冲突。",
                covering[0].0, covering[0].1
            ));
        }
        let suspects = detect_conflict_suspects();
        if !suspects.is_empty() {
            lines.push("\n同时检测到以下可能做端口保留的程序正在运行：".to_owned());
            for s in suspects {
                lines.push(format!("  - {s}"));
            }
        }
        return ("端口诊断（正常）".to_owned(), lines.join("\n"));
    }

    match probe_bind(port, bind_addr) {
        None => {
            let mut lines = vec![
                format!("UDP {port} 可正常绑定（地址 {bind_addr}）。"),
            ];
            let excluded = read_excluded_port_ranges();
            let covering: Vec<_> = excluded
                .iter()
                .copied()
                .filter(|&(lo, hi)| lo <= port && port <= hi)
                .collect();
            if !covering.is_empty() {
                lines.push(format!(
                    "\n注意：netsh 报告该端口位于保留区间 [{}, {}]，但实测当前可绑定。",
                    covering[0].0, covering[0].1
                ));
            } else if cfg!(target_os = "windows") {
                lines.push(format!(
                    "系统保留端口区间共 {} 段，均未覆盖 {port}。",
                    excluded.len()
                ));
            }
            let suspects = detect_conflict_suspects();
            if !suspects.is_empty() {
                lines.push("\n检测到以下可能做端口保留的程序正在运行（当前暂未冲突）：".to_owned());
                for s in suspects {
                    lines.push(format!("  - {s}"));
                }
            }
            ("端口诊断（可用）".to_owned(), lines.join("\n"))
        }
        Some(code) => {
            let diag = diagnose_bind_error(port, code, bind_addr);
            let mut body = diag.to_text();
            if !diag.free_alternatives.is_empty() {
                let list = diag
                    .free_alternatives
                    .iter()
                    .map(|p| p.to_string())
                    .collect::<Vec<_>>()
                    .join("、");
                body.push_str(&format!("\n\n附近可用端口：{list}"));
            }
            (format!("端口诊断（错误码 {code}）"), body)
        }
    }
}

pub fn netsh_hint() -> &'static str {
    "netsh int ipv4 show excludedportrange protocol=udp"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_windows_excluded_port_ranges() {
        let sample = r#"
协议 udp 端口排除范围

开始端口    结束端口
----------    --------
     50000       50059     *
     61400       61499
     61400       61499
     bad         line
     70000       70010
     500         400
"#;
        let parsed = parse_windows_excluded_port_ranges(sample);
        assert_eq!(parsed, vec![(50000, 50059), (61400, 61499)]);
    }

    #[test]
    fn parses_linux_reserved_ports() {
        let parsed = parse_linux_reserved_ports("8080, 61400-61499\n50000-50010, invalid, 0");
        assert_eq!(parsed, vec![(8080, 8080), (61400, 61499), (50000, 50010)]);
    }

    #[test]
    fn port_scan_contiguous_ranges() {
        let mut blocked = BTreeMap::new();
        for p in [61438, 61439, 61440, 61441, 61450] {
            blocked.insert(p, WSAEACCES);
        }
        let scan = PortScan {
            start: 61430,
            end: 61460,
            blocked,
            free: vec![61442],
        };
        assert_eq!(scan.blocked_ranges(), vec![(61438, 61441), (61450, 61450)]);
        assert_eq!(scan.range_containing(61440), Some((61438, 61441)));
        assert_eq!(scan.range_containing(61442), None);
    }

    #[test]
    fn dynamic_port_avoid_range_avoids_61440() {
        let (start, num) = dynamic_port_avoid_range(61440);
        let end = start as u32 + num as u32 - 1;
        assert!(end < 61440 || start > 61440);
    }

    #[test]
    fn classifies_10013_vs_10048() {
        let d13 = diagnose_bind_error_opts(61440, WSAEACCES, "0.0.0.0", false);
        assert_eq!(d13.kind, BIND_KIND_RESERVED);
        assert!(d13.headline.contains("10013"));
        assert!(d13.to_text().contains("Clash"));

        let d48 = diagnose_bind_error_opts(61440, WSAEADDRINUSE, "0.0.0.0", false);
        assert_eq!(d48.kind, BIND_KIND_IN_USE);
        assert!(d48.headline.contains("10048"));
    }

    #[test]
    fn suspect_matching_deduplicates() {
        let found = match_suspect_processes(["clash-verge.exe", "verge-mihomo.exe", "notepad.exe"]);
        assert!(found.iter().any(|s| s.contains("Clash Verge")));
        assert!(found.iter().any(|s| s.contains("mihomo")));
        assert!(!found.iter().any(|s| s.contains("雷电")));
    }

    #[test]
    fn holding_report_skips_probe() {
        let (title, body) = diagnose_port_report(61440, "0.0.0.0", true);
        assert!(title.contains("正常"));
        assert!(body.contains("跳过重复绑定探测"));
    }
}
