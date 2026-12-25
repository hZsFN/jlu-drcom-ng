//! Network interface enumeration, MAC formatting/validation, and route lookup.
//!
//! - Windows: `iphlpapi` (`GetIfTable2`, `GetIfEntry2`, `GetAdaptersAddresses`, `GetBestInterface`)
//! - Linux/macOS: `/sys/class/net`, `/proc/net/dev`, `getifaddrs` (with `ip -4 -o addr show` fallback)

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, UdpSocket};

pub const IF_TYPE_ETHERNET_CSMACD: u32 = 6;
pub const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
pub const IF_TYPE_IEEE80211: u32 = 71;
pub const IF_TYPE_TUNNEL: u32 = 131;

/// Adapter-name fragments that identify NDIS filter shims and virtual switches
/// rather than a physical NIC.
const VIRTUAL_HINTS: &[&str] = &[
    "wfp ",
    "wfp-",
    "qos packet scheduler",
    "ndis 6",
    "virtual wifi filter",
    "native wifi filter",
    "mac layer",
    "lightweight filter",
    "vswitch",
    "vethernet",
    "hyper-v",
    "loopback",
    "teredo",
    "isatap",
    "bluetooth",
    "tap-",
    "tun ",
    "wintun",
    "kaspersky",
    "miniport",
    "wan miniport",
    "docker",
    "veth",
    "virbr",
    "br-",
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InterfaceInfo {
    pub name: String,
    pub description: String,
    pub index: u32,
    pub mtu: u32,
    pub speed_bps: u64,
    pub if_type: u32,
    pub oper_status: u32,
    pub mac: String,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub packets_in: u64,
    pub packets_out: u64,
    pub errors_in: u64,
    pub errors_out: u64,
    pub is_up: bool,
}

impl InterfaceInfo {
    pub fn label(&self) -> &str {
        if !self.name.is_empty() {
            &self.name
        } else if !self.description.is_empty() {
            &self.description
        } else {
            "nic"
        }
    }

    pub fn kind(&self) -> &'static str {
        match self.if_type {
            IF_TYPE_IEEE80211 => "无线",
            IF_TYPE_ETHERNET_CSMACD => "以太网",
            IF_TYPE_TUNNEL => "隧道/VPN",
            IF_TYPE_SOFTWARE_LOOPBACK => "回环",
            _ => "其它",
        }
    }
}

/// Validate and parse a MAC address string (`AA:BB:CC:DD:EE:FF`, `-`, `.`, or bare hex).
pub fn parse_mac(mac: &str) -> Result<[u8; 6], String> {
    let cleaned: String = mac
        .trim()
        .chars()
        .filter(|c| !matches!(c, ':' | '-' | ' ' | '.'))
        .collect();
    if cleaned.len() != 12 {
        return Err("MAC 地址格式无效，应为 6 组十六进制数（如 AA:BB:CC:DD:EE:FF）。".to_owned());
    }
    let mut out = [0u8; 6];
    for i in 0..6 {
        out[i] = u8::from_str_radix(&cleaned[i * 2..i * 2 + 2], 16)
            .map_err(|_| "MAC 地址包含非法十六进制字符。".to_owned())?;
    }
    Ok(out)
}

/// Format raw physical address bytes as uppercase colon-separated hex (`AA:BB:CC:DD:EE:FF`).
pub fn format_mac(bytes: &[u8]) -> String {
    if bytes.is_empty() || bytes.iter().all(|&b| b == 0) {
        return String::new();
    }
    bytes
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// Parse and normalize a MAC address string to canonical `AA:BB:CC:DD:EE:FF`.
pub fn normalize_mac(mac: &str) -> Result<String, String> {
    let bytes = parse_mac(mac)?;
    Ok(format_mac(&bytes))
}

/// Return the local IPv4 address the OS would use to reach `server:port` (no packets sent).
pub fn get_default_route_ip(server: &str, port: u16) -> String {
    let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else {
        return String::new();
    };
    if sock.connect((server, port)).is_err() {
        return String::new();
    }
    sock.local_addr()
        .map(|a| a.ip().to_string())
        .unwrap_or_default()
}

/// Return the OS interface index of the best route to `dest_ip`, when available.
pub fn get_best_interface(dest_ip: &str) -> Option<u32> {
    #[cfg(target_os = "windows")]
    {
        windows_impl::get_best_interface(dest_ip)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = dest_ip;
        None
    }
}

/// Enumerate every interface reported by the OS, with byte/packet counters.
pub fn list_interfaces() -> Vec<InterfaceInfo> {
    #[cfg(target_os = "windows")]
    {
        windows_impl::list_interfaces()
    }
    #[cfg(not(target_os = "windows"))]
    {
        posix_impl::list_interfaces()
    }
}

/// Single-interface lookup by OS interface index.
pub fn get_interface_by_index(index: u32) -> Option<InterfaceInfo> {
    if index == 0 {
        return None;
    }
    #[cfg(target_os = "windows")]
    {
        windows_impl::get_interface_by_index(index)
    }
    #[cfg(not(target_os = "windows"))]
    {
        posix_impl::get_interface_by_index(index)
    }
}

/// Map OS interface index -> list of IPv4 addresses.
pub fn interface_addresses() -> BTreeMap<u32, Vec<String>> {
    #[cfg(target_os = "windows")]
    {
        windows_impl::interface_addresses()
    }
    #[cfg(not(target_os = "windows"))]
    {
        posix_impl::interface_addresses()
    }
}

/// Score an interface by how likely it is to be the real campus-network uplink.
pub fn score_interface(
    iface: &InterfaceInfo,
    route_ip: &str,
    addrs: &BTreeMap<u32, Vec<String>>,
) -> i32 {
    let mut score = 0_i32;
    let haystack = format!("{} {}", iface.name, iface.description).to_lowercase();
    let has_mac = !iface.mac.is_empty();
    let is_tunnel = iface.if_type == IF_TYPE_TUNNEL;

    let matches_route = !route_ip.is_empty()
        && (addrs
            .get(&iface.index)
            .is_some_and(|list| list.iter().any(|ip| ip == route_ip))
            || iface.name == route_ip
            || iface.description == route_ip);

    if matches_route {
        // Default route is dominant only when pointing at a real adapter with a MAC.
        // In TUN/VPN mode the route points at a virtual interface without hardware address.
        score += if has_mac && !is_tunnel { 1000 } else { 50 };
    }

    match iface.if_type {
        IF_TYPE_ETHERNET_CSMACD => score += 60,
        IF_TYPE_IEEE80211 => score += 50,
        IF_TYPE_TUNNEL => score -= 200,
        IF_TYPE_SOFTWARE_LOOPBACK => score -= 500,
        _ => {}
    }

    if has_mac {
        score += 20;
    } else {
        score -= 150;
    }
    if iface.is_up {
        score += 10;
    }
    if iface.bytes_in > 0 || iface.bytes_out > 0 {
        score += 30;
    }
    if VIRTUAL_HINTS.iter().any(|hint| haystack.contains(hint)) {
        score -= 120;
    }
    score
}

/// Best guess at the campus-network adapter.
pub fn pick_relevant_interface(server: &str, port: u16) -> Option<InterfaceInfo> {
    let interfaces: Vec<InterfaceInfo> = list_interfaces()
        .into_iter()
        .filter(|i| i.if_type != IF_TYPE_SOFTWARE_LOOPBACK)
        .collect();
    if interfaces.is_empty() {
        return None;
    }

    let mut route_ip = get_default_route_ip(server, port);
    let addrs = if !route_ip.is_empty() {
        interface_addresses()
    } else {
        BTreeMap::new()
    };
    if route_ip.starts_with("127.") {
        route_ip.clear();
    }

    let best = interfaces
        .iter()
        .max_by_key(|item| score_interface(item, &route_ip, &addrs))?;
    if score_interface(best, &route_ip, &addrs) > -100 {
        Some(best.clone())
    } else {
        Some(interfaces[0].clone())
    }
}

/// Concrete local IPv4 addresses to try binding, best first (never includes `0.0.0.0`).
pub fn candidate_bind_addresses(server: &str, port: u16) -> Vec<String> {
    let addrs = interface_addresses();
    if addrs.is_empty() {
        return Vec::new();
    }

    let mut route_ip = get_default_route_ip(server, port);
    if route_ip.starts_with("127.") {
        route_ip.clear();
    }

    let mut ranked = list_interfaces();
    ranked.sort_by_key(|item| std::cmp::Reverse(score_interface(item, &route_ip, &addrs)));

    let collect = |skip_virtual: bool| -> Vec<String> {
        let mut out = Vec::new();
        for iface in &ranked {
            if matches!(iface.if_type, IF_TYPE_SOFTWARE_LOOPBACK | IF_TYPE_TUNNEL) {
                continue;
            }
            if skip_virtual {
                let haystack = format!("{} {}", iface.name, iface.description).to_lowercase();
                if VIRTUAL_HINTS.iter().any(|hint| haystack.contains(hint)) {
                    continue;
                }
            }
            if let Some(list) = addrs.get(&iface.index) {
                for address in list {
                    if address.starts_with("127.") || address.starts_with("169.254.") {
                        continue;
                    }
                    if !out.contains(address) {
                        out.push(address.clone());
                    }
                }
            }
        }
        out
    };

    let ordered = collect(true);
    if ordered.is_empty() {
        collect(false)
    } else {
        ordered
    }
}

#[allow(dead_code)]
fn ipv4_from_octets(octets: [u8; 4]) -> String {
    Ipv4Addr::from(octets).to_string()
}

// ---------------------------------------------------------------------------
// Windows: iphlpapi
// ---------------------------------------------------------------------------
#[cfg(target_os = "windows")]
mod windows_impl {
    use super::*;
    use std::ffi::c_void;
    use std::mem::{size_of, zeroed};
    use std::ptr;
    use std::sync::atomic::{AtomicU8, Ordering};

    const IF_MAX_STRING_SIZE: usize = 256;
    const IF_MAX_PHYS_ADDRESS_LENGTH: usize = 32;
    const AF_INET: u32 = 2;
    const GAA_FLAG_SKIP_ANYCAST: u32 = 0x0002;
    const GAA_FLAG_SKIP_MULTICAST: u32 = 0x0004;
    const GAA_FLAG_SKIP_DNS_SERVER: u32 = 0x0010;
    const ERROR_BUFFER_OVERFLOW: u32 = 111;

    /// 0 = unknown, 1 = ok, 2 = disabled after failure
    static API_STATE: AtomicU8 = AtomicU8::new(0);

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    /// Mirror of Win32 `MIB_IF_ROW2` (`netioapi.h`, 1352 bytes on x64/x86).
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MibIfRow2 {
        interface_luid: u64,
        interface_index: u32,
        interface_guid: Guid,
        alias: [u16; IF_MAX_STRING_SIZE + 1],
        description: [u16; IF_MAX_STRING_SIZE + 1],
        physical_address_length: u32,
        physical_address: [u8; IF_MAX_PHYS_ADDRESS_LENGTH],
        permanent_physical_address: [u8; IF_MAX_PHYS_ADDRESS_LENGTH],
        mtu: u32,
        if_type: u32,
        tunnel_type: u32,
        media_type: u32,
        physical_medium_type: u32,
        access_type: u32,
        direction_type: u32,
        interface_and_oper_status_flags: u8,
        oper_status: u32,
        admin_status: u32,
        media_connect_state: u32,
        network_guid: Guid,
        connection_type: u32,
        transmit_link_speed: u64,
        receive_link_speed: u64,
        in_octets: u64,
        in_ucast_pkts: u64,
        in_nucast_pkts: u64,
        in_discards: u64,
        in_errors: u64,
        in_unknown_protos: u64,
        in_ucast_octets: u64,
        in_multicast_octets: u64,
        in_broadcast_octets: u64,
        out_octets: u64,
        out_ucast_pkts: u64,
        out_nucast_pkts: u64,
        out_discards: u64,
        out_errors: u64,
        out_ucast_octets: u64,
        out_multicast_octets: u64,
        out_broadcast_octets: u64,
        out_qlen: u64,
    }

    const _: () = assert!(size_of::<MibIfRow2>() == 1352);

    #[repr(C)]
    struct MibIfTable2 {
        num_entries: u32,
        _pad: u32,
        table: [MibIfRow2; 1],
    }

    #[repr(C)]
    struct SockaddrIn {
        sin_family: u16,
        sin_port: u16,
        sin_addr: [u8; 4],
        sin_zero: [u8; 8],
    }

    #[repr(C)]
    struct SocketAddress {
        lp_sockaddr: *const c_void,
        i_sockaddr_length: i32,
    }

    #[repr(C)]
    struct IpAdapterUnicastAddress {
        length: u32,
        flags: u32,
        next: *const IpAdapterUnicastAddress,
        address: SocketAddress,
    }

    #[repr(C)]
    struct IpAdapterAddresses {
        length: u32,
        if_index: u32,
        next: *const IpAdapterAddresses,
        adapter_name: *const u8,
        first_unicast_address: *const IpAdapterUnicastAddress,
        // Remaining fields are not read directly.
    }

    #[link(name = "iphlpapi")]
    unsafe extern "system" {
        fn GetIfTable2(table: *mut *mut MibIfTable2) -> u32;
        fn GetIfEntry2(row: *mut MibIfRow2) -> u32;
        fn FreeMibTable(memory: *mut c_void);
        fn GetAdaptersAddresses(
            family: u32,
            flags: u32,
            reserved: *mut c_void,
            adapter_addresses: *mut c_void,
            size_pointer: *mut u32,
        ) -> u32;
        fn GetBestInterface(dw_dest_addr: u32, pdw_best_if_index: *mut u32) -> u32;
    }

    fn decode_wide_z(buf: &[u16]) -> String {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..len])
    }

    fn row_to_info(row: &MibIfRow2) -> InterfaceInfo {
        let addr_len = (row.physical_address_length as usize).min(IF_MAX_PHYS_ADDRESS_LENGTH);
        let mac = if addr_len > 0 {
            format_mac(&row.physical_address[..addr_len])
        } else {
            String::new()
        };
        let speed_bps = if row.receive_link_speed > 0 {
            row.receive_link_speed
        } else {
            row.transmit_link_speed
        };
        InterfaceInfo {
            name: decode_wide_z(&row.alias),
            description: decode_wide_z(&row.description),
            index: row.interface_index,
            mtu: row.mtu,
            speed_bps,
            if_type: row.if_type,
            oper_status: row.oper_status,
            mac,
            bytes_in: row.in_octets,
            bytes_out: row.out_octets,
            packets_in: row.in_ucast_pkts.saturating_add(row.in_nucast_pkts),
            packets_out: row.out_ucast_pkts.saturating_add(row.out_nucast_pkts),
            errors_in: row.in_errors,
            errors_out: row.out_errors,
            is_up: row.oper_status == 1,
        }
    }

    pub fn list_interfaces() -> Vec<InterfaceInfo> {
        if API_STATE.load(Ordering::Relaxed) == 2 {
            return Vec::new();
        }
        unsafe {
            let mut table_ptr: *mut MibIfTable2 = ptr::null_mut();
            let rc = GetIfTable2(&mut table_ptr);
            if rc != 0 || table_ptr.is_null() {
                API_STATE.store(2, Ordering::Relaxed);
                return Vec::new();
            }
            let count = (*table_ptr).num_entries as usize;
            let mut out = Vec::new();
            if count > 0 && count <= 4096 {
                let rows_ptr = ptr::addr_of!((*table_ptr).table) as *const MibIfRow2;
                let slice = std::slice::from_raw_parts(rows_ptr, count);
                let has_alias = slice
                    .iter()
                    .take(count.min(4))
                    .any(|r| r.alias[0] != 0);
                if has_alias {
                    API_STATE.store(1, Ordering::Relaxed);
                    out = slice.iter().map(row_to_info).collect();
                } else {
                    API_STATE.store(2, Ordering::Relaxed);
                }
            }
            FreeMibTable(table_ptr.cast());
            out
        }
    }

    pub fn get_interface_by_index(index: u32) -> Option<InterfaceInfo> {
        if API_STATE.load(Ordering::Relaxed) == 2 {
            return None;
        }
        unsafe {
            let mut row: MibIfRow2 = zeroed();
            row.interface_index = index;
            if GetIfEntry2(&mut row) != 0 || row.alias[0] == 0 {
                return None;
            }
            Some(row_to_info(&row))
        }
    }

    pub fn get_best_interface(dest_ip: &str) -> Option<u32> {
        let addr: Ipv4Addr = dest_ip.parse().ok()?;
        let dest = u32::from_ne_bytes(addr.octets());
        let mut idx: u32 = 0;
        let rc = unsafe { GetBestInterface(dest, &mut idx) };
        if rc == 0 && idx > 0 {
            Some(idx)
        } else {
            None
        }
    }

    pub fn interface_addresses() -> BTreeMap<u32, Vec<String>> {
        let mut mapping: BTreeMap<u32, Vec<String>> = BTreeMap::new();
        let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
        unsafe {
            let mut size: u32 = 0;
            let rc = GetAdaptersAddresses(AF_INET, flags, ptr::null_mut(), ptr::null_mut(), &mut size);
            let alloc_len = if rc == ERROR_BUFFER_OVERFLOW && size > 0 {
                (size as usize).saturating_add(4096)
            } else if size > 0 {
                (size as usize).saturating_add(4096)
            } else {
                16 * 1024
            };
            // Allocate as u64 array to guarantee 8-byte alignment for pointers.
            let words = (alloc_len + 7) / 8;
            let mut buf = vec![0_u64; words];
            let mut buf_size = (words * 8) as u32;
            let rc = GetAdaptersAddresses(
                AF_INET,
                flags,
                ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &mut buf_size,
            );
            if rc != 0 {
                return mapping;
            }
            let mut node = buf.as_ptr().cast::<IpAdapterAddresses>();
            let mut guard = 0;
            while !node.is_null() && guard < 4096 {
                guard += 1;
                let entry = &*node;
                let mut addrs = Vec::new();
                let mut uni = entry.first_unicast_address;
                let mut inner = 0;
                while !uni.is_null() && inner < 4096 {
                    inner += 1;
                    let ua = &*uni;
                    if !ua.address.lp_sockaddr.is_null()
                        && ua.address.i_sockaddr_length >= size_of::<SockaddrIn>() as i32
                    {
                        let sa = &*(ua.address.lp_sockaddr.cast::<SockaddrIn>());
                        if sa.sin_family as u32 == AF_INET {
                            let ip = ipv4_from_octets(sa.sin_addr);
                            if !addrs.contains(&ip) {
                                addrs.push(ip);
                            }
                        }
                    }
                    uni = ua.next;
                }
                mapping.insert(entry.if_index, addrs);
                node = entry.next;
            }
        }
        mapping
    }
}

// ---------------------------------------------------------------------------
// POSIX / Linux: sysfs, /proc/net/dev, getifaddrs / ip
// ---------------------------------------------------------------------------
#[cfg(not(target_os = "windows"))]
mod posix_impl {
    use super::*;
    use std::fs;
    use std::path::Path;
    use std::process::Command;

    type ProcRow = (u64, u64, u64, u64, u64, u64);

    fn read_proc_net_dev() -> BTreeMap<String, ProcRow> {
        let mut stats = BTreeMap::new();
        let Ok(content) = fs::read_to_string("/proc/net/dev") else {
            return stats;
        };
        for line in content.lines().skip(2) {
            let Some((name, rest)) = line.split_once(':') else {
                continue;
            };
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if parts.len() < 16 {
                continue;
            }
            let parse = |i: usize| parts[i].parse::<u64>().unwrap_or(0);
            stats.insert(
                name.trim().to_owned(),
                (parse(0), parse(1), parse(2), parse(8), parse(9), parse(10)),
            );
        }
        stats
    }

    fn read_sysfs_text(path: &Path) -> String {
        fs::read_to_string(path)
            .map(|s| s.trim().to_owned())
            .unwrap_or_default()
    }

    fn read_sysfs_u64(path: &Path, default: u64) -> u64 {
        read_sysfs_text(path).parse::<u64>().unwrap_or(default)
    }

    fn read_sysfs_i64(path: &Path, default: i64) -> i64 {
        read_sysfs_text(path).parse::<i64>().unwrap_or(default)
    }

    fn linux_if_from_sysfs(if_dir: &Path, proc_row: Option<ProcRow>) -> InterfaceInfo {
        let name = if_dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_owned();
        let index = read_sysfs_u64(&if_dir.join("ifindex"), 0) as u32;
        let mtu = read_sysfs_u64(&if_dir.join("mtu"), 0) as u32;
        let speed_mbps = read_sysfs_i64(&if_dir.join("speed"), -1);
        let speed_bps = if speed_mbps > 0 {
            (speed_mbps as u64).saturating_mul(1_000_000)
        } else {
            0
        };

        let raw_mac = read_sysfs_text(&if_dir.join("address")).to_uppercase();
        let mac = if raw_mac.is_empty() || raw_mac == "00:00:00:00:00:00" {
            String::new()
        } else {
            raw_mac
        };

        let is_up = read_sysfs_text(&if_dir.join("operstate")).eq_ignore_ascii_case("up");
        let oper_status = if is_up { 1 } else { 2 };

        let arp_type = read_sysfs_i64(&if_dir.join("type"), -1);
        let if_type = if name == "lo" || arp_type == 772 {
            IF_TYPE_SOFTWARE_LOOPBACK
        } else if if_dir.join("wireless").exists() || if_dir.join("phy80211").exists() {
            IF_TYPE_IEEE80211
        } else if arp_type == 65534
            || if_dir.join("tun_flags").exists()
            || name.starts_with("tun")
            || name.starts_with("tap")
            || name.starts_with("wg")
            || name.starts_with("tailscale")
        {
            IF_TYPE_TUNNEL
        } else if arp_type == 1 {
            IF_TYPE_ETHERNET_CSMACD
        } else {
            0
        };

        let stat_dir = if_dir.join("statistics");
        let (rx_b, rx_p, rx_e, tx_b, tx_p, tx_e) = if stat_dir.is_dir() {
            (
                read_sysfs_u64(&stat_dir.join("rx_bytes"), 0),
                read_sysfs_u64(&stat_dir.join("rx_packets"), 0),
                read_sysfs_u64(&stat_dir.join("rx_errors"), 0),
                read_sysfs_u64(&stat_dir.join("tx_bytes"), 0),
                read_sysfs_u64(&stat_dir.join("tx_packets"), 0),
                read_sysfs_u64(&stat_dir.join("tx_errors"), 0),
            )
        } else if let Some(r) = proc_row {
            r
        } else {
            (0, 0, 0, 0, 0, 0)
        };

        InterfaceInfo {
            description: name.clone(),
            name,
            index,
            mtu,
            speed_bps,
            if_type,
            oper_status,
            mac,
            bytes_in: rx_b,
            bytes_out: tx_b,
            packets_in: rx_p,
            packets_out: tx_p,
            errors_in: rx_e,
            errors_out: tx_e,
            is_up,
        }
    }

    pub fn list_interfaces() -> Vec<InterfaceInfo> {
        let proc_stats = read_proc_net_dev();
        let sys_net = Path::new("/sys/class/net");
        if sys_net.is_dir()
            && let Ok(entries) = fs::read_dir(sys_net)
        {
            let mut paths: Vec<_> = entries
                .filter_map(|e| e.ok().map(|x| x.path()))
                .filter(|p| p.is_dir())
                .collect();
            paths.sort();
            let out: Vec<InterfaceInfo> = paths
                .into_iter()
                .map(|p| {
                    let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                    linux_if_from_sysfs(&p, proc_stats.get(name).copied())
                })
                .collect();
            if !out.is_empty() {
                return out;
            }
        }
        proc_stats
            .into_iter()
            .map(|(name, (rx_b, rx_p, rx_e, tx_b, tx_p, tx_e))| InterfaceInfo {
                name,
                bytes_in: rx_b,
                bytes_out: tx_b,
                packets_in: rx_p,
                packets_out: tx_p,
                errors_in: rx_e,
                errors_out: tx_e,
                is_up: true,
                ..Default::default()
            })
            .collect()
    }

    pub fn get_interface_by_index(index: u32) -> Option<InterfaceInfo> {
        let sys_net = Path::new("/sys/class/net");
        if !sys_net.is_dir() {
            return None;
        }
        let entries = fs::read_dir(sys_net).ok()?;
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() && read_sysfs_u64(&p.join("ifindex"), 0) as u32 == index {
                return Some(linux_if_from_sysfs(&p, None));
            }
        }
        None
    }

    pub fn interface_addresses() -> BTreeMap<u32, Vec<String>> {
        let mut mapping: BTreeMap<u32, Vec<String>> = BTreeMap::new();
        let Ok(out) = Command::new("ip").args(["-4", "-o", "addr", "show"]).output() else {
            return mapping;
        };
        if !out.status.success() {
            return mapping;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 4 || parts[2] != "inet" {
                continue;
            }
            let Ok(idx) = parts[0].trim_end_matches(':').parse::<u32>() else {
                continue;
            };
            let ip = parts[3].split('/').next().unwrap_or("").to_owned();
            if !ip.is_empty() {
                let entry = mapping.entry(idx).or_default();
                if !entry.contains(&ip) {
                    entry.push(ip);
                }
            }
        }
        mapping
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_format_mac() {
        assert_eq!(
            parse_mac("aa:bb:cc:dd:ee:ff").unwrap(),
            [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]
        );
        assert_eq!(
            parse_mac("AA-BB-CC-DD-EE-FF").unwrap(),
            [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]
        );
        assert_eq!(
            parse_mac("aabb.ccdd.eeff").unwrap(),
            [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]
        );
        assert_eq!(
            normalize_mac("aa-bb-cc-dd-ee-ff").unwrap(),
            "AA:BB:CC:DD:EE:FF"
        );
        assert!(parse_mac("AA:BB:CC").is_err());
        assert!(parse_mac("ZZ:BB:CC:DD:EE:FF").is_err());
        assert_eq!(format_mac(&[0, 0, 0, 0, 0, 0]), "");
        assert_eq!(format_mac(&[0x01, 0x23, 0x45, 0x67, 0x89, 0xAB]), "01:23:45:67:89:AB");
    }

    #[test]
    fn scoring_prefers_physical_route_over_tun() {
        let mut addrs = BTreeMap::new();
        addrs.insert(1, vec!["10.10.1.5".to_owned()]);
        addrs.insert(2, vec!["198.18.0.1".to_owned()]);

        let eth = InterfaceInfo {
            name: "以太网".to_owned(),
            index: 1,
            if_type: IF_TYPE_ETHERNET_CSMACD,
            mac: "AA:BB:CC:DD:EE:FF".to_owned(),
            bytes_in: 1024,
            is_up: true,
            ..Default::default()
        };
        let tun = InterfaceInfo {
            name: "Meta Tunnel".to_owned(),
            index: 2,
            if_type: IF_TYPE_TUNNEL,
            mac: String::new(),
            bytes_in: 99999,
            is_up: true,
            ..Default::default()
        };
        let shim = InterfaceInfo {
            name: "以太网-WFP Native MAC Layer LightWeight Filter-0000".to_owned(),
            index: 3,
            if_type: IF_TYPE_ETHERNET_CSMACD,
            mac: "AA:BB:CC:DD:EE:FF".to_owned(),
            is_up: true,
            ..Default::default()
        };

        assert!(score_interface(&eth, "10.10.1.5", &addrs) > score_interface(&tun, "10.10.1.5", &addrs));
        assert!(score_interface(&eth, "198.18.0.1", &addrs) > score_interface(&tun, "198.18.0.1", &addrs));
        assert!(score_interface(&eth, "", &addrs) > score_interface(&shim, "", &addrs));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_list_interfaces_works() {
        let list = list_interfaces();
        assert!(!list.is_empty(), "expected at least one adapter on Windows");
    }
}
