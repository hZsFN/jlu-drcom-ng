//! Network quality probe using real HTTP GET requests and RFC 3550 jitter.
//!
//! Uses real HTTP GET timing (DNS + connect + TLS + first response byte) rather
//! than ICMP so it remains accurate behind TUN/VPN adapters and requires zero
//! elevated privileges.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use regex::Regex;

pub const DEFAULT_PROBE_TARGETS: &[&str] = &["http://www.baidu.com", "http://www.bing.com"];
pub const HTTP_TIMEOUT_FLOOR_MS: u32 = 3000;
const DEFAULT_HISTORY_WINDOW: usize = 40;
const DEFAULT_SAMPLE_WINDOW: usize = 180;

#[derive(Debug, Clone, PartialEq)]
pub struct PingResult {
    pub target: String,
    pub sent: usize,
    pub received: usize,
    pub rtt_ms: Option<f64>,
    pub timestamp: f64,
    /// Individual round-trip samples in this round (jitter is computed within each round).
    pub rtts: Vec<f64>,
}

impl PingResult {
    pub fn loss_percent(&self) -> f64 {
        if self.sent == 0 {
            return 0.0;
        }
        ((self.sent.saturating_sub(self.received)) as f64 / self.sent as f64) * 100.0
    }

    pub fn ok(&self) -> bool {
        self.received > 0
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProbeSummary {
    pub target: String,
    pub kind: String,
    pub samples: usize,
    pub pings: usize,
    pub rtt_ms: Option<f64>,
    pub loss_percent: Option<f64>,
    pub jitter_ms: Option<f64>,
}

/// Returns `true` if the target starts with `http://` or `https://`.
pub fn is_http_target(target: &str) -> bool {
    let lower = target.trim().to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

/// Validate a probe target (HTTP(S) URL without credentials, or safe hostname/IP).
pub fn is_safe_target(target: &str) -> bool {
    let trimmed = target.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return false;
    }
    if is_http_target(trimmed) {
        let re = Regex::new(r"(?i)^https?://[A-Za-z0-9][A-Za-z0-9._:\-]{0,253}(?:/[^\s]*)?$")
            .expect("valid regex");
        return re.is_match(trimmed);
    }
    let re = Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._:\-]{0,253}$").expect("valid regex");
    re.is_match(trimmed)
}

/// Convert a target (e.g. `www.baidu.com` or `http://www.baidu.com`) into an HTTP URL.
pub fn normalize_target_url(target: &str) -> Option<String> {
    let trimmed = target.trim();
    if !is_safe_target(trimmed) {
        return None;
    }
    if is_http_target(trimmed) {
        Some(trimmed.to_owned())
    } else {
        Some(format!("http://{trimmed}"))
    }
}

/// Short display label: `http://www.baidu.com/` -> `www.baidu.com`.
pub fn short_name(target: &str) -> String {
    let s = target.trim();
    let stripped = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
        .unwrap_or(s)
        .trim_end_matches('/');
    if stripped.is_empty() {
        s.to_owned()
    } else {
        stripped.to_owned()
    }
}

/// Mean absolute difference between consecutive values (RFC 3550 jitter).
pub fn mean_abs_delta(values: &[f64]) -> f64 {
    if values.len() < 2 {
        return 0.0;
    }
    let sum: f64 = values.windows(2).map(|w| (w[1] - w[0]).abs()).sum();
    sum / (values.len() - 1) as f64
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn now_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Rolling history window of probe rounds per target.
#[derive(Debug, Clone)]
pub struct ProbeHistory {
    window: usize,
    sample_window: usize,
    results: BTreeMap<String, Vec<PingResult>>,
    samples: BTreeMap<String, Vec<f64>>,
    order: Vec<String>,
    pub summaries: Vec<ProbeSummary>,
}

impl Default for ProbeHistory {
    fn default() -> Self {
        Self::new(DEFAULT_HISTORY_WINDOW, DEFAULT_SAMPLE_WINDOW)
    }
}

impl ProbeHistory {
    pub fn new(window: usize, sample_window: usize) -> Self {
        Self {
            window: window.max(1),
            sample_window: sample_window.max(1),
            results: BTreeMap::new(),
            samples: BTreeMap::new(),
            order: Vec::new(),
            summaries: Vec::new(),
        }
    }

    pub fn add(&mut self, result: PingResult) {
        let key = result.target.clone();
        if !self.order.contains(&key) {
            self.order.push(key.clone());
        }
        let bucket = self.results.entry(key.clone()).or_default();
        let rtts = result.rtts.clone();
        bucket.push(result);
        if bucket.len() > self.window {
            let drop_n = bucket.len() - self.window;
            bucket.drain(0..drop_n);
        }

        let s_bucket = self.samples.entry(key).or_default();
        s_bucket.extend(rtts);
        if s_bucket.len() > self.sample_window {
            let drop_n = s_bucket.len() - self.sample_window;
            s_bucket.drain(0..drop_n);
        }
        self.summaries = self.all_summaries();
    }

    pub fn targets(&self) -> Vec<String> {
        self.order.clone()
    }

    pub fn summary(&self, target: &str) -> ProbeSummary {
        let kind = "http".to_owned();
        let Some(bucket) = self.results.get(target).filter(|b| !b.is_empty()) else {
            return ProbeSummary {
                target: target.to_owned(),
                kind,
                ..Default::default()
            };
        };
        let samples = self.samples.get(target).map(Vec::as_slice).unwrap_or(&[]);
        let sent: usize = bucket.iter().map(|r| r.sent).sum();
        let received: usize = bucket.iter().map(|r| r.received).sum();
        let loss = if sent > 0 {
            ((sent.saturating_sub(received)) as f64 / sent as f64) * 100.0
        } else {
            0.0
        };

        let round_jitters: Vec<f64> = bucket
            .iter()
            .filter(|r| r.rtts.len() >= 2)
            .map(|r| mean_abs_delta(&r.rtts))
            .collect();
        let jitter = if round_jitters.is_empty() {
            None
        } else {
            Some(round1(
                round_jitters.iter().sum::<f64>() / round_jitters.len() as f64,
            ))
        };
        let rtt_ms = if samples.is_empty() {
            None
        } else {
            Some(round1(samples.iter().sum::<f64>() / samples.len() as f64))
        };

        ProbeSummary {
            target: target.to_owned(),
            kind,
            samples: bucket.len(),
            pings: samples.len(),
            rtt_ms,
            loss_percent: Some(round1(loss)),
            jitter_ms: jitter,
        }
    }

    pub fn all_summaries(&self) -> Vec<ProbeSummary> {
        self.order.iter().map(|t| self.summary(t)).collect()
    }

    /// Combined dashboard summary prioritizing HTTP internet targets.
    pub fn display_summary(&self) -> ProbeSummary {
        if self.order.is_empty() {
            return ProbeSummary {
                target: "—".to_owned(),
                kind: "http".to_owned(),
                ..Default::default()
            };
        }
        let internet: Vec<&String> = self.order.iter().filter(|t| is_http_target(t)).collect();
        let source_list: Vec<&String> = if internet.is_empty() {
            self.order.iter().collect()
        } else {
            internet
        };
        let picks: Vec<&String> = source_list
            .into_iter()
            .filter(|t| self.results.get(*t).is_some_and(|b| !b.is_empty()))
            .collect();
        if picks.is_empty() {
            return self.summary(&self.order[0]);
        }
        if picks.len() == 1 {
            return self.summary(picks[0]);
        }

        let summaries: Vec<ProbeSummary> = picks.iter().map(|t| self.summary(t)).collect();
        let live: Vec<&ProbeSummary> = summaries.iter().filter(|s| s.rtt_ms.is_some()).collect();
        if live.is_empty() {
            return summaries[0].clone();
        }

        let avg_rtt = live.iter().filter_map(|s| s.rtt_ms).sum::<f64>() / live.len() as f64;
        let total_sent: usize = picks
            .iter()
            .filter_map(|t| self.results.get(*t))
            .flatten()
            .map(|r| r.sent)
            .sum();
        let total_recv: usize = picks
            .iter()
            .filter_map(|t| self.results.get(*t))
            .flatten()
            .map(|r| r.received)
            .sum();
        let loss = if total_sent > 0 {
            ((total_sent.saturating_sub(total_recv)) as f64 / total_sent as f64) * 100.0
        } else {
            0.0
        };
        let jitters: Vec<f64> = live.iter().filter_map(|s| s.jitter_ms).collect();
        let avg_jitter = if jitters.is_empty() {
            None
        } else {
            Some(round1(jitters.iter().sum::<f64>() / jitters.len() as f64))
        };

        ProbeSummary {
            target: live
                .iter()
                .map(|s| short_name(&s.target))
                .collect::<Vec<_>>()
                .join(", "),
            kind: live[0].kind.clone(),
            samples: summaries.iter().map(|s| s.samples).sum(),
            pings: summaries.iter().map(|s| s.pings).sum(),
            rtt_ms: Some(round1(avg_rtt)),
            loss_percent: Some(round1(loss)),
            jitter_ms: avg_jitter,
        }
    }

    /// Drop history for targets no longer configured.
    pub fn retain_targets(&mut self, targets: &[String]) {
        let keep: BTreeSet<&str> = targets.iter().map(String::as_str).collect();
        self.results.retain(|k, _| keep.contains(k.as_str()));
        self.samples.retain(|k, _| keep.contains(k.as_str()));
        self.order.retain(|k| keep.contains(k.as_str()));
        self.summaries = self.all_summaries();
    }

    pub fn clear(&mut self) {
        self.results.clear();
        self.samples.clear();
        self.order.clear();
        self.summaries.clear();
    }
}

fn http_request_once(url: &str, timeout_ms: u32) -> Option<f64> {
    let timeout = Duration::from_millis(timeout_ms.max(50) as u64);
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .http_status_as_error(false)
        .max_redirects(3)
        .build()
        .new_agent();
    let started = Instant::now();
    let resp = agent
        .get(url)
        .header("User-Agent", "Mozilla/5.0 (compatible; JLU-DrCOM-NG)")
        .header("Accept", "*/*")
        .header("Connection", "close")
        .call()
        .ok()?;
    let mut byte = [0_u8; 1];
    let _ = resp.into_body().into_reader().read(&mut byte);
    Some(started.elapsed().as_secs_f64() * 1000.0)
}

/// Probe `target` via real HTTP GET requests (never ICMP).
pub fn probe_once(target: &str, count: usize, timeout_ms: u32) -> PingResult {
    let count = count.max(1);
    let Some(url) = normalize_target_url(target) else {
        return PingResult {
            target: target.to_owned(),
            sent: count,
            received: 0,
            rtt_ms: None,
            timestamp: now_unix_secs(),
            rtts: Vec::new(),
        };
    };
    let effective_timeout = timeout_ms.max(HTTP_TIMEOUT_FLOOR_MS);
    let mut rtts = Vec::with_capacity(count);
    for _ in 0..count {
        if let Some(ms) = http_request_once(&url, effective_timeout) {
            rtts.push(ms);
        }
    }
    let avg = if rtts.is_empty() {
        None
    } else {
        Some(rtts.iter().sum::<f64>() / rtts.len() as f64)
    };
    PingResult {
        target: target.to_owned(),
        sent: count,
        received: rtts.len(),
        rtt_ms: avg,
        timestamp: now_unix_secs(),
        rtts,
    }
}

#[derive(Debug, Clone)]
struct ProbeRuntimeConfig {
    enabled: bool,
    targets: Vec<String>,
    interval_secs: f64,
    timeout_ms: u32,
    only_when_offline: bool,
}

type OnlineFn = Arc<dyn Fn() -> bool + Send + Sync>;
type ResultFn = Arc<dyn Fn(&PingResult, &ProbeSummary) + Send + Sync>;

/// Thread-safe background HTTP latency/loss/jitter prober with live target hot-reload.
pub struct NetworkProbe {
    cfg: Arc<Mutex<ProbeRuntimeConfig>>,
    history: Arc<Mutex<ProbeHistory>>,
    stop_flag: Arc<AtomicBool>,
    online_fn: Arc<Mutex<OnlineFn>>,
    on_result: Arc<Mutex<Option<ResultFn>>>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl NetworkProbe {
    pub fn new(
        enabled: bool,
        targets: Vec<String>,
        interval_secs: f64,
        timeout_ms: u32,
        only_when_offline: bool,
    ) -> Self {
        let initial_targets = if targets.is_empty() {
            DEFAULT_PROBE_TARGETS.iter().map(|&s| s.to_owned()).collect()
        } else {
            targets
        };
        Self {
            cfg: Arc::new(Mutex::new(ProbeRuntimeConfig {
                enabled,
                targets: initial_targets,
                interval_secs: interval_secs.max(5.0),
                timeout_ms: timeout_ms.max(HTTP_TIMEOUT_FLOOR_MS),
                only_when_offline,
            })),
            history: Arc::new(Mutex::new(ProbeHistory::default())),
            stop_flag: Arc::new(AtomicBool::new(false)),
            online_fn: Arc::new(Mutex::new(Arc::new(|| false))),
            on_result: Arc::new(Mutex::new(None)),
            handle: Mutex::new(None),
        }
    }

    pub fn set_online_predicate<F>(&self, pred: F)
    where
        F: Fn() -> bool + Send + Sync + 'static,
    {
        if let Ok(mut guard) = self.online_fn.lock() {
            *guard = Arc::new(pred);
        }
    }

    pub fn set_on_result<F>(&self, cb: F)
    where
        F: Fn(&PingResult, &ProbeSummary) + Send + Sync + 'static,
    {
        if let Ok(mut guard) = self.on_result.lock() {
            *guard = Some(Arc::new(cb));
        }
    }

    /// Hot-reload probe settings without restarting the background thread.
    pub fn update_config(
        &self,
        enabled: bool,
        targets: Vec<String>,
        interval_secs: f64,
        timeout_ms: u32,
        only_when_offline: bool,
    ) {
        let next_targets = if targets.is_empty() {
            DEFAULT_PROBE_TARGETS.iter().map(|&s| s.to_owned()).collect()
        } else {
            targets
        };
        if let Ok(mut cfg) = self.cfg.lock() {
            cfg.enabled = enabled;
            cfg.targets = next_targets.clone();
            cfg.interval_secs = interval_secs.max(5.0);
            cfg.timeout_ms = timeout_ms.max(HTTP_TIMEOUT_FLOOR_MS);
            cfg.only_when_offline = only_when_offline;
        }
        if let Ok(mut hist) = self.history.lock() {
            hist.retain_targets(&next_targets);
        }
    }

    pub fn display_summary(&self) -> ProbeSummary {
        self.history
            .lock()
            .map(|h| h.display_summary())
            .unwrap_or_default()
    }

    pub fn all_summaries(&self) -> Vec<ProbeSummary> {
        self.history
            .lock()
            .map(|h| h.all_summaries())
            .unwrap_or_default()
    }

    pub fn start(&self) {
        let Ok(mut guard) = self.handle.lock() else {
            return;
        };
        if guard.is_some() {
            return;
        }
        self.stop_flag.store(false, Ordering::SeqCst);
        let cfg = Arc::clone(&self.cfg);
        let history = Arc::clone(&self.history);
        let stop = Arc::clone(&self.stop_flag);
        let online_fn = Arc::clone(&self.online_fn);
        let on_result = Arc::clone(&self.on_result);

        let jh = thread::Builder::new()
            .name("drcom-probe".to_owned())
            .spawn(move || {
                // Stagger first probe so it does not compete with login.
                if sleep_interruptible(Duration::from_secs(3), &stop) {
                    return;
                }
                // Throwaway warm-up so DNS/TLS setup does not pollute jitter.
                let init_cfg = cfg.lock().ok().map(|c| c.clone());
                if let Some(c) = init_cfg
                    && c.enabled
                {
                    for t in &c.targets {
                        if stop.load(Ordering::SeqCst) {
                            return;
                        }
                        let _ = probe_once(t, 1, c.timeout_ms);
                    }
                }
                while !stop.load(Ordering::SeqCst) {
                    let snapshot = cfg.lock().ok().map(|c| c.clone());
                    let Some(c) = snapshot else {
                        break;
                    };
                    if c.enabled {
                        let is_online = online_fn.lock().ok().map(|f| f()).unwrap_or(false);
                        if !(c.only_when_offline && is_online) {
                            run_probe_round(&c.targets, c.timeout_ms, &stop, &history, &on_result);
                        }
                    }
                    if sleep_interruptible(Duration::from_secs_f64(c.interval_secs.max(5.0)), &stop)
                    {
                        break;
                    }
                }
            })
            .ok();
        *guard = jh;
    }

    pub fn stop(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Ok(mut guard) = self.handle.lock() {
            let _ = guard.take();
        }
    }

    /// Run one immediate probe round (all configured targets or one specific target).
    pub fn probe_now(&self, single_target: Option<&str>) -> Vec<PingResult> {
        let (targets, timeout_ms) = match self.cfg.lock() {
            Ok(c) => {
                let ts = match single_target {
                    Some(t) => vec![t.to_owned()],
                    None => c.targets.clone(),
                };
                (ts, c.timeout_ms)
            }
            Err(_) => return Vec::new(),
        };
        run_probe_round(&targets, timeout_ms, &self.stop_flag, &self.history, &self.on_result)
    }
}

fn run_probe_round(
    targets: &[String],
    timeout_ms: u32,
    stop: &AtomicBool,
    history: &Arc<Mutex<ProbeHistory>>,
    on_result: &Arc<Mutex<Option<ResultFn>>>,
) -> Vec<PingResult> {
    let mut out = Vec::with_capacity(targets.len());
    for target in targets {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let res = probe_once(target, 3, timeout_ms);
        let summary = if let Ok(mut h) = history.lock() {
            h.add(res.clone());
            h.display_summary()
        } else {
            ProbeSummary::default()
        };
        if let Ok(guard) = on_result.lock()
            && let Some(cb) = guard.as_ref()
        {
            cb(&res, &summary);
        }
        out.push(res);
    }
    out
}

fn sleep_interruptible(dur: Duration, stop: &AtomicBool) -> bool {
    let step = Duration::from_millis(200);
    let mut elapsed = Duration::ZERO;
    while elapsed < dur {
        if stop.load(Ordering::SeqCst) {
            return true;
        }
        let wait = (dur - elapsed).min(step);
        thread::sleep(wait);
        elapsed += wait;
    }
    stop.load(Ordering::SeqCst)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3550_jitter_mean_abs_delta() {
        assert_eq!(mean_abs_delta(&[]), 0.0);
        assert_eq!(mean_abs_delta(&[10.0]), 0.0);
        // |15-10| + |12-15| + |20-12| = 5 + 3 + 8 = 16 / 3
        let j = mean_abs_delta(&[10.0, 15.0, 12.0, 20.0]);
        assert!((j - 16.0 / 3.0).abs() < 1e-9);
    }

    #[test]
    fn target_safety_and_short_name() {
        assert!(is_safe_target("http://www.baidu.com"));
        assert!(is_safe_target("https://www.bing.com/"));
        assert!(is_safe_target("10.100.61.3"));
        assert!(!is_safe_target("-f"));
        assert!(!is_safe_target("ftp://example.com"));
        assert!(!is_safe_target("http://user:pass@example.com"));
        assert_eq!(short_name("http://www.baidu.com/"), "www.baidu.com");
        assert_eq!(short_name("https://www.bing.com"), "www.bing.com");
    }

    #[test]
    fn history_summary_and_display_summary() {
        let mut h = ProbeHistory::new(40, 180);
        h.add(PingResult {
            target: "http://www.baidu.com".to_owned(),
            sent: 3,
            received: 3,
            rtt_ms: Some(20.0),
            timestamp: 1.0,
            rtts: vec![18.0, 20.0, 22.0], // jitter = 2.0
        });
        h.add(PingResult {
            target: "http://www.bing.com".to_owned(),
            sent: 3,
            received: 2,
            rtt_ms: Some(40.0),
            timestamp: 2.0,
            rtts: vec![36.0, 44.0], // jitter = 8.0
        });

        let s_baidu = h.summary("http://www.baidu.com");
        assert_eq!(s_baidu.rtt_ms, Some(20.0));
        assert_eq!(s_baidu.jitter_ms, Some(2.0));
        assert_eq!(s_baidu.loss_percent, Some(0.0));

        let disp = h.display_summary();
        assert_eq!(disp.target, "www.baidu.com, www.bing.com");
        assert_eq!(disp.rtt_ms, Some(30.0));
        assert_eq!(disp.jitter_ms, Some(5.0));
        // 1 lost out of 6 = 16.7%
        assert_eq!(disp.loss_percent, Some(16.7));

        h.retain_targets(&["http://www.baidu.com".to_owned()]);
        assert_eq!(h.targets(), vec!["http://www.baidu.com"]);
    }

    #[test]
    fn jitter_is_computed_within_rounds_not_across() {
        let mut h = ProbeHistory::default();
        // Round 1: flat 10ms
        h.add(PingResult {
            target: "http://a.test".to_owned(),
            sent: 2,
            received: 2,
            rtt_ms: Some(10.0),
            timestamp: 1.0,
            rtts: vec![10.0, 10.0],
        });
        // Round 2: flat 100ms (a minute later)
        h.add(PingResult {
            target: "http://a.test".to_owned(),
            sent: 2,
            received: 2,
            rtt_ms: Some(100.0),
            timestamp: 61.0,
            rtts: vec![100.0, 100.0],
        });
        // Within-round jitter is 0.0, NOT 45.0!
        assert_eq!(h.summary("http://a.test").jitter_ms, Some(0.0));
    }
}
