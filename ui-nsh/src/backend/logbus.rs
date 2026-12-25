//! Ring-buffered, account-masked, rotating file logger.
//!
//! Mirrors `drcom/logbus.py`:
//! - In-memory ring buffer of 2000 entries for the UI virtualized log list.
//! - Rotating UTF-8 file log (`drcom-YYYYMMDD_HHMMSS.log`, 5 backups, age pruning).
//! - Conservative account masking (`\b\d{6,14}\b` -> `20****26`, leaving IPs/ports/codes intact).
//! - Independent live `protocol_hex` toggle for `PACKET` dumps.
//! - 4000-line tail export for bug reports.

use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;

pub const DEFAULT_BUFFER_SIZE: usize = 2000;
pub const EXPORT_TAIL_LINES: usize = 4000;
const MAX_BACKUPS: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogEntry {
    pub seq: u64,
    pub timestamp: i64,
    pub clock: String,
    pub level: String,
    pub message: String,
    pub is_packet: bool,
}

fn account_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b\d{6,14}\b").expect("valid account regex"))
}

/// Redact digit runs of 6..=14 chars while leaving IPs, ports, and error codes intact.
pub fn mask_text(text: &str, mask_accounts: bool) -> String {
    if !mask_accounts {
        return text.to_owned();
    }
    account_regex()
        .replace_all(text, |caps: &regex::Captures| {
            let val = &caps[0];
            if val.len() <= 4 {
                val.to_owned()
            } else {
                format!("{}{}{}", &val[..2], "*".repeat(val.len() - 4), &val[val.len() - 2..])
            }
        })
        .into_owned()
}

struct FileSink {
    path: PathBuf,
    file: File,
    bytes_written: u64,
    max_bytes: u64,
}

impl FileSink {
    fn open(path: PathBuf, max_bytes: u64) -> std::io::Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let existing = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        Ok(Self {
            path,
            file,
            bytes_written: existing,
            max_bytes: max_bytes.max(64 * 1024),
        })
    }

    fn write_line(&mut self, line: &str) {
        let needed = line.len() as u64 + 1;
        if self.bytes_written + needed > self.max_bytes {
            self.rotate();
        }
        if writeln!(self.file, "{line}").is_ok() {
            let _ = self.file.flush();
            self.bytes_written += needed;
        }
    }

    fn rotate(&mut self) {
        let base = self.path.to_string_lossy().into_owned();
        for idx in (1..MAX_BACKUPS).rev() {
            let src = PathBuf::from(format!("{base}.{idx}"));
            let dst = PathBuf::from(format!("{base}.{}", idx + 1));
            if src.exists() {
                let _ = fs::rename(&src, &dst);
            }
        }
        let first = PathBuf::from(format!("{base}.1"));
        let _ = self.file.flush();
        if let Ok(new_file) = OpenOptions::new().create(true).write(true).truncate(true).open(&self.path) {
            let _ = fs::rename(&self.path, &first);
            drop(new_file);
        }
        if let Ok(reopened) = OpenOptions::new().create(true).append(true).open(&self.path) {
            self.file = reopened;
            self.bytes_written = 0;
        }
    }
}

pub struct LogBus {
    pub log_dir: PathBuf,
    pub file_path: Option<PathBuf>,
    buffer: Mutex<VecDeque<LogEntry>>,
    buffer_cap: usize,
    seq: AtomicU64,
    mask_accounts: AtomicBool,
    protocol_hex: AtomicBool,
    file_sink: Mutex<Option<FileSink>>,
}

impl LogBus {
    pub fn new(log_dir: impl Into<PathBuf>, file_logging: bool) -> Self {
        Self::with_options(log_dir, file_logging, true, true, 14, 8.0, DEFAULT_BUFFER_SIZE)
    }

    pub fn with_options(
        log_dir: impl Into<PathBuf>,
        file_logging: bool,
        mask_accounts: bool,
        protocol_hex: bool,
        keep_days: i32,
        max_file_mb: f64,
        buffer_cap: usize,
    ) -> Self {
        let log_dir = log_dir.into();
        let (file_path, sink) = if file_logging {
            let _ = fs::create_dir_all(&log_dir);
            let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S");
            let path = log_dir.join(format!("drcom-{stamp}.log"));
            let max_bytes = (max_file_mb.max(0.5) * 1024.0 * 1024.0) as u64;
            let opened = FileSink::open(path.clone(), max_bytes).ok();
            prune_old_logs(&log_dir, Some(&path), keep_days);
            (Some(path), opened)
        } else {
            (None, None)
        };

        Self {
            log_dir,
            file_path,
            buffer: Mutex::new(VecDeque::with_capacity(buffer_cap.min(DEFAULT_BUFFER_SIZE))),
            buffer_cap: buffer_cap.max(16),
            seq: AtomicU64::new(0),
            mask_accounts: AtomicBool::new(mask_accounts),
            protocol_hex: AtomicBool::new(protocol_hex),
            file_sink: Mutex::new(sink),
        }
    }

    pub fn set_protocol_hex(&self, enabled: bool) {
        self.protocol_hex.store(enabled, Ordering::Relaxed);
    }

    pub fn protocol_hex(&self) -> bool {
        self.protocol_hex.load(Ordering::Relaxed)
    }

    pub fn set_mask_accounts(&self, enabled: bool) {
        self.mask_accounts.store(enabled, Ordering::Relaxed);
    }

    pub fn push(&self, level: &str, message: &str, is_packet: bool) {
        let mask = self.mask_accounts.load(Ordering::Relaxed);
        let safe_msg = mask_text(message, mask);
        let now = chrono::Local::now();
        let entry = LogEntry {
            seq: self.seq.fetch_add(1, Ordering::Relaxed) + 1,
            timestamp: now.timestamp(),
            clock: now.format("%H:%M:%S").to_string(),
            level: level.to_owned(),
            message: safe_msg.clone(),
            is_packet,
        };
        if let Ok(mut buf) = self.buffer.lock() {
            if buf.len() >= self.buffer_cap {
                buf.pop_front();
            }
            buf.push_back(entry);
        }
        if let Ok(mut sink_guard) = self.file_sink.lock()
            && let Some(sink) = sink_guard.as_mut()
        {
            let file_line = format!("{} {:<7} {}", now.format("%Y-%m-%d %H:%M:%S"), level, safe_msg);
            sink.write_line(&file_line);
        }
    }

    pub fn debug(&self, msg: &str) {
        self.push("DEBUG", msg, false);
    }

    pub fn info(&self, msg: &str) {
        self.push("INFO", msg, false);
    }

    pub fn warning(&self, msg: &str) {
        self.push("WARNING", msg, false);
    }

    pub fn error(&self, msg: &str) {
        self.push("ERROR", msg, false);
    }

    pub fn packet_line(&self, line: &str) {
        if !self.protocol_hex.load(Ordering::Relaxed) {
            return;
        }
        self.push("PACKET", line, true);
    }

    pub fn snapshot(&self) -> Vec<LogEntry> {
        self.buffer
            .lock()
            .map(|b| b.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn drain_since(&self, since_seq: u64) -> Vec<LogEntry> {
        self.buffer
            .lock()
            .map(|b| b.iter().filter(|e| e.seq > since_seq).cloned().collect())
            .unwrap_or_default()
    }

    pub fn export(&self, dest: &Path) -> std::io::Result<PathBuf> {
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut lines = Vec::new();
        if let Some(path) = &self.file_path
            && path.is_file()
        {
            lines.extend(tail_file_lines(path, EXPORT_TAIL_LINES));
        }
        if lines.is_empty() {
            for r in self.snapshot() {
                let dt = chrono::DateTime::from_timestamp(r.timestamp, 0)
                    .map(|u| u.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S").to_string())
                    .unwrap_or_else(|| r.clock.clone());
                lines.push(format!("{dt} {:<7} {}", r.level, r.message));
            }
        }
        let mut body = lines.join("\n");
        body.push('\n');
        fs::write(dest, body.as_bytes())?;
        Ok(dest.to_path_buf())
    }
}

pub fn tail_file_lines(path: &Path, limit: usize) -> Vec<String> {
    let Ok(file) = File::open(path) else {
        return Vec::new();
    };
    let reader = BufReader::new(file);
    let mut ring: VecDeque<String> = VecDeque::with_capacity(limit.min(EXPORT_TAIL_LINES));
    for line in reader.lines().map_while(Result::ok) {
        if ring.len() >= limit {
            ring.pop_front();
        }
        ring.push_back(line);
    }
    ring.into_iter().collect()
}

fn prune_old_logs(log_dir: &Path, current: Option<&Path>, keep_days: i32) {
    if keep_days <= 0 {
        return;
    }
    let cutoff_secs = (keep_days as u64) * 86400;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let Ok(entries) = fs::read_dir(log_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if current == Some(path.as_path()) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("drcom-") || !name.contains(".log") {
            continue;
        }
        if let Ok(meta) = entry.metadata()
            && let Ok(modified) = meta.modified()
            && let Ok(age) = modified.duration_since(UNIX_EPOCH)
            && now.saturating_sub(age.as_secs()) > cutoff_secs
        {
            let _ = fs::remove_file(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_accounts_without_breaking_ips_or_ports() {
        let s = "login account=2021012345 server=10.100.61.3:61440 code=0x03";
        let masked = mask_text(s, true);
        assert!(masked.contains("20******45"), "got: {masked}");
        assert!(masked.contains("10.100.61.3:61440"), "got: {masked}");
        assert!(masked.contains("0x03"), "got: {masked}");
        assert_eq!(mask_text(s, false), s);
    }

    #[test]
    fn ring_buffer_and_protocol_hex_toggle() {
        let bus = LogBus::with_options(std::env::temp_dir(), false, true, false, 14, 1.0, 20);
        bus.info("first 2022000111");
        bus.packet_line("-> challenge len=20");
        assert_eq!(bus.snapshot().len(), 1);
        bus.set_protocol_hex(true);
        bus.packet_line("<- challenge len=76");
        let snap = bus.snapshot();
        assert_eq!(snap.len(), 2);
        assert!(snap[0].message.contains("20******11"));
        assert!(snap[1].is_packet);
        assert_eq!(bus.drain_since(snap[0].seq).len(), 1);
    }

    #[test]
    fn export_writes_tail_lines() {
        let dir = std::env::temp_dir().join(format!("drcom_log_test_{}", std::process::id()));
        let bus = LogBus::new(&dir, true);
        for i in 0..10 {
            bus.info(&format!("line {i} acct 2023009999"));
        }
        let export_path = dir.join("exported.log");
        bus.export(&export_path).expect("export failed");
        let content = fs::read_to_string(&export_path).expect("read export");
        assert!(content.contains("20******99"));
        assert!(content.contains("line 9"));
        let _ = fs::remove_dir_all(&dir);
    }
}
