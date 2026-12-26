//! Configuration model and atomic JSON persistence.
//!
//! 100% compatible with the Python client's `config.json` format.
//! Unknown keys at every object level are preserved via `#[serde(flatten)]`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::backend::secrets::{self, ProtectError};

pub const APP_NAME: &str = "JLU-DrCOM-NG";
pub const APP_SLUG: &str = "jlu-drcom-ng";
pub const LEGACY_APP_NAME: &str = "DrCOM-JLU";
pub const CONFIG_FILENAME: &str = "config.json";
pub const KEY_FILENAME: &str = "key.bin";
pub const CONFIG_VERSION: i64 = 2;

pub const CLOSE_ACTIONS: &[&str] = &["ask", "tray", "quit"];

pub fn close_action_label(action: &str) -> &'static str {
    match action {
        "ask" => "每次询问",
        "tray" => "最小化到托盘",
        "quit" => "直接退出",
        _ => "每次询问",
    }
}

pub fn default_probe_targets() -> Vec<String> {
    vec![
        "http://www.baidu.com".to_owned(),
        "http://www.bing.com".to_owned(),
        "10.100.61.3".to_owned(),
    ]
}

fn legacy_probe_targets() -> [&'static [&'static str]; 2] {
    [&["10.100.61.3"], &["10.100.61.3", "10.10.10.10"]]
}

/// Resolve the default data directory matching Python's `default_data_dir()`.
/// Supports `DRCOM_DATA_DIR` env var and `--data-dir <PATH>` CLI argument overrides.
pub fn default_data_dir() -> PathBuf {
    if let Some(over) = cli_arg_value("--data-dir") {
        if !over.is_empty() {
            return PathBuf::from(over);
        }
    }
    if let Ok(env_dir) = std::env::var("DRCOM_DATA_DIR")
        && !env_dir.trim().is_empty()
    {
        return PathBuf::from(env_dir.trim());
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
        && dir.join("portable.txt").exists()
    {
        return dir.join("data");
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            return PathBuf::from(appdata).join(APP_NAME);
        }
        if let Some(profile) = std::env::var_os("USERPROFILE") {
            return PathBuf::from(profile)
                .join("AppData")
                .join("Roaming")
                .join(APP_NAME);
        }
        PathBuf::from(r"C:\Users\Public").join(APP_NAME)
    }
    #[cfg(not(target_os = "windows"))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
            && !xdg.is_empty()
        {
            return PathBuf::from(xdg).join(APP_SLUG);
        }
        let home = std::env::var_os("HOME").unwrap_or_else(|| "/tmp".into());
        PathBuf::from(home).join(".config").join(APP_SLUG)
    }
}

/// Best-effort migration from legacy pre-rename directory (`DrCOM-JLU`).
pub fn migrate_legacy_data_dir(primary: &Path) -> String {
    if primary.exists()
        && fs::read_dir(primary)
            .map(|mut it| it.next().is_some())
            .unwrap_or(false)
    {
        return String::new();
    }
    let Some(parent) = primary.parent() else {
        return String::new();
    };
    #[cfg_attr(target_os = "windows", allow(unused_mut))]
    let mut candidates = vec![parent.join(LEGACY_APP_NAME)];
    #[cfg(not(target_os = "windows"))]
    candidates.push(parent.join(LEGACY_APP_NAME.to_lowercase()));

    for legacy in candidates {
        if legacy == primary || !legacy.exists() {
            continue;
        }
        let _ = fs::create_dir_all(parent);
        if primary.exists() {
            let _ = fs::remove_dir(primary);
        }
        if fs::rename(&legacy, primary).is_err() {
            if copy_dir_recursive(&legacy, primary).is_err() {
                return String::new();
            }
        }
        let legacy_name = legacy
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(LEGACY_APP_NAME);
        let primary_name = primary
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(APP_NAME);
        return format!("已把旧数据目录 {legacy_name} 迁移为 {primary_name}，原有账号与加密密码继续可用。");
    }
    String::new()
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let target = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_recursive(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn generate_account_id() -> String {
    let mut bytes = [0u8; 6];
    let _ = getrandom::getrandom(&mut bytes);
    let mut out = String::with_capacity(12);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn default_true() -> bool {
    true
}
fn default_server() -> String {
    "10.100.61.3".to_owned()
}
fn default_port() -> u16 {
    61440
}
fn default_timeout_ms() -> u32 {
    3000
}
fn default_keepalive() -> f64 {
    20.0
}
fn default_challenge_retries() -> u32 {
    3
}
fn default_post_login_delay() -> f64 {
    0.2
}
fn default_min_delay() -> f64 {
    5.0
}
fn default_max_delay() -> f64 {
    300.0
}
fn default_factor() -> f64 {
    2.0
}
fn default_jitter() -> f64 {
    0.25
}
fn default_give_up_after() -> u32 {
    8
}
fn default_quiet_start() -> String {
    "01:00".to_owned()
}
fn default_quiet_end() -> String {
    "06:00".to_owned()
}
fn default_quiet_delay() -> f64 {
    300.0
}
fn default_close_action() -> String {
    "ask".to_owned()
}
fn default_window_width() -> i32 {
    1100
}
fn default_window_height() -> i32 {
    780
}
fn default_log_level() -> String {
    "INFO".to_owned()
}
fn default_keep_days() -> i32 {
    14
}
fn default_max_file_mb() -> f64 {
    8.0
}
fn default_api_host() -> String {
    "127.0.0.1".to_owned()
}
fn default_api_port() -> u16 {
    8848
}
fn default_notify_on() -> Vec<String> {
    vec![
        "online".to_owned(),
        "offline".to_owned(),
        "error".to_owned(),
        "login_failed".to_owned(),
    ]
}
fn default_probe_interval() -> f64 {
    30.0
}
fn default_probe_timeout_ms() -> u32 {
    1500
}
fn default_traffic_interval() -> f64 {
    2.0
}
fn default_check_interval_hours() -> u32 {
    24
}
fn default_version() -> i64 {
    1
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Account {
    #[serde(default)]
    pub account: String,
    #[serde(default)]
    pub mac: String,
    #[serde(default)]
    pub password_protected: String,
    #[serde(default)]
    pub label: String,
    #[serde(default = "default_true")]
    pub auto_login: bool,
    #[serde(default = "generate_account_id")]
    pub id: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Default for Account {
    fn default() -> Self {
        Self {
            account: String::new(),
            mac: String::new(),
            password_protected: String::new(),
            label: String::new(),
            auto_login: true,
            id: generate_account_id(),
            extra: BTreeMap::new(),
        }
    }
}

impl Account {
    pub fn display_name(&self) -> String {
        if !self.label.is_empty() {
            self.label.clone()
        } else {
            self.masked_account()
        }
    }

    pub fn masked_account(&self) -> String {
        mask_account_id(&self.account)
    }

    pub fn has_password(&self) -> bool {
        !self.password_protected.is_empty()
    }
}

pub fn mask_account_id(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    if n == 0 {
        return "(未设置)".to_owned();
    }
    if n <= 2 {
        return "*".repeat(n);
    }
    if n <= 5 {
        let mut s = String::with_capacity(n);
        s.push(chars[0]);
        for _ in 1..n {
            s.push('*');
        }
        return s;
    }
    let mut s = String::with_capacity(n);
    s.push(chars[0]);
    s.push(chars[1]);
    for _ in 2..(n - 2) {
        s.push('*');
    }
    s.push(chars[n - 2]);
    s.push(chars[n - 1]);
    s
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuthConfig {
    #[serde(default = "default_server")]
    pub server: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    pub bind_address: String,
    #[serde(default = "default_port")]
    pub bind_port: u16,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u32,
    #[serde(default = "default_keepalive")]
    pub keepalive_interval: f64,
    #[serde(default = "default_challenge_retries")]
    pub challenge_retries: u32,
    #[serde(default = "default_post_login_delay")]
    pub post_login_delay: f64,
    #[serde(default)]
    pub allow_alternate_port: bool,
    #[serde(default)]
    pub auto_interface_fallback: bool,
    #[serde(default = "default_true")]
    pub native_core: bool,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            server: default_server(),
            port: default_port(),
            bind_address: String::new(),
            bind_port: default_port(),
            timeout_ms: default_timeout_ms(),
            keepalive_interval: default_keepalive(),
            challenge_retries: default_challenge_retries(),
            post_login_delay: default_post_login_delay(),
            allow_alternate_port: false,
            auto_interface_fallback: false,
            native_core: true,
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReconnectConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_min_delay")]
    pub min_delay: f64,
    #[serde(default = "default_max_delay")]
    pub max_delay: f64,
    #[serde(default = "default_factor")]
    pub factor: f64,
    #[serde(default = "default_jitter")]
    pub jitter: f64,
    #[serde(default = "default_give_up_after")]
    pub give_up_after: u32,
    #[serde(default)]
    pub quiet_hours_enabled: bool,
    #[serde(default = "default_quiet_start")]
    pub quiet_hours_start: String,
    #[serde(default = "default_quiet_end")]
    pub quiet_hours_end: String,
    #[serde(default = "default_quiet_delay")]
    pub quiet_hours_delay: f64,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Default for ReconnectConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            min_delay: default_min_delay(),
            max_delay: default_max_delay(),
            factor: default_factor(),
            jitter: default_jitter(),
            give_up_after: default_give_up_after(),
            quiet_hours_enabled: false,
            quiet_hours_start: default_quiet_start(),
            quiet_hours_end: default_quiet_end(),
            quiet_hours_delay: default_quiet_delay(),
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiConfig {
    #[serde(default = "default_true")]
    pub minimize_to_tray: bool,
    #[serde(default = "default_close_action")]
    pub close_action: String,
    #[serde(default)]
    pub start_minimized: bool,
    #[serde(default)]
    pub autostart: bool,
    #[serde(default = "default_true")]
    pub auto_login_on_launch: bool,
    #[serde(default = "default_true")]
    pub notifications: bool,
    #[serde(default)]
    pub reduce_motion: bool,
    #[serde(default)]
    pub high_contrast: bool,
    #[serde(default = "default_window_width")]
    pub window_width: i32,
    #[serde(default = "default_window_height")]
    pub window_height: i32,
    #[serde(default = "default_true")]
    pub hud_decorations: bool,
    #[serde(default = "default_true")]
    pub release_ui_on_close: bool,
    #[serde(default)]
    pub scanline_animation: bool,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            minimize_to_tray: true,
            close_action: default_close_action(),
            start_minimized: false,
            autostart: false,
            auto_login_on_launch: true,
            notifications: true,
            reduce_motion: false,
            high_contrast: false,
            window_width: default_window_width(),
            window_height: default_window_height(),
            hud_decorations: true,
            release_ui_on_close: true,
            scanline_animation: false,
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LoggingConfig {
    #[serde(default = "default_log_level")]
    pub level: String,
    #[serde(default = "default_true")]
    pub protocol_hex: bool,
    #[serde(default = "default_true")]
    pub mask_accounts: bool,
    #[serde(default)]
    pub protocol_hex_unredacted: bool,
    #[serde(default = "default_keep_days")]
    pub keep_days: i32,
    #[serde(default = "default_max_file_mb")]
    pub max_file_mb: f64,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: default_log_level(),
            protocol_hex: true,
            mask_accounts: true,
            protocol_hex_unredacted: false,
            keep_days: default_keep_days(),
            max_file_mb: default_max_file_mb(),
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApiConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_api_host")]
    pub host: String,
    #[serde(default = "default_api_port")]
    pub port: u16,
    #[serde(default = "default_true")]
    pub status_file: bool,
    #[serde(default)]
    pub status_file_path: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Default for ApiConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            host: default_api_host(),
            port: default_api_port(),
            status_file: true,
            status_file_path: String::new(),
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NotifyConfig {
    #[serde(default = "default_true")]
    pub desktop: bool,
    #[serde(default)]
    pub webhook: String,
    #[serde(default)]
    pub command: String,
    #[serde(default = "default_notify_on")]
    pub notify_on: Vec<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Default for NotifyConfig {
    fn default() -> Self {
        Self {
            desktop: true,
            webhook: String::new(),
            command: String::new(),
            notify_on: default_notify_on(),
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProbeConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_probe_targets")]
    pub targets: Vec<String>,
    #[serde(default = "default_probe_interval")]
    pub interval: f64,
    #[serde(default = "default_probe_timeout_ms")]
    pub timeout_ms: u32,
    #[serde(default)]
    pub only_when_offline: bool,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Default for ProbeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            targets: default_probe_targets(),
            interval: default_probe_interval(),
            timeout_ms: default_probe_timeout_ms(),
            only_when_offline: false,
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrafficConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_traffic_interval")]
    pub interval: f64,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Default for TrafficConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval: default_traffic_interval(),
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScheduleConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub daily_times: Vec<String>,
    #[serde(default)]
    pub max_session_minutes: u32,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Default for ScheduleConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            daily_times: Vec::new(),
            max_session_minutes: 0,
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpdateConfig {
    #[serde(default = "default_true")]
    pub auto_check: bool,
    #[serde(default = "default_check_interval_hours")]
    pub check_interval_hours: u32,
    #[serde(default)]
    pub skipped_version: String,
    #[serde(default)]
    pub mirror_prefix: String,
    #[serde(default)]
    pub last_check_at: f64,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self {
            auto_check: true,
            check_interval_hours: default_check_interval_hours(),
            skipped_version: String::new(),
            mirror_prefix: String::new(),
            last_check_at: 0.0,
            extra: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default = "default_version")]
    pub version: i64,
    #[serde(default)]
    pub accounts: Vec<Account>,
    #[serde(default)]
    pub active_account_id: String,
    #[serde(default)]
    pub auth: AuthConfig,
    #[serde(default)]
    pub reconnect: ReconnectConfig,
    #[serde(default)]
    pub ui: UiConfig,
    #[serde(default)]
    pub logging: LoggingConfig,
    #[serde(default)]
    pub api: ApiConfig,
    #[serde(default)]
    pub notify: NotifyConfig,
    #[serde(default)]
    pub probe: ProbeConfig,
    #[serde(default)]
    pub traffic: TrafficConfig,
    #[serde(default)]
    pub schedule: ScheduleConfig,
    #[serde(default)]
    pub update: UpdateConfig,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            version: 1,
            accounts: Vec::new(),
            active_account_id: String::new(),
            auth: AuthConfig::default(),
            reconnect: ReconnectConfig::default(),
            ui: UiConfig::default(),
            logging: LoggingConfig::default(),
            api: ApiConfig::default(),
            notify: NotifyConfig::default(),
            probe: ProbeConfig::default(),
            traffic: TrafficConfig::default(),
            schedule: ScheduleConfig::default(),
            update: UpdateConfig::default(),
            extra: BTreeMap::new(),
        }
    }
}

impl AppConfig {
    pub fn active_account(&self) -> Option<&Account> {
        self.accounts
            .iter()
            .find(|a| a.id == self.active_account_id)
            .or_else(|| self.accounts.first())
    }

    pub fn active_account_mut(&mut self) -> Option<&mut Account> {
        if let Some(pos) = self
            .accounts
            .iter()
            .position(|a| a.id == self.active_account_id)
        {
            return self.accounts.get_mut(pos);
        }
        self.accounts.first_mut()
    }

    pub fn ensure_account(&mut self) -> &mut Account {
        if self.accounts.is_empty() {
            let acc = Account::default();
            self.active_account_id = acc.id.clone();
            self.accounts.push(acc);
        } else if !self
            .accounts
            .iter()
            .any(|a| a.id == self.active_account_id)
        {
            self.active_account_id = self.accounts[0].id.clone();
        }
        self.active_account_mut().expect("accounts non-empty")
    }

    pub fn normalize(&mut self) {
        if !CLOSE_ACTIONS.contains(&self.ui.close_action.as_str()) {
            self.ui.close_action = "ask".to_owned();
        }
        if self.active_account_id.is_empty()
            && let Some(first) = self.accounts.first()
        {
            self.active_account_id = first.id.clone();
        }
    }

    /// Returns true if a migration rewrote any field and the config should be saved.
    pub fn migrate(&mut self) -> bool {
        if self.version >= CONFIG_VERSION {
            return false;
        }
        if self.version < 2 {
            let targets_refs: Vec<&str> = self.probe.targets.iter().map(String::as_str).collect();
            if legacy_probe_targets()
                .iter()
                .any(|legacy| *legacy == targets_refs.as_slice())
            {
                self.probe.targets = default_probe_targets();
            }
        }
        self.version = CONFIG_VERSION;
        true
    }
}

/// Persisted configuration manager with password cache.
pub struct ConfigStore {
    pub data_dir: PathBuf,
    pub config_path: PathBuf,
    pub key_path: PathBuf,
    pub load_error: String,
    password_cache: Mutex<BTreeMap<String, String>>,
}

impl ConfigStore {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        let data_dir = data_dir.into();
        let config_path = data_dir.join(CONFIG_FILENAME);
        let key_path = data_dir.join(KEY_FILENAME);
        Self {
            data_dir,
            config_path,
            key_path,
            load_error: String::new(),
            password_cache: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        fs::create_dir_all(&self.data_dir)?;
        fs::create_dir_all(self.data_dir.join("logs"))?;
        Ok(())
    }

    pub fn load(&mut self) -> AppConfig {
        let _ = self.ensure_dirs();
        if !self.config_path.exists() {
            let mut cfg = AppConfig::default();
            cfg.version = CONFIG_VERSION;
            cfg.ensure_account();
            return cfg;
        }
        let text = match fs::read_to_string(&self.config_path) {
            Ok(t) => t,
            Err(exc) => {
                self.backup_broken(&exc.to_string());
                let mut cfg = AppConfig::default();
                cfg.ensure_account();
                return cfg;
            }
        };
        let mut cfg: AppConfig = match serde_json::from_str(&text) {
            Ok(c) => c,
            Err(exc) => {
                self.backup_broken(&exc.to_string());
                let mut cfg = AppConfig::default();
                cfg.ensure_account();
                return cfg;
            }
        };
        cfg.normalize();
        cfg.ensure_account();
        if cfg.migrate() {
            let _ = self.save(&cfg);
        }
        cfg
    }

    fn backup_broken(&mut self, err: &str) {
        let backup = self.config_path.with_extension("json.broken");
        match fs::rename(&self.config_path, &backup) {
            Ok(()) => {
                let name = backup
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("config.json.broken");
                self.load_error = format!("配置文件损坏，已备份为 {name}：{err}");
            }
            Err(_) => {
                self.load_error = format!("配置文件损坏且无法备份：{err}");
            }
        }
    }

    pub fn save(&self, cfg: &AppConfig) -> std::io::Result<()> {
        self.ensure_dirs()?;
        let mut json = serde_json::to_string_pretty(cfg)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        json.push('\n');
        let tmp = self.config_path.with_extension("json.tmp");
        fs::write(&tmp, json.as_bytes())?;
        fs::rename(&tmp, &self.config_path)?;
        Ok(())
    }

    pub fn set_password(
        &self,
        cfg: &mut AppConfig,
        account_id: &str,
        password: &str,
    ) -> Result<(String, bool), ProtectError> {
        let res = secrets::protect(password, &self.key_path)?;
        if let Some(acc) = cfg.accounts.iter_mut().find(|a| a.id == account_id) {
            acc.password_protected = res.value.clone();
        }
        if let Ok(mut cache) = self.password_cache.lock() {
            cache.insert(account_id.to_owned(), password.to_owned());
        }
        Ok((res.backend, res.degraded))
    }

    pub fn get_password(&self, cfg: &AppConfig, account_id: &str) -> String {
        if let Ok(cache) = self.password_cache.lock()
            && let Some(pw) = cache.get(account_id)
        {
            return pw.clone();
        }
        let Some(acc) = cfg.accounts.iter().find(|a| a.id == account_id) else {
            return String::new();
        };
        if acc.password_protected.is_empty() {
            return String::new();
        }
        match secrets::unprotect(&acc.password_protected, &self.key_path) {
            Ok(res) => {
                if let Ok(mut cache) = self.password_cache.lock() {
                    cache.insert(account_id.to_owned(), res.value.clone());
                }
                res.value
            }
            Err(_) => String::new(),
        }
    }

    pub fn password_backend_note(&self, cfg: &AppConfig, account_id: &str) -> String {
        let Some(acc) = cfg.accounts.iter().find(|a| a.id == account_id) else {
            return String::new();
        };
        if acc.password_protected.is_empty() {
            return String::new();
        }
        match secrets::unprotect(&acc.password_protected, &self.key_path) {
            Ok(res) => {
                if res.degraded {
                    res.warning()
                } else {
                    res.backend
                }
            }
            Err(exc) => format!("密码无法解密：{exc}"),
        }
    }

    pub fn clear_password_cache(&self) {
        if let Ok(mut cache) = self.password_cache.lock() {
            cache.clear();
        }
    }
}

fn cli_arg_value(flag: &str) -> Option<String> {
    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        if args[i] == flag && i + 1 < args.len() {
            return Some(args[i + 1].clone());
        }
        if let Some(rest) = args[i].strip_prefix(&format!("{flag}=")) {
            return Some(rest.to_owned());
        }
        i += 1;
    }
    None
}

/// Resolve the daemon loopback API port (`--api-port`, `DRCOM_API_PORT`, or `61441`).
pub fn resolve_api_port(default_port: u16) -> u16 {
    if let Some(raw) = cli_arg_value("--api-port")
        && let Ok(p) = raw.trim().parse::<u16>()
        && p > 0
    {
        return p;
    }
    if let Ok(raw) = std::env::var("DRCOM_API_PORT")
        && let Ok(p) = raw.trim().parse::<u16>()
        && p > 0
    {
        return p;
    }
    default_port
}

/// Returns whether spawning `drcomd.exe` is disabled (`DRCOM_NO_SPAWN=1`).
pub fn spawn_disabled_by_env() -> bool {
    matches!(
        std::env::var("DRCOM_NO_SPAWN")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_unknown_keys_across_roundtrip() {
        let dir = std::env::temp_dir().join(format!("drcom_cfg_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut store = ConfigStore::new(&dir);
        store.ensure_dirs().unwrap();
        let raw = r#"{
  "version": 2,
  "future_root_flag": "keep-me",
  "accounts": [
    {
      "account": "2021012345",
      "mac": "AA:BB:CC:DD:EE:FF",
      "password_protected": "abc",
      "label": "主账号",
      "auto_login": true,
      "id": "acc1",
      "future_account_key": 42
    }
  ],
  "active_account_id": "acc1",
  "auth": {
    "server": "10.100.61.3",
    "port": 61440,
    "future_auth_key": true
  },
  "ui": {
    "close_action": "invalid_value",
    "future_ui_key": "hello"
  }
}"#;
        fs::write(&store.config_path, raw).unwrap();
        let cfg = store.load();
        assert_eq!(cfg.ui.close_action, "ask");
        assert_eq!(cfg.accounts[0].account, "2021012345");
        store.save(&cfg).unwrap();

        let saved: Value =
            serde_json::from_str(&fs::read_to_string(&store.config_path).unwrap()).unwrap();
        assert_eq!(saved["future_root_flag"], "keep-me");
        assert_eq!(saved["accounts"][0]["future_account_key"], 42);
        assert_eq!(saved["auth"]["future_auth_key"], true);
        assert_eq!(saved["ui"]["future_ui_key"], "hello");
        assert_eq!(saved["ui"]["close_action"], "ask");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrates_legacy_probe_targets_from_v1_to_v2() {
        let mut cfg = AppConfig::default();
        cfg.version = 1;
        cfg.probe.targets = vec!["10.100.61.3".to_owned()];
        assert!(cfg.migrate());
        assert_eq!(cfg.version, CONFIG_VERSION);
        assert_eq!(cfg.probe.targets, default_probe_targets());
        assert!(!cfg.migrate());
    }

    #[test]
    fn mask_account_id_matches_python() {
        assert_eq!(mask_account_id(""), "(未设置)");
        assert_eq!(mask_account_id("12"), "**");
        assert_eq!(mask_account_id("12345"), "1****");
        assert_eq!(mask_account_id("2021012345"), "20******45");
    }

    #[test]
    fn defaults_enable_auto_login() {
        let mut cfg = AppConfig::default();
        assert!(cfg.ui.auto_login_on_launch);
        let acc = cfg.ensure_account();
        assert!(acc.auto_login);

        let from_empty_acc: Account = serde_json::from_str("{}").unwrap();
        assert!(from_empty_acc.auto_login);
        let from_empty_cfg: AppConfig = serde_json::from_str("{}").unwrap();
        assert!(from_empty_cfg.ui.auto_login_on_launch);
    }
}
