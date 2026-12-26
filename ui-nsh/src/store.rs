//! Central reactive application store (`Copy` handle provided via context).
//!
//! All UI components capture `Store` at build time with `use_context::<Store>()`.
//! Never call `use_context` inside event listeners or async tasks.

use std::path::PathBuf;
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use nsh_core::prelude::*;

use crate::backend::config::{
    self, Account, AppConfig, CLOSE_ACTIONS, ConfigStore, close_action_label, default_data_dir,
    default_probe_targets, migrate_legacy_data_dir, resolve_api_port, spawn_disabled_by_env,
};
use crate::backend::daemon::{self, DaemonStatus, EngineState};
use crate::backend::logbus::LogBus;
use crate::backend::netprobe::{NetworkProbe, ProbeSummary};
use crate::backend::notify::{self, NotifyEvent};
use crate::backend::stats::StatsStore;
use crate::backend::statusapi::{StatusApiProvider, StatusServer, StatusWriter};
use crate::backend::updater::{self, ReleaseInfo};
use crate::backend::{self, APP_VERSION, GUIDE_URL, autostart, binding, netiface, selfcheck};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tab {
    #[default]
    Dashboard,
    Logs,
    Account,
    Settings,
    About,
}

impl Tab {
    pub const ALL: [Tab; 5] = [
        Tab::Dashboard,
        Tab::Logs,
        Tab::Account,
        Tab::Settings,
        Tab::About,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Tab::Dashboard => "状态",
            Tab::Logs => "日志",
            Tab::Account => "账号",
            Tab::Settings => "设置",
            Tab::About => "关于",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Tab::Dashboard => "dashboard",
            Tab::Logs => "logs",
            Tab::Account => "account",
            Tab::Settings => "settings",
            Tab::About => "about",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogRow {
    pub seq: u64,
    pub clock: SharedString,
    pub level: SharedString,
    pub message: SharedString,
    pub is_packet: bool,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct HudMetrics {
    pub state: EngineState,
    pub online: bool,
    pub rtt_ms: Option<f64>,
    pub jitter_ms: Option<f64>,
    pub loss_pct: Option<f64>,
    pub rx_rate: f64,
    pub tx_rate: f64,
    pub session_rx: u64,
    pub session_tx: u64,
    pub uptime_secs: f64,
    pub keepalive_phase: f64,
    pub keepalive_interval: f64,
    pub ip: SharedString,
    pub account_masked: SharedString,
    pub today_drops: u64,
    pub status_detail: SharedString,
    pub probe_target: SharedString,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct StatsView {
    pub today_seconds: f64,
    pub week_seconds: f64,
    pub total_seconds: f64,
    pub today_drops: u64,
    pub total_drops: u64,
    pub today_sessions: u64,
    pub session_rx: u64,
    pub session_tx: u64,
    pub rx_rate: f64,
    pub tx_rate: f64,
    pub rtt_ms: Option<f64>,
    pub jitter_ms: Option<f64>,
    pub loss_pct: Option<f64>,
    pub probe_target: SharedString,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ModalKind {
    Text {
        title: SharedString,
        body: SharedString,
    },
    Markdown {
        title: SharedString,
        markdown: SharedString,
        guide_url: SharedString,
    },
    ClosePrompt,
    Update {
        info: ReleaseInfo,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToastMessage {
    pub id: u64,
    pub text: SharedString,
    pub ok: bool,
}

/// Messages sent from the daemon poll worker thread to the engine-thread UI loop.
enum BgUpdate {
    Status {
        status: DaemonStatus,
        was_online: bool,
        session_changed: bool,
        keepalive_interval: f64,
    },
    CoreGone {
        detail: String,
        intentional: bool,
    },
    SelfCheckDone {
        text: String,
    },
    ProbeResult {
        summary: ProbeSummary,
    },
    UpdateProgress {
        fraction: Option<f64>,
        text: String,
    },
    UpdateReadyExit {
        message: String,
    },
    StartPoller,
}

/// Thread-safe backend runtime held inside `Stored<Arc<BackendRuntime>>`.
pub struct BackendRuntime {
    pub data_dir: PathBuf,
    pub config_path: PathBuf,
    pub api_port: u16,
    pub allow_spawn: bool,
    pub config_store: Mutex<ConfigStore>,
    pub log_bus: Arc<LogBus>,
    pub stats: Arc<StatsStore>,
    pub probe: Arc<NetworkProbe>,
    pub status_writer: Mutex<StatusWriter>,
    pub status_server: Mutex<Option<StatusServer>>,
    pub last_status: Mutex<Option<DaemonStatus>>,
    pub daemon_child: Mutex<Option<Child>>,
    pub poller_stop: Mutex<Arc<AtomicBool>>,
    tx: Mutex<Option<mpsc::Sender<BgUpdate>>>,
    pub last_log_seq: Mutex<u64>,
    pub last_nic_sample: Mutex<Option<(u64, u64, Instant)>>,
    pub last_traffic_rate: Mutex<(f64, f64)>,
    pub last_checkpoint: Mutex<Instant>,
    pub last_status_write: Mutex<Instant>,
    pub bind_port: Mutex<u16>,
    pub online_atomic: Arc<AtomicBool>,
    pub exit_on_intentional_core_gone: AtomicBool,
    pub start_workers: bool,
}

struct StoreApiProvider {
    rt: Arc<BackendRuntime>,
}

impl StatusApiProvider for StoreApiProvider {
    fn status_payload(&self) -> serde_json::Value {
        let st = self.rt.last_status.lock().ok().and_then(|g| g.clone());
        let sum = self.rt.stats.summary();
        let probe = self.rt.probe.all_summaries();
        let (rx_rate, tx_rate) = self.rt.last_traffic_rate.lock().map(|g| *g).unwrap_or((0.0, 0.0));
        serde_json::json!({
            "app": "JLU-DrCOM-NG",
            "version": APP_VERSION,
            "state": st.as_ref().map(|s| s.state.as_str()).unwrap_or("idle"),
            "online": st.as_ref().map(|s| s.online).unwrap_or(false),
            "ip": st.as_ref().map(|s| s.ip.as_str()).unwrap_or(""),
            "account": st.as_ref().map(|s| s.account.as_str()).unwrap_or(""),
            "server": st.as_ref().map(|s| s.server.as_str()).unwrap_or(""),
            "uptime_seconds": st.as_ref().map(|s| s.uptime_seconds).unwrap_or(0.0),
            "stats": {
                "today_seconds": sum.today_seconds,
                "today_drops": sum.today_drops,
                "today_sessions": sum.today_sessions,
                "week_seconds": sum.week_seconds,
                "total_seconds": sum.total_seconds,
                "total_drops": sum.total_drops,
            },
            "traffic": {
                "rx_rate": rx_rate,
                "tx_rate": tx_rate,
                "session_rx": st.as_ref().map(|s| s.session_rx).unwrap_or(0),
                "session_tx": st.as_ref().map(|s| s.session_tx).unwrap_or(0),
            },
            "quality": probe.into_iter().map(|p| serde_json::json!({
                "target": p.target,
                "kind": p.kind,
                "rtt_ms": p.rtt_ms,
                "loss_percent": p.loss_percent,
                "jitter_ms": p.jitter_ms,
            })).collect::<Vec<_>>(),
        })
    }

    fn logs_lines(&self) -> Vec<String> {
        self.rt
            .log_bus
            .snapshot()
            .into_iter()
            .rev()
            .take(100)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .map(|e| format!("{} {} {}", e.clock, e.level, e.message))
            .collect()
    }

    fn diagnostics_payload(&self) -> serde_json::Value {
        let port = self.rt.bind_port.lock().map(|g| *g).unwrap_or(61440);
        let err = binding::probe_bind(port, "0.0.0.0");
        serde_json::json!({
            "bind_port": port,
            "bind_free": err.is_none(),
            "bind_error_code": err.unwrap_or(0),
        })
    }

    fn request_login(&self) {
        let _ = daemon::post_login(self.rt.api_port, &self.rt.config_path);
    }

    fn request_logout(&self) {
        let _ = daemon::post_logout(self.rt.api_port, &self.rt.config_path);
    }

    fn request_reconnect(&self) {
        let _ = daemon::post_reconnect(self.rt.api_port, &self.rt.config_path);
    }

    fn probe_now(&self) -> serde_json::Value {
        let results = self.rt.probe.probe_now(None);
        serde_json::json!(results.into_iter().map(|r| serde_json::json!({
            "target": r.target,
            "sent": r.sent,
            "received": r.received,
            "rtt_ms": r.rtt_ms,
        })).collect::<Vec<_>>())
    }
}

/// Reactive application store handle (`Copy`).
#[derive(Clone, Copy)]
pub struct Store {
    pub active_tab: Signal<Tab>,
    pub clock_text: Signal<SharedString>,
    pub config: Signal<AppConfig>,

    pub engine_state: Signal<EngineState>,
    pub online: Signal<bool>,
    pub ip: Signal<SharedString>,
    pub local_ip: Signal<SharedString>,
    pub uptime_seconds: Signal<f64>,
    pub keepalive_phase: Signal<f64>,
    pub last_error: Signal<SharedString>,
    pub last_advice: Signal<SharedString>,
    pub last_reason: Signal<SharedString>,
    pub consecutive_failures: Signal<u32>,

    pub native_core_active: Signal<bool>,
    pub native_tray_active: Signal<bool>,
    pub daemon_present: Signal<bool>,
    pub autostart_enabled: Signal<bool>,

    pub api_running: Signal<bool>,
    pub api_token: Signal<SharedString>,

    pub data_dir_str: Signal<SharedString>,
    pub log_file_str: Signal<SharedString>,
    pub status_file_str: Signal<SharedString>,
    pub credential_note: Signal<SharedString>,

    pub hud_metrics: Signal<HudMetrics>,
    pub stats_view: Signal<StatsView>,

    pub logs: Signal<Vec<LogRow>>,
    pub log_paused: Signal<bool>,
    pub pending_log_count: Signal<u64>,

    pub modal: Signal<Option<ModalKind>>,
    pub toast: Signal<Option<ToastMessage>>,
    toast_seq: Stored<u64>,

    pub available_update: Signal<Option<ReleaseInfo>>,
    pub update_status_text: Signal<SharedString>,
    pub update_progress: Signal<Option<f64>>,
    pub update_progress_text: Signal<SharedString>,
    pub selfcheck_running: Signal<bool>,
    pub allow_close: Signal<bool>,
    pub intentional_exit_requested: Signal<bool>,

    pub runtime: Stored<Arc<BackendRuntime>>,
}

impl Store {
    /// Initialize the production store respecting `DRCOM_DATA_DIR`, `DRCOM_API_PORT`, and `DRCOM_NO_SPAWN`.
    pub fn new() -> Self {
        let data_dir = default_data_dir();
        let api_port = resolve_api_port(daemon::DEFAULT_API_PORT);
        let allow_spawn = !spawn_disabled_by_env();
        let store = Self::new_with_options(data_dir, api_port, allow_spawn, true);
        let no_exit = matches!(
            std::env::var("DRCOM_NO_EXIT_ON_CORE_QUIT")
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
                .as_str(),
            "1" | "true" | "yes"
        );
        store
            .runtime
            .get()
            .exit_on_intentional_core_gone
            .store(!no_exit, Ordering::SeqCst);
        store
    }

    /// Initialize a store bound to a specific directory with default port & no daemon spawn.
    pub fn new_with_dir(data_dir: PathBuf, start_workers: bool) -> Self {
        Self::new_with_options(data_dir, daemon::DEFAULT_API_PORT, false, start_workers)
    }

    /// Initialize a store with explicit isolation options (for tests, benchmarks, and mock servers).
    pub fn new_with_options(
        data_dir: PathBuf,
        api_port: u16,
        allow_spawn: bool,
        start_workers: bool,
    ) -> Self {
        let _ = std::fs::create_dir_all(&data_dir);
        let migration_note = if start_workers && allow_spawn {
            migrate_legacy_data_dir(&data_dir)
        } else {
            String::new()
        };

        let config_path = data_dir.join(config::CONFIG_FILENAME);
        let mut cfg_store = ConfigStore::new(&data_dir);
        let cfg = cfg_store.load();
        let log_bus = Arc::new(LogBus::with_options(
            data_dir.join("logs"),
            start_workers,
            cfg.logging.mask_accounts,
            cfg.logging.protocol_hex,
            cfg.logging.keep_days,
            cfg.logging.max_file_mb,
            crate::backend::logbus::DEFAULT_BUFFER_SIZE,
        ));
        if !migration_note.is_empty() {
            log_bus.info(&migration_note);
        }
        if !cfg_store.load_error.is_empty() {
            log_bus.warning(&cfg_store.load_error);
        }
        let stats = Arc::new(StatsStore::new(data_dir.join("stats.json")));
        let initial_stats_sum = stats.summary();

        let daemon_ok = daemon::daemon_path().is_some();
        let native_active = cfg.auth.native_core && daemon_ok;
        let native_tray = cfg!(target_os = "windows") && native_active;
        let status_file = if cfg.api.status_file_path.is_empty() {
            data_dir.join("status.json")
        } else {
            PathBuf::from(&cfg.api.status_file_path)
        };
        let log_file = log_bus
            .file_path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();

        let active_acc = cfg.active_account().cloned().unwrap_or_default();
        let cred_note = format_credential_note(&cfg_store, &cfg, &active_acc);

        let initial_hud = HudMetrics {
            state: EngineState::Idle,
            online: false,
            keepalive_interval: cfg.auth.keepalive_interval.max(5.0),
            account_masked: SharedString::from(active_acc.masked_account()),
            today_drops: initial_stats_sum.today_drops,
            status_detail: SharedString::from("待机"),
            probe_target: SharedString::from("—"),
            ..Default::default()
        };
        let initial_sv = StatsView {
            today_seconds: initial_stats_sum.today_seconds,
            week_seconds: initial_stats_sum.week_seconds,
            total_seconds: initial_stats_sum.total_seconds,
            today_drops: initial_stats_sum.today_drops,
            total_drops: initial_stats_sum.total_drops,
            today_sessions: initial_stats_sum.today_sessions,
            ..Default::default()
        };

        let online_atomic = Arc::new(AtomicBool::new(false));
        let probe = Arc::new(NetworkProbe::new(
            cfg.probe.enabled,
            cfg.probe.targets.clone(),
            cfg.probe.interval,
            cfg.probe.timeout_ms,
            cfg.probe.only_when_offline,
        ));
        {
            let oa = Arc::clone(&online_atomic);
            probe.set_online_predicate(move || oa.load(Ordering::Relaxed));
        }
        let status_writer = StatusWriter::new(status_file.clone(), cfg.api.status_file);

        let (tx, rx) = mpsc::channel::<BgUpdate>();
        {
            let tx_probe = tx.clone();
            let probe_ref = Arc::clone(&probe);
            probe.set_on_result(move |_res, _sum| {
                let display = probe_ref.display_summary();
                let _ = tx_probe.send(BgUpdate::ProbeResult { summary: display });
            });
        }
        let runtime = Arc::new(BackendRuntime {
            data_dir: data_dir.clone(),
            config_path,
            api_port,
            allow_spawn,
            config_store: Mutex::new(cfg_store),
            log_bus,
            stats,
            probe,
            status_writer: Mutex::new(status_writer),
            status_server: Mutex::new(None),
            last_status: Mutex::new(None),
            daemon_child: Mutex::new(None),
            poller_stop: Mutex::new(Arc::new(AtomicBool::new(false))),
            tx: Mutex::new(Some(tx)),
            last_log_seq: Mutex::new(0),
            last_nic_sample: Mutex::new(None),
            last_traffic_rate: Mutex::new((0.0, 0.0)),
            last_checkpoint: Mutex::new(Instant::now()),
            last_status_write: Mutex::new(Instant::now()),
            bind_port: Mutex::new(cfg.auth.bind_port),
            online_atomic,
            exit_on_intentional_core_gone: AtomicBool::new(false),
            start_workers,
        });

        let now_str = chrono::Local::now().format("%H:%M:%S").to_string();

        let store = Self {
            active_tab: signal(Tab::Dashboard),
            clock_text: signal(SharedString::from(now_str)),
            config: signal(cfg),
            engine_state: signal(EngineState::Idle),
            online: signal(false),
            ip: signal(SharedString::from("")),
            local_ip: signal(SharedString::from("")),
            uptime_seconds: signal(0.0),
            keepalive_phase: signal(0.0),
            last_error: signal(SharedString::from("")),
            last_advice: signal(SharedString::from("")),
            last_reason: signal(SharedString::from("")),
            consecutive_failures: signal(0),
            native_core_active: signal(native_active),
            native_tray_active: signal(native_tray),
            daemon_present: signal(daemon_ok),
            autostart_enabled: signal(if start_workers {
                autostart::is_autostart_enabled()
            } else {
                false
            }),
            api_running: signal(false),
            api_token: signal(SharedString::from("")),
            data_dir_str: signal(SharedString::from(data_dir.to_string_lossy().into_owned())),
            log_file_str: signal(SharedString::from(log_file)),
            status_file_str: signal(SharedString::from(status_file.to_string_lossy().into_owned())),
            credential_note: signal(SharedString::from(cred_note)),
            hud_metrics: signal(initial_hud),
            stats_view: signal(initial_sv),
            logs: signal(Vec::new()),
            log_paused: signal(false),
            pending_log_count: signal(0),
            modal: signal(None),
            toast: signal(None),
            toast_seq: stored(0_u64),
            available_update: signal(None),
            update_status_text: signal(SharedString::from(
                "点击「检查更新」向 GitHub Releases 查询最新版本。",
            )),
            update_progress: signal(None),
            update_progress_text: signal(SharedString::from("")),
            selfcheck_running: signal(false),
            allow_close: signal(false),
            intentional_exit_requested: signal(false),
            runtime: stored(runtime),
        };

        if start_workers {
            store.start_ui_loop(rx);
            store.try_attach_or_autologin();
            let rt_init = store.runtime.get();
            if rt_init.allow_spawn {
                if store.config.with_untracked(|c| c.probe.enabled) {
                    rt_init.probe.start();
                }
                if store.config.with_untracked(|c| c.api.enabled) {
                    store.start_status_api();
                }
            }
        }
        store
    }

    fn start_ui_loop(&self, rx: mpsc::Receiver<BgUpdate>) {
        let store = *self;
        spawn(async move {
            let mut last_clock = String::new();
            loop {
                let now_str = chrono::Local::now().format("%H:%M:%S").to_string();
                if now_str != last_clock {
                    last_clock = now_str.clone();
                    store.clock_text.set(SharedString::from(now_str));
                }

                // Drain background updates from daemon poller / selfcheck
                while let Ok(msg) = rx.try_recv() {
                    store.apply_bg_update(msg);
                }

                // Drain new log entries from ring buffer into reactive `logs`
                store.drain_log_bus();

                // Update keepalive cycle phase when online
                if store.online.get_untracked() {
                    let interval = store
                        .config
                        .with_untracked(|c| c.auth.keepalive_interval.max(5.0));
                    let up = store.uptime_seconds.get_untracked();
                    let phase = (up % interval) / interval;
                    store.keepalive_phase.set(phase);
                    store.hud_metrics.update(|m| {
                        m.keepalive_phase = phase;
                        m.keepalive_interval = interval;
                    });
                }

                timer(Duration::from_millis(250)).await;
            }
        });
    }

    fn apply_bg_update(&self, msg: BgUpdate) {
        let rt = self.runtime.get();
        match msg {
            BgUpdate::Status {
                status,
                was_online,
                session_changed,
                keepalive_interval,
            } => {
                let online = status.online;
                let st = status.state;
                let ip = status.ip.clone();
                self.engine_state.set(st);
                self.online.set(online);
                rt.online_atomic.store(online, Ordering::Relaxed);
                if let Ok(mut ls) = rt.last_status.lock() {
                    *ls = Some(status.clone());
                }
                self.ip.set(SharedString::from(ip.clone()));
                self.uptime_seconds.set(status.uptime_seconds);
                self.consecutive_failures.set(status.consecutive_failures);
                self.last_reason.set(SharedString::from(status.last_reason.clone()));

                let notify_cfg = self.config.with_untracked(|c| c.notify.clone());
                if online {
                    if !was_online || session_changed {
                        if was_online && session_changed {
                            rt.stats.close_session(false);
                        }
                        let start = if status.online_since > 0.0 {
                            status.online_since
                        } else {
                            daemon::now_epoch_secs() - status.uptime_seconds.max(0.0)
                        };
                        rt.stats.sync_native_session(status.session_id, start);
                        self.last_error.set(SharedString::from(""));
                        self.last_advice.set(SharedString::from(""));
                        if rt.allow_spawn && status.uptime_seconds < 5.0 {
                            notify::dispatch(
                                &notify_cfg,
                                &NotifyEvent::new(
                                    "online",
                                    "校园网已连接",
                                    format!("IP {ip}"),
                                    "",
                                ),
                            );
                        }
                    } else {
                        rt.stats.checkpoint(false);
                    }
                } else if was_online {
                    let drop = !matches!(status.last_reason.as_str(), "user_logout" | "stopped");
                    rt.stats.close_session(drop);
                    if drop && rt.allow_spawn {
                        notify::dispatch(
                            &notify_cfg,
                            &NotifyEvent::new(
                                "offline",
                                "校园网已断开",
                                daemon::reason_text(&status.last_reason),
                                daemon::reason_advice(&status.last_reason),
                            ),
                        );
                    }
                }

                // Periodically write status.json atomically
                if let Ok(mut last_w) = rt.last_status_write.lock()
                    && last_w.elapsed() >= Duration::from_secs(5)
                {
                    *last_w = Instant::now();
                    let provider = StoreApiProvider {
                        rt: Arc::clone(&rt),
                    };
                    let payload = provider.status_payload();
                    if let Ok(w) = rt.status_writer.lock() {
                        w.write_json(&serde_json::to_string_pretty(&payload).unwrap_or_default());
                    }
                }

                if st == EngineState::Fatal && !status.last_reason.is_empty() {
                    let txt = daemon::reason_text(&status.last_reason);
                    let adv = daemon::reason_advice(&status.last_reason);
                    if !txt.is_empty() {
                        self.last_error.set(SharedString::from(txt));
                    }
                    if !adv.is_empty() {
                        self.last_advice.set(SharedString::from(adv));
                    }
                }

                // Compute instantaneous rate from session_rx/tx deltas
                let (rx_rate, tx_rate) = {
                    let now = Instant::now();
                    let mut sample_guard = rt.last_nic_sample.lock().unwrap();
                    let rates = if let Some((prev_rx, prev_tx, prev_at)) = *sample_guard {
                        let dt = now.duration_since(prev_at).as_secs_f64();
                        if dt >= 0.4 {
                            let dr = status.session_rx.saturating_sub(prev_rx) as f64 / dt;
                            let dx = status.session_tx.saturating_sub(prev_tx) as f64 / dt;
                            *sample_guard = Some((status.session_rx, status.session_tx, now));
                            if let Ok(mut r) = rt.last_traffic_rate.lock() {
                                *r = (dr, dx);
                            }
                            (dr, dx)
                        } else {
                            rt.last_traffic_rate.lock().map(|r| *r).unwrap_or((0.0, 0.0))
                        }
                    } else {
                        *sample_guard = Some((status.session_rx, status.session_tx, now));
                        (0.0, 0.0)
                    };
                    rates
                };

                let sum = rt.stats.summary();
                let acct_masked = if !status.account.is_empty() {
                    SharedString::from(status.account.clone())
                } else {
                    self.active_account_masked()
                };
                let interval = keepalive_interval.max(5.0);
                let phase = if online {
                    (status.uptime_seconds % interval) / interval
                } else {
                    0.0
                };
                self.keepalive_phase.set(phase);

                self.hud_metrics.update(|m| {
                    m.state = st;
                    m.online = online;
                    m.rx_rate = rx_rate;
                    m.tx_rate = tx_rate;
                    m.session_rx = status.session_rx;
                    m.session_tx = status.session_tx;
                    m.uptime_secs = status.uptime_seconds;
                    m.keepalive_phase = phase;
                    m.keepalive_interval = interval;
                    m.ip = SharedString::from(ip);
                    m.account_masked = acct_masked;
                    m.today_drops = sum.today_drops;
                    m.status_detail = SharedString::from(st.label());
                });
                self.stats_view.update(|sv| {
                    sv.today_seconds = sum.today_seconds;
                    sv.week_seconds = sum.week_seconds;
                    sv.total_seconds = sum.total_seconds;
                    sv.today_drops = sum.today_drops;
                    sv.total_drops = sum.total_drops;
                    sv.today_sessions = sum.today_sessions;
                    sv.session_rx = status.session_rx;
                    sv.session_tx = status.session_tx;
                    sv.rx_rate = rx_rate;
                    sv.tx_rate = tx_rate;
                });
            }
            BgUpdate::CoreGone { detail, intentional } => {
                self.apply_core_gone(detail, intentional);
            }
            BgUpdate::SelfCheckDone { text } => {
                self.selfcheck_running.set(false);
                self.show_text_dialog("常见错误检测", text);
            }
            BgUpdate::ProbeResult { summary } => {
                let target = SharedString::from(summary.target.clone());
                self.hud_metrics.update(|m| {
                    m.rtt_ms = summary.rtt_ms;
                    m.jitter_ms = summary.jitter_ms;
                    m.loss_pct = summary.loss_percent;
                    m.probe_target = target.clone();
                });
                self.stats_view.update(|sv| {
                    sv.rtt_ms = summary.rtt_ms;
                    sv.jitter_ms = summary.jitter_ms;
                    sv.loss_pct = summary.loss_percent;
                    sv.probe_target = target;
                });
            }
            BgUpdate::UpdateProgress { fraction, text } => {
                self.update_progress.set(fraction);
                self.update_progress_text.set(SharedString::from(text));
            }
            BgUpdate::UpdateReadyExit { message } => {
                self.update_progress.set(Some(1.0));
                self.update_progress_text.set(SharedString::from(message));
                self.quit_app(true);
            }
            BgUpdate::StartPoller => {
                self.start_daemon_poller();
            }
        }
    }

    /// Handle daemon exit events: intentional exits (e.g. `tray_quit`) trigger clean
    /// UI shutdown with zero lingering residue, while crashes stay open in Fatal state.
    pub fn apply_core_gone(&self, detail: String, intentional: bool) {
        let rt = self.runtime.get();
        if self.online.get_untracked() {
            rt.stats.close_session(!intentional);
        }
        self.online.set(false);
        self.engine_state.set(EngineState::Fatal);
        self.uptime_seconds.set(0.0);
        self.last_error.set(SharedString::from(detail.clone()));
        self.hud_metrics.update(|m| {
            m.state = EngineState::Fatal;
            m.online = false;
            m.status_detail = SharedString::from(detail.clone());
        });
        if intentional {
            rt.log_bus.info(&format!("核心已退出：{detail}"));
            self.intentional_exit_requested.set(true);
            if rt.exit_on_intentional_core_gone.load(Ordering::SeqCst) {
                self.quit_app(true);
            }
        } else {
            rt.log_bus.error(&format!("核心异常退出：{detail}"));
        }
    }

    fn drain_log_bus(&self) {
        let rt = self.runtime.get();
        let since = rt.last_log_seq.lock().map(|g| *g).unwrap_or(0);
        let new_entries = rt.log_bus.drain_since(since);
        if new_entries.is_empty() {
            return;
        }
        if let Some(last) = new_entries.last()
            && let Ok(mut g) = rt.last_log_seq.lock()
        {
            *g = last.seq;
        }
        if self.log_paused.get_untracked() {
            let add = new_entries.len() as u64;
            self.pending_log_count.update(|c| *c += add);
            return;
        }
        let converted: Vec<LogRow> = new_entries
            .into_iter()
            .map(|e| LogRow {
                seq: e.seq,
                clock: SharedString::from(e.clock),
                level: SharedString::from(e.level),
                message: SharedString::from(e.message),
                is_packet: e.is_packet,
            })
            .collect();
        self.logs.update(|rows| {
            rows.extend(converted);
            if rows.len() > crate::backend::logbus::DEFAULT_BUFFER_SIZE {
                let drop_n = rows.len() - crate::backend::logbus::DEFAULT_BUFFER_SIZE;
                rows.drain(0..drop_n);
            }
        });
    }

    fn try_attach_or_autologin(&self) {
        let rt = self.runtime.get();
        let port = rt.api_port;
        if daemon::daemon_is_up(port) {
            rt.log_bus.info(&format!("已接管正在运行的 drcomd 原生核心（端口 {port}）"));
            self.start_daemon_poller();
            return;
        }
        if !rt.allow_spawn {
            return;
        }
        let cfg = self.config.get_untracked();
        if !cfg.ui.auto_login_on_launch {
            return;
        }
        if let Some(acc) = cfg.active_account()
            && acc.auto_login
            && acc.has_password()
        {
            self.request_login();
        }
    }

    fn start_daemon_poller(&self) {
        let rt = self.runtime.get();
        let active_stop = Arc::new(AtomicBool::new(false));
        if let Ok(mut g) = rt.poller_stop.lock() {
            g.store(true, Ordering::SeqCst);
            *g = Arc::clone(&active_stop);
        }

        let rt_bg = Arc::clone(&rt);
        let tx_opt = rt.tx.lock().ok().and_then(|g| g.clone());
        let Some(tx) = tx_opt else {
            return;
        };
        let keepalive_interval = self
            .config
            .with_untracked(|c| c.auth.keepalive_interval.max(5.0));

        thread::spawn(move || {
            let started_at = daemon::now_epoch_secs();
            let mut last_online = false;
            let mut last_session_id = 0_u64;
            let mut core_pid: Option<u32> = None;
            let mut log_cursor = 0_u64;

            while !active_stop.load(Ordering::Relaxed) {
                match daemon::daemon_status(rt_bg.api_port) {
                    Some(st) => {
                        if st.pid > 0 {
                            core_pid = Some(st.pid);
                        }
                        if st.shutting_down {
                            let reason = if st.shutdown_reason.is_empty() {
                                "tray_quit".to_owned()
                            } else {
                                st.shutdown_reason.clone()
                            };
                            let _ = tx.send(BgUpdate::CoreGone {
                                detail: format!("drcomd 主动退出（{reason}）。"),
                                intentional: true,
                            });
                            return;
                        }
                        let session_changed = st.online
                            && st.session_id > 0
                            && last_session_id > 0
                            && st.session_id != last_session_id;
                        if st.session_id > 0 {
                            last_session_id = st.session_id;
                        }
                        let was_online = last_online;
                        last_online = st.online;
                        let _ = tx.send(BgUpdate::Status {
                            status: st,
                            was_online,
                            session_changed,
                            keepalive_interval,
                        });

                        // Drain daemon ring buffer logs
                        if let Some(resp) =
                            daemon::fetch_logs(rt_bg.api_port, log_cursor, &rt_bg.config_path)
                        {
                            if let Some(next) = resp.next_seq {
                                if next < log_cursor {
                                    log_cursor = 0;
                                } else {
                                    log_cursor = next;
                                    for line in resp.lines {
                                        let stripped = line.trim_start();
                                        if let Some(pkt) = stripped.strip_prefix("packet ") {
                                            rt_bg.log_bus.packet_line(pkt.trim());
                                        } else {
                                            let lower = line.to_ascii_lowercase();
                                            if lower.contains("error")
                                                || lower.contains("fail")
                                                || lower.contains("fatal")
                                                || line.contains("失败")
                                                || line.contains("错误")
                                                || line.contains("超时")
                                                || line.contains("拒绝")
                                            {
                                                rt_bg.log_bus.warning(&format!("core: {line}"));
                                            } else {
                                                rt_bg.log_bus.debug(&format!("core: {line}"));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    None => {
                        let exit_code = rt_bg
                            .daemon_child
                            .lock()
                            .ok()
                            .and_then(|mut g| g.as_mut().and_then(|c| c.try_wait().ok().flatten()))
                            .and_then(|s| s.code());
                        let flag =
                            daemon::read_shutdown_flag(&rt_bg.config_path, core_pid, started_at);
                        let intentional = flag.as_ref().map(|f| f.intentional).unwrap_or(false)
                            || exit_code == Some(0);
                        let detail = if exit_code == Some(0)
                            || flag.as_ref().map(|f| f.reason.as_str()) == Some("tray_quit")
                        {
                            "drcomd 从托盘菜单退出。".to_owned()
                        } else if intentional {
                            let reason = flag
                                .as_ref()
                                .map(|f| f.reason.as_str())
                                .unwrap_or("shutdown");
                            format!("drcomd 主动退出（{reason}）。")
                        } else if let Some(code) = exit_code {
                            format!("drcomd 异常退出（退出码 {code}）。")
                        } else {
                            "drcomd 已退出。".to_owned()
                        };
                        let _ = tx.send(BgUpdate::CoreGone {
                            detail,
                            intentional,
                        });
                        return;
                    }
                }
                thread::sleep(Duration::from_secs(1));
            }
        });
    }

    // --- Convenience reactive getters ---

    pub fn high_contrast(&self) -> bool {
        self.config.with(|c| c.ui.high_contrast)
    }

    pub fn reduce_motion(&self) -> bool {
        self.config.with(|c| c.ui.reduce_motion)
    }

    pub fn hud_decorations(&self) -> bool {
        self.config.with(|c| c.ui.hud_decorations)
    }

    pub fn scanline_animation(&self) -> bool {
        self.config
            .with(|c| c.ui.scanline_animation && !c.ui.reduce_motion)
    }

    pub fn active_account(&self) -> Account {
        self.config
            .with(|c| c.active_account().cloned().unwrap_or_default())
    }

    pub fn active_account_masked(&self) -> SharedString {
        self.config.with(|c| {
            SharedString::from(
                c.active_account()
                    .map(|a| a.masked_account())
                    .unwrap_or_else(|| "(未设置)".to_owned()),
            )
        })
    }

    pub fn version(&self) -> &'static str {
        APP_VERSION
    }

    // --- UI Feedback / Modals ---

    pub fn set_tab(&self, tab: Tab) {
        self.active_tab.set(tab);
    }

    pub fn flash(&self, text: impl Into<SharedString>, ok: bool) {
        let msg: SharedString = text.into();
        let next_id = self.toast_seq.get().wrapping_add(1);
        self.toast_seq.replace(next_id);
        let rt = self.runtime.get();
        if ok {
            rt.log_bus.info(&format!("UI: {msg}"));
        } else {
            rt.log_bus.warning(&format!("UI: {msg}"));
        }
        self.toast.set(Some(ToastMessage {
            id: next_id,
            text: msg,
            ok,
        }));
        let store = *self;
        spawn(async move {
            timer(Duration::from_secs(4)).await;
            if let Some(Some(cur)) = store.toast.try_get()
                && cur.id == next_id
            {
                let _ = store.toast.try_set(None);
            }
        });
    }

    pub fn show_text_dialog(&self, title: impl Into<SharedString>, body: impl Into<SharedString>) {
        self.modal.set(Some(ModalKind::Text {
            title: title.into(),
            body: body.into(),
        }));
    }

    pub fn show_guide_dialog(&self) {
        let md = autostart::read_troubleshooting_guide();
        if md.is_empty() {
            self.show_text_dialog(
                "排障指南",
                format!(
                    "没有找到随包安装的 docs/troubleshooting.md。\n可以用下面的「在线文档」在浏览器里打开，或从项目主页查看。\n{GUIDE_URL}"
                ),
            );
            return;
        }
        self.modal.set(Some(ModalKind::Markdown {
            title: SharedString::from("常见故障排障指南"),
            markdown: SharedString::from(md),
            guide_url: SharedString::from(GUIDE_URL),
        }));
    }

    pub fn open_guide_online(&self) {
        let _ = autostart::open_url(GUIDE_URL);
        self.flash("已在浏览器中打开在线文档", true);
    }

    pub fn show_close_prompt(&self) {
        self.modal.set(Some(ModalKind::ClosePrompt));
    }

    pub fn close_modal(&self) {
        self.modal.set(None);
    }

    // --- Config persistence helpers ---

    pub fn save_config(&self) {
        let cfg = self.config.get_untracked();
        let rt = self.runtime.get();
        if let Ok(cs) = rt.config_store.lock() {
            let _ = cs.save(&cfg);
        }
    }

    pub fn refresh_credential_note(&self) {
        let cfg = self.config.get_untracked();
        let active = cfg.active_account().cloned().unwrap_or_default();
        let rt = self.runtime.get();
        let note = if let Ok(cs) = rt.config_store.lock() {
            format_credential_note(&cs, &cfg, &active)
        } else {
            String::new()
        };
        self.credential_note.set(SharedString::from(note));
    }

    // --- UI / Accessibility Flags ---

    pub fn set_ui_flag(&self, name: &str, value: bool) {
        self.config.update(|cfg| match name {
            "reduce_motion" => cfg.ui.reduce_motion = value,
            "high_contrast" => cfg.ui.high_contrast = value,
            "hud_decorations" => cfg.ui.hud_decorations = value,
            "scanline_animation" => cfg.ui.scanline_animation = value,
            "auto_login_on_launch" => {
                cfg.ui.auto_login_on_launch = value;
                if let Some(acc) = cfg.active_account_mut() {
                    acc.auto_login = value;
                }
            }
            "release_ui_on_close" => cfg.ui.release_ui_on_close = value,
            "notifications" => cfg.ui.notifications = value,
            _ => {}
        });
        self.save_config();
        self.flash("界面设置已应用", true);
    }

    pub fn set_close_action(&self, action: &str) {
        if !CLOSE_ACTIONS.contains(&action) {
            return;
        }
        self.config.update(|cfg| {
            cfg.ui.close_action = action.to_owned();
        });
        self.save_config();
        self.flash(format!("关闭窗口时：{}", close_action_label(action)), true);
    }

    // --- Engine actions ---

    pub fn request_login(&self) {
        let acc = self.active_account();
        if acc.account.is_empty() {
            self.flash("还没有配置账号，请先在「账号」页填写。", false);
            return;
        }
        if acc.mac.is_empty() {
            self.flash("还没有填写 MAC 地址，请先在「账号」页填写。", false);
            return;
        }
        if !acc.has_password() {
            self.flash("还没有设置密码，请先在「账号」页填写并保存。", false);
            return;
        }
        if let Err(err) = netiface::parse_mac(&acc.mac) {
            self.flash(err, false);
            return;
        }
        self.last_error.set(SharedString::from(""));
        self.last_advice.set(SharedString::from(""));
        self.save_config();

        let rt = self.runtime.get();
        let port = rt.api_port;
        let cfg_path = rt.config_path.clone();
        let allow_spawn = rt.allow_spawn;
        let start_workers = rt.start_workers;
        self.daemon_present.set(daemon::daemon_path().is_some());

        self.flash("已开始认证", true);
        thread::spawn(move || {
            if daemon::daemon_is_up(port) {
                let _ = daemon::post_login(port, &cfg_path);
            } else if allow_spawn {
                match daemon::spawn_daemon(&cfg_path, port, true) {
                    Ok(child) => {
                        if let Ok(mut g) = rt.daemon_child.lock() {
                            *g = Some(child);
                        }
                    }
                    Err(err) => {
                        rt.log_bus.error(&err);
                        if let Ok(Some(tx)) = rt.tx.lock().map(|g| g.clone()) {
                            let _ = tx.send(BgUpdate::CoreGone {
                                detail: err,
                                intentional: false,
                            });
                        }
                        return;
                    }
                }
            } else {
                return;
            }
            if start_workers
                && let Ok(Some(tx)) = rt.tx.lock().map(|g| g.clone())
            {
                let _ = tx.send(BgUpdate::StartPoller);
            }
        });
    }

    pub fn request_logout(&self) {
        let rt = self.runtime.get();
        let port = rt.api_port;
        let cfg_path = rt.config_path.clone();
        if self.online.get_untracked() {
            rt.stats.close_session(false);
        }
        self.online.set(false);
        self.engine_state.set(EngineState::Stopped);
        self.uptime_seconds.set(0.0);
        self.flash("已注销（保活已停止）", true);
        thread::spawn(move || {
            if daemon::daemon_is_up(port) {
                let _ = daemon::post_logout(port, &cfg_path);
            }
        });
    }

    pub fn request_reconnect(&self) {
        self.save_config();
        let rt = self.runtime.get();
        let port = rt.api_port;
        let cfg_path = rt.config_path.clone();
        if daemon::daemon_is_up(port) {
            self.flash("已通知原生核心重载配置并重连", true);
            thread::spawn(move || {
                let _ = daemon::post_reconnect(port, &cfg_path);
            });
            if rt.start_workers {
                self.start_daemon_poller();
            }
        } else {
            self.request_login();
        }
    }

    // --- Diagnostics & tools ---

    pub fn diagnose_ports(&self) {
        let cfg = self.config.get_untracked();
        let addr = if cfg.auth.bind_address.is_empty() {
            "0.0.0.0".to_owned()
        } else {
            cfg.auth.bind_address
        };
        let port = cfg.auth.bind_port;
        let is_holding = self.online.get_untracked();
        let (title, body) = binding::diagnose_port_report(port, &addr, is_holding);
        self.show_text_dialog(title, body);
    }

    pub fn run_selfcheck(&self) {
        if self.selfcheck_running.get_untracked() {
            return;
        }
        self.selfcheck_running.set(true);
        self.flash("正在检测…（约需数秒）", true);
        let cfg = self.config.get_untracked();
        let has_pw = cfg.active_account().map(|a| a.has_password()).unwrap_or(false);
        let online = self.online.get_untracked();
        let rt = self.runtime.get();
        if rt.start_workers {
            let tx_opt = rt.tx.lock().ok().and_then(|g| g.clone());
            thread::spawn(move || {
                let report = selfcheck::run_self_check(&cfg, has_pw, online);
                if let Some(tx) = tx_opt {
                    let _ = tx.send(BgUpdate::SelfCheckDone {
                        text: report.to_text(),
                    });
                }
            });
        } else {
            let report = selfcheck::run_self_check(&cfg, has_pw, online);
            self.selfcheck_running.set(false);
            self.show_text_dialog("常见错误检测", report.to_text());
        }
    }

    // --- Logs ---

    pub fn toggle_log_pause(&self) {
        let next = !self.log_paused.get_untracked();
        self.log_paused.set(next);
        if !next {
            // Flush all buffered records since pause
            self.pending_log_count.set(0);
            let rt = self.runtime.get();
            let all: Vec<LogRow> = rt
                .log_bus
                .snapshot()
                .into_iter()
                .map(|e| LogRow {
                    seq: e.seq,
                    clock: SharedString::from(e.clock),
                    level: SharedString::from(e.level),
                    message: SharedString::from(e.message),
                    is_packet: e.is_packet,
                })
                .collect();
            self.logs.set(all);
        }
        self.flash(if next { "日志滚动已暂停" } else { "日志滚动已恢复" }, true);
    }

    pub fn toggle_protocol_hex(&self) {
        let mut enabled = false;
        self.config.update(|cfg| {
            cfg.logging.protocol_hex = !cfg.logging.protocol_hex;
            enabled = cfg.logging.protocol_hex;
        });
        let rt = self.runtime.get();
        rt.log_bus.set_protocol_hex(enabled);
        self.save_config();
        let port = rt.api_port;
        let cfg_path = rt.config_path.clone();
        thread::spawn(move || {
            if daemon::daemon_is_up(port) {
                let _ = daemon::post_reload(port, &cfg_path);
            }
        });
        self.flash(
            if enabled {
                "协议转储已开启"
            } else {
                "协议转储已关闭"
            },
            true,
        );
    }

    pub fn export_logs(&self) {
        let rt = self.runtime.get();
        let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S");
        let dest = rt.data_dir.join(format!("drcom-export-{stamp}.log"));
        match rt.log_bus.export(&dest) {
            Ok(p) => self.flash(format!("日志已导出到 {}", p.display()), true),
            Err(e) => self.flash(format!("导出日志失败：{e}"), false),
        }
    }

    pub fn open_log_dir(&self) {
        let rt = self.runtime.get();
        let target = rt
            .log_bus
            .file_path
            .clone()
            .unwrap_or_else(|| rt.data_dir.join("logs"));
        let _ = autostart::open_in_file_manager(&target);
    }

    pub fn open_data_dir(&self) {
        let rt = self.runtime.get();
        let _ = autostart::open_in_file_manager(&rt.data_dir);
    }

    pub fn open_url(&self, url: &str) {
        let _ = autostart::open_url(url);
    }

    // --- Account management ---

    pub fn save_account(
        &self,
        account: String,
        mac: String,
        label: String,
        password: Option<String>,
        auto_login: bool,
    ) {
        let acc_trim = account.trim().to_owned();
        let mac_trim = mac.trim().to_uppercase();
        let label_trim = label.trim().to_owned();
        if acc_trim.is_empty() {
            self.flash("账号不能为空", false);
            return;
        }
        if !mac_trim.is_empty()
            && let Err(e) = netiface::parse_mac(&mac_trim)
        {
            self.flash(e, false);
            return;
        }

        let mut cfg = self.config.get_untracked();
        let active_id = {
            let target = cfg.ensure_account();
            target.account = acc_trim;
            target.mac = mac_trim;
            target.label = label_trim;
            target.auto_login = auto_login;
            target.id.clone()
        };

        let mut notes = Vec::new();
        if let Some(pw) = password
            && !pw.is_empty()
        {
            let rt = self.runtime.get();
            if let Ok(cs) = rt.config_store.lock() {
                match cs.set_password(&mut cfg, &active_id, &pw) {
                    Ok((backend, degraded)) => {
                        if degraded {
                            notes.push(format!("密码已保存（降级：{backend}）"));
                        } else {
                            notes.push(format!("密码已使用 {backend} 加密保存"));
                        }
                    }
                    Err(e) => {
                        self.flash(format!("加密密码失败：{e}"), false);
                        return;
                    }
                }
            }
        }
        self.config.set(cfg);
        self.save_config();
        self.refresh_credential_note();
        self.notify_daemon_auth_change(true);
        notes.push("配置已保存".to_owned());
        self.flash(notes.join("；"), true);
    }

    fn notify_daemon_auth_change(&self, reconnect_if_running: bool) {
        let rt = self.runtime.get();
        if !rt.start_workers {
            return;
        }
        let port = rt.api_port;
        let cfg_path = rt.config_path.clone();
        let is_active = self.online.get_untracked()
            || matches!(
                self.engine_state.get_untracked(),
                EngineState::Binding
                    | EngineState::Challenging
                    | EngineState::Authenticating
                    | EngineState::RetryWait
            );
        thread::spawn(move || {
            if daemon::daemon_is_up(port) {
                if reconnect_if_running && is_active {
                    let _ = daemon::post_reconnect(port, &cfg_path);
                } else {
                    let _ = daemon::post_reload(port, &cfg_path);
                }
            }
        });
    }

    pub fn detect_mac(&self) -> Option<String> {
        let cfg = self.config.get_untracked();
        let iface = netiface::pick_relevant_interface(&cfg.auth.server, cfg.auth.port)?;
        if iface.mac.is_empty() {
            self.flash("已找到网卡但未读取到物理 MAC", false);
            None
        } else {
            self.flash(format!("已识别 MAC：{}（{}）", iface.mac, iface.label()), true);
            Some(iface.mac)
        }
    }

    pub fn add_account(&self) {
        self.config.update(|cfg| {
            let mut acc = Account::default();
            acc.label = format!("账号 {}", cfg.accounts.len() + 1);
            cfg.active_account_id = acc.id.clone();
            cfg.accounts.push(acc);
        });
        self.save_config();
        self.refresh_credential_note();
        self.flash("已新增账号，请填写信息", true);
    }

    pub fn activate_account(&self, account_id: &str) {
        let mut switched_name = String::new();
        self.config.update(|cfg| {
            if let Some(acc) = cfg.accounts.iter().find(|a| a.id == account_id) {
                switched_name = acc.display_name();
                cfg.active_account_id = acc.id.clone();
            }
        });
        if switched_name.is_empty() {
            return;
        }
        self.save_config();
        self.refresh_credential_note();
        self.notify_daemon_auth_change(true);
        self.flash(format!("已切换到 {switched_name}"), true);
    }

    pub fn delete_account(&self, account_id: &str) {
        let count = self.config.with(|c| c.accounts.len());
        if count <= 1 {
            self.flash("至少保留一个账号", false);
            return;
        }
        let mut removed_name = String::new();
        self.config.update(|cfg| {
            if let Some(acc) = cfg.accounts.iter().find(|a| a.id == account_id) {
                removed_name = acc.display_name();
            }
            cfg.accounts.retain(|a| a.id != account_id);
            if cfg.active_account_id == account_id {
                cfg.active_account_id = cfg
                    .accounts
                    .first()
                    .map(|a| a.id.clone())
                    .unwrap_or_default();
            }
        });
        let rt = self.runtime.get();
        if let Ok(cs) = rt.config_store.lock() {
            cs.clear_password_cache();
        }
        self.save_config();
        self.refresh_credential_note();
        self.flash(format!("已删除 {removed_name}"), true);
    }

    // --- Settings save actions ---

    pub fn save_reconnect(
        &self,
        enabled: bool,
        min_delay: f64,
        max_delay: f64,
        quiet_enabled: bool,
        quiet_start: String,
        quiet_end: String,
    ) {
        let min_d = min_delay.max(1.0);
        let max_d = max_delay.max(min_d);
        self.config.update(|cfg| {
            cfg.reconnect.enabled = enabled;
            cfg.reconnect.min_delay = min_d;
            cfg.reconnect.max_delay = max_d;
            cfg.reconnect.quiet_hours_enabled = quiet_enabled;
            cfg.reconnect.quiet_hours_start = if quiet_start.trim().is_empty() {
                "01:00".to_owned()
            } else {
                quiet_start.trim().to_owned()
            };
            cfg.reconnect.quiet_hours_end = if quiet_end.trim().is_empty() {
                "06:00".to_owned()
            } else {
                quiet_end.trim().to_owned()
            };
        });
        self.save_config();
        let rt = self.runtime.get();
        let port = rt.api_port;
        let cfg_path = rt.config_path.clone();
        thread::spawn(move || {
            if daemon::daemon_is_up(port) {
                let _ = daemon::post_reload(port, &cfg_path);
            }
        });
        self.flash("断线重连策略已即时生效", true);
    }

    pub fn toggle_autostart(&self, enabled: bool) {
        let res = if enabled {
            autostart::enable_autostart()
        } else {
            autostart::disable_autostart()
        };
        match res {
            Ok(msg) => {
                self.autostart_enabled.set(enabled);
                self.config.update(|cfg| cfg.ui.autostart = enabled);
                self.save_config();
                self.flash(msg, true);
            }
            Err(err) => self.flash(err, false),
        }
    }

    pub fn save_notify(&self, desktop: bool, webhook: String, command: String) {
        self.config.update(|cfg| {
            cfg.notify.desktop = desktop;
            cfg.notify.webhook = webhook.trim().to_owned();
            cfg.notify.command = command.trim().to_owned();
        });
        self.save_config();
        self.flash("通知设置已保存", true);
    }

    fn start_status_api(&self) {
        let cfg = self.config.get_untracked();
        let rt = self.runtime.get();
        let provider = Arc::new(StoreApiProvider {
            rt: Arc::clone(&rt),
        });
        let mut srv = StatusServer::new(cfg.api.host, cfg.api.port, &rt.data_dir, provider);
        match srv.start() {
            Ok(msg) => {
                let tok = srv.token().to_owned();
                rt.log_bus.info(&msg);
                self.api_token.set(SharedString::from(tok));
                self.api_running.set(true);
                if let Ok(mut g) = rt.status_server.lock() {
                    if let Some(mut old) = g.take() {
                        old.stop();
                    }
                    *g = Some(srv);
                }
            }
            Err(err) => {
                rt.log_bus.warning(&err);
                self.api_running.set(false);
                self.flash(err, false);
            }
        }
    }

    pub fn toggle_api(&self, enabled: bool) {
        self.config.update(|cfg| cfg.api.enabled = enabled);
        self.save_config();
        let rt = self.runtime.get();
        if enabled {
            self.start_status_api();
        } else {
            if let Ok(mut g) = rt.status_server.lock()
                && let Some(mut old) = g.take()
            {
                old.stop();
            }
            self.api_running.set(false);
            self.flash("本地状态接口已关闭", true);
        }
    }

    pub fn save_api(&self, enabled: bool, port: u16, status_file: bool) {
        self.config.update(|cfg| {
            cfg.api.enabled = enabled;
            cfg.api.port = port;
            cfg.api.status_file = status_file;
        });
        self.save_config();
        let rt = self.runtime.get();
        if let Ok(mut w) = rt.status_writer.lock() {
            w.enabled = status_file;
        }
        if enabled {
            self.start_status_api();
        } else if let Ok(mut g) = rt.status_server.lock()
            && let Some(mut old) = g.take()
        {
            old.stop();
            self.api_running.set(false);
        }
        self.flash("状态接口设置已即时生效", true);
    }

    pub fn toggle_probe(&self, enabled: bool) {
        let cfg = {
            let mut next = self.config.get_untracked();
            next.probe.enabled = enabled;
            self.config.set(next.clone());
            next
        };
        self.save_config();
        let rt = self.runtime.get();
        rt.probe.update_config(
            enabled,
            cfg.probe.targets,
            cfg.probe.interval,
            cfg.probe.timeout_ms,
            cfg.probe.only_when_offline,
        );
        if enabled {
            rt.probe.start();
        } else {
            rt.probe.stop();
        }
        self.flash(
            if enabled {
                "延迟探测已启用"
            } else {
                "延迟探测已关闭"
            },
            true,
        );
    }

    pub fn save_probe(&self, enabled: bool, targets_csv: String, traffic_enabled: bool) {
        let targets: Vec<String> = targets_csv
            .split(',')
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        let next_targets = if targets.is_empty() {
            default_probe_targets()
        } else {
            targets
        };
        let cfg = {
            let mut next = self.config.get_untracked();
            next.probe.enabled = enabled;
            next.probe.targets = next_targets.clone();
            next.traffic.enabled = traffic_enabled;
            self.config.set(next.clone());
            next
        };
        self.save_config();
        let rt = self.runtime.get();
        rt.probe.update_config(
            enabled,
            next_targets,
            cfg.probe.interval,
            cfg.probe.timeout_ms,
            cfg.probe.only_when_offline,
        );
        if enabled {
            rt.probe.start();
        } else {
            rt.probe.stop();
        }
        self.flash("延迟探测设置已即时生效", true);
    }

    pub fn save_update(&self, auto_check: bool, mirror_prefix: String) {
        let prefix = mirror_prefix.trim().to_owned();
        if !prefix.is_empty() && !prefix.to_lowercase().starts_with("https://") {
            self.flash("镜像前缀必须以 https:// 开头", false);
            return;
        }
        self.config.update(|cfg| {
            cfg.update.auto_check = auto_check;
            cfg.update.mirror_prefix = prefix;
        });
        self.save_config();
        self.flash("自动更新设置已保存", true);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn save_protocol(
        &self,
        server: String,
        port: u16,
        timeout_ms: u32,
        keepalive_interval: f64,
        bind_address: String,
        auto_interface_fallback: bool,
        allow_alternate_port: bool,
        native_core: bool,
    ) {
        let raw_bind = bind_address.trim();
        let clean_bind = if matches!(raw_bind, "0.0.0.0" | "::" | "*") {
            String::new()
        } else {
            raw_bind.to_owned()
        };
        let clean_server = if server.trim().is_empty() {
            "10.100.61.3".to_owned()
        } else {
            server.trim().to_owned()
        };
        self.config.update(|cfg| {
            cfg.auth.server = clean_server;
            cfg.auth.port = port;
            cfg.auth.bind_port = port;
            cfg.auth.timeout_ms = timeout_ms;
            cfg.auth.keepalive_interval = keepalive_interval.max(5.0);
            cfg.auth.bind_address = clean_bind;
            cfg.auth.auto_interface_fallback = auto_interface_fallback;
            cfg.auth.allow_alternate_port = allow_alternate_port;
            cfg.auth.native_core = native_core;
        });
        let daemon_ok = self.daemon_present.get_untracked();
        if let Ok(mut bp) = self.runtime.get().bind_port.lock() {
            *bp = port;
        }
        self.native_core_active.set(native_core && daemon_ok);
        self.native_tray_active
            .set(cfg!(target_os = "windows") && native_core && daemon_ok);
        self.save_config();
        self.notify_daemon_auth_change(true);
        self.flash("认证与协议设置已保存", true);
    }

    pub fn detect_bind_addresses(&self) {
        let cfg = self.config.get_untracked();
        let found = netiface::candidate_bind_addresses(&cfg.auth.server, cfg.auth.port);
        if found.is_empty() {
            self.flash("没找到可用的本机地址，请检查网卡是否已连接", false);
        } else {
            self.flash(format!("自动模式会试：0.0.0.0 → {}", found.join(" → ")), true);
        }
    }

    // --- Auto-update actions ---

    pub fn check_updates(&self) {
        self.flash("正在向 GitHub Releases 检查更新…", true);
        self.update_status_text
            .set(SharedString::from("正在检查更新…"));
        let store = *self;
        let mirror = self.config.with(|c| c.update.mirror_prefix.clone());
        #[cfg(not(target_arch = "wasm32"))]
        spawn(async move {
            let result = blocking(move || backend::updater::check_latest(APP_VERSION, &mirror)).await;
            match result {
                Ok(Ok((has_update, info))) => {
                    if has_update {
                        store.update_status_text.set(SharedString::from(format!(
                            "发现新版本 v{}",
                            info.version
                        )));
                        store.available_update.set(Some(info));
                    } else {
                        store
                            .update_status_text
                            .set(SharedString::from(format!("当前已是最新版本 v{APP_VERSION}")));
                        store.flash(format!("当前已是最新版本 v{APP_VERSION}"), true);
                    }
                }
                Ok(Err(err)) => {
                    store
                        .update_status_text
                        .set(SharedString::from(format!("检查更新失败：{err}")));
                    store.flash(format!("检查更新失败：{err}"), false);
                }
                Err(join_err) => {
                    let msg = format!("检查更新任务异常：{join_err}");
                    store
                        .update_status_text
                        .set(SharedString::from(msg.clone()));
                    store.flash(msg, false);
                }
            }
        });
    }

    pub fn open_update_dialog(&self) {
        if let Some(info) = self.available_update.get_untracked() {
            self.modal.set(Some(ModalKind::Update { info }));
        }
    }

    pub fn skip_available_update(&self) {
        if let Some(info) = self.available_update.get_untracked() {
            self.config.update(|cfg| {
                cfg.update.skipped_version = info.version;
            });
            self.save_config();
        }
        self.available_update.set(None);
        self.close_modal();
    }

    pub fn start_update_download(&self) {
        let Some(info) = self.available_update.get_untracked() else {
            return;
        };
        let rt = self.runtime.get();
        let mirror = self.config.with_untracked(|c| c.update.mirror_prefix.clone());
        let dest = rt.data_dir.join("updates");
        let port = rt.api_port;
        let cfg_path = rt.config_path.clone();
        let tx_opt = rt.tx.lock().ok().and_then(|g| g.clone());
        self.update_progress.set(Some(-1.0));
        self.update_progress_text
            .set(SharedString::from("正在下载并校验 SHA-256…"));
        thread::spawn(move || {
            let tx_p = tx_opt.clone();
            let res = updater::download_and_verify(&info, &dest, &mirror, move |done, total, msg| {
                if let Some(ref tx) = tx_p {
                    let frac = if total > 0 {
                        Some((done as f64 / total as f64).clamp(0.0, 1.0))
                    } else {
                        Some(-1.0)
                    };
                    let _ = tx.send(BgUpdate::UpdateProgress {
                        fraction: frac,
                        text: msg.to_owned(),
                    });
                }
            });
            let Some(tx) = tx_opt else {
                return;
            };
            match res {
                Ok(path) => {
                    let install_kind = updater::detect_install_kind(None);
                    if install_kind != "source" {
                        let _ = tx.send(BgUpdate::UpdateProgress {
                            fraction: Some(1.0),
                            text: "校验通过，正在停止原生核心以便安装更新…".to_owned(),
                        });
                        // Stop running drcomd before installer/swap script overwrites its binary.
                        let _ = daemon::shutdown_and_wait(
                            port,
                            &cfg_path,
                            Duration::from_millis(1500),
                        );
                    }
                    match updater::apply_update(&path, true) {
                        Ok(apply_res) if apply_res.should_exit => {
                            let _ = tx.send(BgUpdate::UpdateReadyExit {
                                message: apply_res.message,
                            });
                        }
                        Ok(apply_res) => {
                            let _ = tx.send(BgUpdate::UpdateProgress {
                                fraction: Some(1.0),
                                text: apply_res.message,
                            });
                        }
                        Err(err) => {
                            let _ = tx.send(BgUpdate::UpdateProgress {
                                fraction: None,
                                text: format!("启动更新安装失败：{err}"),
                            });
                        }
                    }
                }
                Err(err) => {
                    let _ = tx.send(BgUpdate::UpdateProgress {
                        fraction: None,
                        text: format!("更新失败：{err}"),
                    });
                }
            }
        });
    }

    pub fn quit_app(&self, keep_core: bool) {
        self.allow_close.set(true);
        self.close_modal();
        let rt = self.runtime.get();
        if let Ok(g) = rt.poller_stop.lock() {
            g.store(true, Ordering::SeqCst);
        }
        rt.probe.stop();
        if let Ok(mut g) = rt.status_server.lock()
            && let Some(mut srv) = g.take()
        {
            srv.stop();
        }
        rt.stats.checkpoint(true);
        if !keep_core {
            rt.log_bus.info("用户请求完全退出");
            let _ = daemon::post_shutdown(rt.api_port, &rt.config_path);
        } else {
            rt.log_bus.info("界面已关闭，认证由 drcomd 核心继续");
        }
        #[cfg(not(target_arch = "wasm32"))]
        std::process::exit(0);
    }
}

fn format_credential_note(cs: &ConfigStore, cfg: &AppConfig, account: &Account) -> String {
    let backend = cs.password_backend_note(cfg, &account.id);
    let mac = if account.mac.is_empty() {
        "(未设置)"
    } else {
        account.mac.as_str()
    };
    let storage = if !backend.is_empty() {
        backend.as_str()
    } else if !account.has_password() {
        "未设置"
    } else {
        backend::secrets::protection_backend_name()
    };
    format!(
        "当前账号 {} · {} · 密码存储：{}",
        account.masked_account(),
        mac,
        storage
    )
}
