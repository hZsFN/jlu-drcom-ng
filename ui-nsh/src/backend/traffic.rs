//! NIC traffic counter accounting: instantaneous rate plus session totals.
//!
//! Synchronizes seamlessly with `drcomd`'s login-time baseline counters
//! (`if_index`, `rx_base`, `tx_base`, `session_rx`, `session_tx`).

use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::backend::netiface::{
    self, InterfaceInfo, get_interface_by_index, interface_addresses, list_interfaces,
    pick_relevant_interface,
};

pub const MIN_SAMPLE_INTERVAL: f64 = 0.4;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct TrafficSnapshot {
    pub interface: String,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub rx_rate: f64,
    pub tx_rate: f64,
    pub total_rx: u64,
    pub total_tx: u64,
    pub timestamp: f64,
}

impl TrafficSnapshot {
    pub fn rate_label(&self) -> String {
        format!("↓{}/s  ↑{}/s", format_bytes(self.rx_rate), format_bytes(self.tx_rate))
    }

    pub fn total_label(&self) -> String {
        format!(
            "↓{}  ↑{}",
            format_bytes(self.total_rx as f64),
            format_bytes(self.total_tx as f64)
        )
    }
}

pub fn format_bytes(value: f64) -> String {
    let mut v = if value < 0.0 || !value.is_finite() {
        0.0
    } else {
        value
    };
    for unit in ["B", "KB", "MB", "GB", "TB"] {
        if v < 1024.0 || unit == "TB" {
            return if unit == "B" {
                format!("{v:.0} {unit}")
            } else {
                format!("{v:.1} {unit}")
            };
        }
        v /= 1024.0;
    }
    format!("{v:.1} TB")
}

pub fn format_rate(value: f64) -> String {
    format!("{}/s", format_bytes(value))
}

fn now_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

struct MeterInner {
    iface: Option<InterfaceInfo>,
    last: Option<(u64, u64, f64)>,
    baseline: Option<(u32, u64, u64)>,
    total_rx: u64,
    total_tx: u64,
    snapshot: TrafficSnapshot,
    server: String,
    port: u16,
    source_address: String,
    misses: u32,
}

/// Thread-safe sampler wrapping OS NIC byte counters into deltas and session totals.
pub struct TrafficMeter {
    inner: Mutex<MeterInner>,
}

impl Default for TrafficMeter {
    fn default() -> Self {
        Self::new("10.100.61.3", 61440)
    }
}

impl TrafficMeter {
    pub fn new(server: impl Into<String>, port: u16) -> Self {
        Self {
            inner: Mutex::new(MeterInner {
                iface: None,
                last: None,
                baseline: None,
                total_rx: 0,
                total_tx: 0,
                snapshot: TrafficSnapshot {
                    timestamp: now_unix_secs(),
                    ..Default::default()
                },
                server: server.into(),
                port,
                source_address: String::new(),
                misses: 0,
            }),
        }
    }

    pub fn set_target(&self, server: impl Into<String>, port: u16) {
        if let Ok(mut g) = self.inner.lock() {
            g.server = server.into();
            g.port = port;
        }
    }

    pub fn set_source_address(&self, address: &str) {
        let addr = if address == "0.0.0.0" { "" } else { address.trim() };
        if let Ok(mut g) = self.inner.lock()
            && g.source_address != addr
        {
            g.source_address = addr.to_owned();
            g.iface = None;
            g.last = None;
            g.baseline = None;
            g.misses = 0;
        }
    }

    pub fn reset_totals(&self) {
        if let Ok(mut g) = self.inner.lock() {
            g.total_rx = 0;
            g.total_tx = 0;
            g.baseline = None;
        }
    }

    /// Return the last cached snapshot without consuming the rate-sampling window.
    pub fn snapshot(&self) -> TrafficSnapshot {
        self.inner
            .lock()
            .map(|g| g.snapshot.clone())
            .unwrap_or_default()
    }

    /// Synchronize session totals to `drcomd`'s login-time NIC counter baseline.
    pub fn sync_baseline(
        &self,
        if_index: u32,
        rx_base: Option<u64>,
        tx_base: Option<u64>,
        session_rx: Option<u64>,
        session_tx: Option<u64>,
    ) {
        let Ok(mut g) = self.inner.lock() else {
            return;
        };
        let now = now_unix_secs();
        let iface = if if_index > 0 {
            get_interface_by_index(if_index)
        } else {
            None
        };
        if let Some(ref info) = iface {
            g.iface = Some(info.clone());
            g.misses = 0;
        }

        if if_index > 0
            && let (Some(base_rx), Some(base_tx)) = (rx_base, tx_base)
        {
            g.baseline = Some((if_index, base_rx, base_tx));
            if let Some(ref info) = iface
                && info.bytes_in >= base_rx
                && info.bytes_out >= base_tx
            {
                let total_rx = info.bytes_in - base_rx;
                let total_tx = info.bytes_out - base_tx;
                g.total_rx = total_rx;
                g.total_tx = total_tx;
                g.last = Some((info.bytes_in, info.bytes_out, now));
                g.snapshot = TrafficSnapshot {
                    interface: info.label().to_owned(),
                    rx_bytes: info.bytes_in,
                    tx_bytes: info.bytes_out,
                    rx_rate: g.snapshot.rx_rate,
                    tx_rate: g.snapshot.tx_rate,
                    total_rx,
                    total_tx,
                    timestamp: now,
                };
                return;
            }
        }

        if let (Some(srx), Some(stx)) = (session_rx, session_tx) {
            g.total_rx = srx;
            g.total_tx = stx;
            g.snapshot = TrafficSnapshot {
                interface: iface
                    .as_ref()
                    .map(|i| i.label().to_owned())
                    .unwrap_or_else(|| g.snapshot.interface.clone()),
                rx_bytes: iface.as_ref().map(|i| i.bytes_in).unwrap_or(g.snapshot.rx_bytes),
                tx_bytes: iface.as_ref().map(|i| i.bytes_out).unwrap_or(g.snapshot.tx_bytes),
                rx_rate: g.snapshot.rx_rate,
                tx_rate: g.snapshot.tx_rate,
                total_rx: srx,
                total_tx: stx,
                timestamp: now,
            };
        }
    }

    /// Take a live reading from the OS NIC counters and return the updated snapshot.
    pub fn sample(&self) -> TrafficSnapshot {
        let Ok(mut g) = self.inner.lock() else {
            return TrafficSnapshot::default();
        };
        let iface = resolve_interface(&mut g);
        sample_locked(&mut g, iface, now_unix_secs())
    }

    #[cfg(test)]
    fn sample_with_iface(&self, iface: Option<InterfaceInfo>, now: f64) -> TrafficSnapshot {
        let mut g = self.inner.lock().unwrap();
        sample_locked(&mut g, iface, now)
    }
}

fn resolve_interface(g: &mut MeterInner) -> Option<InterfaceInfo> {
    if let Some(ref current) = g.iface {
        let wanted = current.index;
        if let Some(fresh) = get_interface_by_index(wanted) {
            g.iface = Some(fresh.clone());
            g.misses = 0;
            return Some(fresh);
        }
        g.misses += 1;
        if g.misses < 3 {
            return Some(current.clone());
        }
        g.iface = None;
        g.last = None;
        g.misses = 0;
    }

    if !g.source_address.is_empty() {
        let addrs = interface_addresses();
        for cand in list_interfaces() {
            if addrs
                .get(&cand.index)
                .is_some_and(|list| list.iter().any(|ip| ip == &g.source_address))
            {
                g.iface = Some(cand.clone());
                return Some(cand);
            }
        }
    }

    let picked = pick_relevant_interface(&g.server, g.port)?;
    g.iface = Some(picked.clone());
    let _ = netiface::IF_TYPE_ETHERNET_CSMACD;
    Some(picked)
}

fn sample_locked(g: &mut MeterInner, iface: Option<InterfaceInfo>, now: f64) -> TrafficSnapshot {
    let Some(info) = iface else {
        g.snapshot = TrafficSnapshot {
            timestamp: now,
            total_rx: g.total_rx,
            total_tx: g.total_tx,
            ..Default::default()
        };
        return g.snapshot.clone();
    };

    let rx = info.bytes_in;
    let tx = info.bytes_out;
    let mut rx_rate = 0.0;
    let mut tx_rate = 0.0;
    let mut delta_rx = 0_u64;
    let mut delta_tx = 0_u64;
    let had_last = g.last.is_some();

    if let Some((last_rx, last_tx, last_at)) = g.last {
        let elapsed = now - last_at;
        if elapsed < MIN_SAMPLE_INTERVAL {
            return g.snapshot.clone();
        }
        let dt = elapsed.max(1e-3);
        if rx >= last_rx && tx >= last_tx {
            delta_rx = rx - last_rx;
            delta_tx = tx - last_tx;
        }
        // Negative delta (counter wraparound / adapter reset) resets deltas to 0.
        rx_rate = delta_rx as f64 / dt;
        tx_rate = delta_tx as f64 / dt;
    }

    let mut used_baseline = false;
    if let Some((base_idx, base_rx, base_tx)) = g.baseline
        && info.index == base_idx
    {
        if rx >= base_rx && tx >= base_tx {
            g.total_rx = rx - base_rx;
            g.total_tx = tx - base_tx;
            used_baseline = true;
        } else {
            g.baseline = None;
        }
    }
    if !used_baseline && had_last {
        g.total_rx = g.total_rx.saturating_add(delta_rx);
        g.total_tx = g.total_tx.saturating_add(delta_tx);
    }

    g.last = Some((rx, tx, now));
    g.snapshot = TrafficSnapshot {
        interface: info.label().to_owned(),
        rx_bytes: rx,
        tx_bytes: tx,
        rx_rate,
        tx_rate,
        total_rx: g.total_rx,
        total_tx: g.total_tx,
        timestamp: now,
    };
    g.snapshot.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_bytes_and_rate() {
        assert_eq!(format_bytes(-5.0), "0 B");
        assert_eq!(format_bytes(512.0), "512 B");
        assert_eq!(format_bytes(1024.0), "1.0 KB");
        assert_eq!(format_bytes(1024.0 * 1024.0 * 2.5), "2.5 MB");
        assert_eq!(format_rate(2048.0), "2.0 KB/s");
    }

    #[test]
    fn sample_rates_totals_and_wraparound() {
        let meter = TrafficMeter::default();
        let nic = |rx: u64, tx: u64| InterfaceInfo {
            name: "eth0".to_owned(),
            index: 7,
            bytes_in: rx,
            bytes_out: tx,
            is_up: true,
            ..Default::default()
        };

        let s1 = meter.sample_with_iface(Some(nic(1000, 500)), 10.0);
        assert_eq!(s1.total_rx, 0);
        assert_eq!(s1.rx_rate, 0.0);

        // Closer than MIN_SAMPLE_INTERVAL: keeps previous snapshot.
        let s_fast = meter.sample_with_iface(Some(nic(9999, 9999)), 10.1);
        assert_eq!(s_fast.total_rx, 0);

        let s2 = meter.sample_with_iface(Some(nic(3000, 1500)), 12.0);
        assert_eq!(s2.total_rx, 2000);
        assert_eq!(s2.total_tx, 1000);
        assert!((s2.rx_rate - 1000.0).abs() < 1e-6);
        assert!((s2.tx_rate - 500.0).abs() < 1e-6);

        // Counter wraparound / reset -> rate 0, totals preserved.
        let s3 = meter.sample_with_iface(Some(nic(100, 50)), 14.0);
        assert_eq!(s3.rx_rate, 0.0);
        assert_eq!(s3.total_rx, 2000);
        assert_eq!(s3.total_tx, 1000);
    }

    #[test]
    fn sync_baseline_restores_session_totals() {
        let meter = TrafficMeter::default();
        {
            let mut g = meter.inner.lock().unwrap();
            g.baseline = Some((7, 1000, 200));
        }
        let nic = InterfaceInfo {
            name: "eth0".to_owned(),
            index: 7,
            bytes_in: 5000,
            bytes_out: 1200,
            is_up: true,
            ..Default::default()
        };
        let s = meter.sample_with_iface(Some(nic), 20.0);
        assert_eq!(s.total_rx, 4000);
        assert_eq!(s.total_tx, 1000);
    }
}
