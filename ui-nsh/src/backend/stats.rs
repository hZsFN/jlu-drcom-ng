//! Session uptime and disconnect statistics (`stats.json`).
//!
//! 100% compatible with `drcom/stats.py`:
//! - Atomic write (`stats.json.tmp` -> rename).
//! - Daily buckets keyed by local ISO date (`YYYY-MM-DD`).
//! - `native_session` tracking to avoid double-counting across GUI restarts.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{Duration, Local};
use serde::{Deserialize, Serialize};

pub const CHECKPOINT_INTERVAL: f64 = 60.0;

fn now_epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn today_key() -> String {
    Local::now().format("%Y-%m-%d").to_string()
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DayStats {
    #[serde(default)]
    pub online_seconds: f64,
    #[serde(default)]
    pub drops: u64,
    #[serde(default)]
    pub sessions: u64,
    #[serde(default)]
    pub login_failures: u64,
    #[serde(default)]
    pub bytes_rx: u64,
    #[serde(default)]
    pub bytes_tx: u64,
    #[serde(default)]
    pub longest_session: f64,
    #[serde(default)]
    pub first_online_at: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Totals {
    #[serde(default)]
    pub online_seconds: f64,
    #[serde(default)]
    pub drops: u64,
    #[serde(default)]
    pub sessions: u64,
    #[serde(default)]
    pub login_failures: u64,
    #[serde(default)]
    pub bytes_rx: u64,
    #[serde(default)]
    pub bytes_tx: u64,
    #[serde(default)]
    pub longest_session: f64,
    #[serde(default)]
    pub last_online_at: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct NativeSessionRecord {
    id: u64,
    online_since: f64,
    flushed_at: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StatsFile {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    daily: BTreeMap<String, DayStats>,
    #[serde(default)]
    totals: Totals,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    native_session: Option<NativeSessionRecord>,
}

fn default_version() -> u32 {
    1
}

impl Default for StatsFile {
    fn default() -> Self {
        Self {
            version: 1,
            daily: BTreeMap::new(),
            totals: Totals::default(),
            native_session: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct StatsSummary {
    pub today_seconds: f64,
    pub today_drops: u64,
    pub today_sessions: u64,
    pub today_login_failures: u64,
    pub week_seconds: f64,
    pub total_seconds: f64,
    pub total_drops: u64,
    pub total_sessions: u64,
    pub longest_session: f64,
    pub bytes_rx: u64,
    pub bytes_tx: u64,
}

struct StatsInner {
    file: StatsFile,
    session_start: Option<f64>,
    last_checkpoint: f64,
}

pub struct StatsStore {
    pub path: PathBuf,
    keep_days: i64,
    inner: Mutex<StatsInner>,
}

impl StatsStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self::with_keep_days(path, 120)
    }

    pub fn with_keep_days(path: impl Into<PathBuf>, keep_days: i64) -> Self {
        let path = path.into();
        let file = fs::read_to_string(&path)
            .ok()
            .and_then(|t| serde_json::from_str::<StatsFile>(&t).ok())
            .unwrap_or_default();
        Self {
            path,
            keep_days,
            inner: Mutex::new(StatsInner {
                file,
                session_start: None,
                last_checkpoint: 0.0,
            }),
        }
    }

    fn save_snapshot(&self, snapshot: &StatsFile) {
        if let Some(parent) = self.path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let mut rounded = snapshot.clone();
        for day in rounded.daily.values_mut() {
            day.online_seconds = round1(day.online_seconds);
            day.longest_session = round1(day.longest_session);
        }
        rounded.totals.online_seconds = round1(rounded.totals.online_seconds);
        rounded.totals.longest_session = round1(rounded.totals.longest_session);
        if let Ok(json) = serde_json::to_string_pretty(&rounded) {
            let tmp = self.path.with_extension("json.tmp");
            if fs::write(&tmp, json.as_bytes()).is_ok() {
                let _ = fs::rename(&tmp, &self.path);
            }
        }
    }

    pub fn save(&self) {
        let snapshot = self.inner.lock().ok().map(|g| g.file.clone());
        if let Some(snap) = snapshot {
            self.save_snapshot(&snap);
        }
    }

    pub fn sync_native_session(&self, session_id: u64, online_since: f64) -> bool {
        let (opened_new, snap) = {
            let Ok(mut g) = self.inner.lock() else {
                return false;
            };
            let now = now_epoch();
            let start = if online_since > 0.0 {
                online_since.min(now)
            } else {
                now
            };
            let key = today_key();
            let same_session = g
                .file
                .native_session
                .as_ref()
                .map(|s| s.id == session_id && (s.online_since - start).abs() < 5.0)
                .unwrap_or(false);

            let opened_new = if same_session {
                let flushed = g
                    .file
                    .native_session
                    .as_ref()
                    .map(|s| s.flushed_at)
                    .unwrap_or(start);
                let gap = (now - flushed.max(start)).max(0.0);
                let duration = (now - start).max(0.0);
                let day = g.file.daily.entry(key).or_default();
                day.online_seconds += gap;
                day.longest_session = day.longest_session.max(duration);
                g.file.totals.online_seconds += gap;
                g.file.totals.longest_session = g.file.totals.longest_session.max(duration);
                false
            } else {
                let already = (now - start).max(0.0);
                let day = g.file.daily.entry(key).or_default();
                day.sessions += 1;
                if day.first_online_at.is_none() {
                    day.first_online_at = Some(start);
                }
                day.online_seconds += already;
                day.longest_session = day.longest_session.max(already);
                g.file.totals.sessions += 1;
                g.file.totals.last_online_at = Some(start);
                g.file.totals.online_seconds += already;
                g.file.totals.longest_session = g.file.totals.longest_session.max(already);
                true
            };
            g.session_start = Some(start);
            g.last_checkpoint = now;
            g.file.native_session = Some(NativeSessionRecord {
                id: session_id,
                online_since: start,
                flushed_at: now,
            });
            (opened_new, g.file.clone())
        };
        self.save_snapshot(&snap);
        opened_new
    }

    pub fn close_session(&self, drop: bool) -> f64 {
        let (dur, snap) = {
            let Ok(mut g) = self.inner.lock() else {
                return 0.0;
            };
            let Some(start) = g.session_start else {
                g.file.native_session = None;
                return 0.0;
            };
            let now = now_epoch();
            let duration = (now - start).max(0.0);
            let anchor = if g.last_checkpoint > 0.0 {
                g.last_checkpoint
            } else {
                start
            };
            let unflushed = (now - anchor).max(0.0);
            let day = g.file.daily.entry(today_key()).or_default();
            day.online_seconds += unflushed;
            day.longest_session = day.longest_session.max(duration);
            if drop {
                day.drops += 1;
            }
            g.file.totals.online_seconds += unflushed;
            g.file.totals.longest_session = g.file.totals.longest_session.max(duration);
            if drop {
                g.file.totals.drops += 1;
            }
            g.session_start = None;
            g.last_checkpoint = 0.0;
            g.file.native_session = None;
            (duration, g.file.clone())
        };
        self.save_snapshot(&snap);
        dur
    }

    pub fn note_login_failure(&self) {
        let snap = {
            let Ok(mut g) = self.inner.lock() else {
                return;
            };
            g.file.daily.entry(today_key()).or_default().login_failures += 1;
            g.file.totals.login_failures += 1;
            g.file.clone()
        };
        self.save_snapshot(&snap);
    }

    pub fn checkpoint(&self, force: bool) {
        let snap = {
            let Ok(mut g) = self.inner.lock() else {
                return;
            };
            let Some(start) = g.session_start else {
                return;
            };
            let now = now_epoch();
            if !force && now - g.last_checkpoint < CHECKPOINT_INTERVAL {
                return;
            }
            let elapsed = (now - g.last_checkpoint).max(0.0);
            g.last_checkpoint = now;
            let day = g.file.daily.entry(today_key()).or_default();
            day.online_seconds += elapsed;
            let total_dur = (now - start).max(0.0);
            day.longest_session = day.longest_session.max(total_dur);
            g.file.totals.online_seconds += elapsed;
            g.file.totals.longest_session = g.file.totals.longest_session.max(total_dur);
            if let Some(ns) = g.file.native_session.as_mut() {
                ns.flushed_at = now;
            }
            g.file.clone()
        };
        self.save_snapshot(&snap);
    }

    pub fn prune(&self) {
        if self.keep_days <= 0 {
            return;
        }
        let cutoff = (Local::now() - Duration::days(self.keep_days))
            .format("%Y-%m-%d")
            .to_string();
        let snap = {
            let Ok(mut g) = self.inner.lock() else {
                return;
            };
            let before = g.file.daily.len();
            g.file.daily.retain(|k, _| k.as_str() >= cutoff.as_str());
            if g.file.daily.len() != before {
                Some(g.file.clone())
            } else {
                None
            }
        };
        if let Some(s) = snap {
            self.save_snapshot(&s);
        }
    }

    pub fn summary(&self) -> StatsSummary {
        let Ok(g) = self.inner.lock() else {
            return StatsSummary::default();
        };
        let today = today_key();
        let today_stats = g.file.daily.get(&today).cloned().unwrap_or_default();
        let unflushed = match g.session_start {
            Some(start) => {
                let anchor = if g.last_checkpoint > 0.0 {
                    g.last_checkpoint
                } else {
                    start
                };
                (now_epoch() - anchor).max(0.0)
            }
            None => 0.0,
        };
        let now = Local::now();
        let mut week_secs = 0.0;
        for offset in 0..7 {
            let key = (now - Duration::days(offset)).format("%Y-%m-%d").to_string();
            if let Some(d) = g.file.daily.get(&key) {
                week_secs += d.online_seconds;
            }
        }
        StatsSummary {
            today_seconds: round1(today_stats.online_seconds + unflushed),
            today_drops: today_stats.drops,
            today_sessions: today_stats.sessions,
            today_login_failures: today_stats.login_failures,
            week_seconds: round1(week_secs + unflushed),
            total_seconds: round1(g.file.totals.online_seconds + unflushed),
            total_drops: g.file.totals.drops,
            total_sessions: g.file.totals.sessions,
            longest_session: round1(g.file.totals.longest_session),
            bytes_rx: g.file.totals.bytes_rx,
            bytes_tx: g.file.totals.bytes_tx,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stats_sync_checkpoint_and_reopen_no_double_count() {
        let path = std::env::temp_dir().join(format!("drcom_stats_test_{}.json", std::process::id()));
        let _ = fs::remove_file(&path);
        let store = StatsStore::new(&path);
        let started = now_epoch() - 30.0;
        assert!(store.sync_native_session(7, started));
        let sum1 = store.summary();
        assert_eq!(sum1.today_sessions, 1);
        assert!(sum1.today_seconds >= 29.0);

        // Re-open same session_id -> must NOT increment sessions
        let store2 = StatsStore::new(&path);
        assert!(!store2.sync_native_session(7, started));
        assert_eq!(store2.summary().today_sessions, 1);

        // Close with drop=true
        store2.close_session(true);
        let sum3 = store2.summary();
        assert_eq!(sum3.today_drops, 1);
        assert_eq!(sum3.total_drops, 1);
        let _ = fs::remove_file(&path);
    }
}
