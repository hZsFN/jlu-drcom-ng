//! Runs the Pure Rust JLU DrCOM NG application on the native desktop backend.

#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

#[cfg(target_os = "linux")]
use nsh_platform_linux as platform;
#[cfg(target_os = "macos")]
use nsh_platform_macos as platform;
#[cfg(target_os = "windows")]
use nsh_platform_windows as platform;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct CliFlags {
    autostart: bool,
    minimized: bool,
    no_tray: bool,
    no_single_instance: bool,
    has_data_dir_arg: bool,
}

impl CliFlags {
    fn start_minimized(&self) -> bool {
        self.autostart || self.minimized
    }
}

fn parse_cli_flags(args: &[String]) -> CliFlags {
    let mut flags = CliFlags::default();
    let mut iter = args.iter().skip(1);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--autostart" => flags.autostart = true,
            "--minimized" => flags.minimized = true,
            "--no-tray" => flags.no_tray = true,
            "--no-single-instance" => flags.no_single_instance = true,
            "--data-dir" => {
                flags.has_data_dir_arg = true;
                let _ = iter.next();
            }
            "--api-port" => {
                let _ = iter.next();
            }
            other if other.starts_with("--data-dir=") => {
                flags.has_data_dir_arg = true;
            }
            _ => {}
        }
    }
    flags
}

#[cfg(target_os = "windows")]
mod single_instance {
    use std::ffi::c_void;
    use std::ptr;

    const ERROR_ALREADY_EXISTS: u32 = 183;
    const SW_RESTORE: i32 = 9;
    const SW_SHOW: i32 = 5;

    type Bool = i32;
    type Hwnd = *mut c_void;
    type Handle = *mut c_void;
    type Lparam = isize;
    type EnumWindowsProc = unsafe extern "system" fn(Hwnd, Lparam) -> Bool;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateMutexW(attrs: *const c_void, initial_owner: Bool, name: *const u16) -> Handle;
        fn GetLastError() -> u32;
        fn GetCurrentProcessId() -> u32;
        fn CloseHandle(handle: Handle) -> Bool;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn EnumWindows(cb: EnumWindowsProc, lparam: Lparam) -> Bool;
        fn GetWindowTextW(hwnd: Hwnd, buf: *mut u16, max_count: i32) -> i32;
        fn GetWindowThreadProcessId(hwnd: Hwnd, pid: *mut u32) -> u32;
        fn IsWindowVisible(hwnd: Hwnd) -> Bool;
        fn IsIconic(hwnd: Hwnd) -> Bool;
        fn ShowWindow(hwnd: Hwnd, cmd: i32) -> Bool;
        fn SetForegroundWindow(hwnd: Hwnd) -> Bool;
        fn AllowSetForegroundWindow(pid: u32) -> Bool;
    }

    struct Match {
        hwnd: Hwnd,
        pid: u32,
        self_pid: u32,
    }

    unsafe extern "system" fn enum_cb(hwnd: Hwnd, lparam: Lparam) -> Bool {
        let m = unsafe { &mut *(lparam as *mut Match) };
        let visible = unsafe { IsWindowVisible(hwnd) != 0 };
        let iconic = unsafe { IsIconic(hwnd) != 0 };
        if !visible && !iconic {
            return 1;
        }
        let mut buf = [0u16; 256];
        let len = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
        if len <= 0 {
            return 1;
        }
        let title = String::from_utf16_lossy(&buf[..len as usize]);
        if title.starts_with("JLU DrCOM") || title == "jlu_drcom_app" {
            let mut pid: u32 = 0;
            unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
            if pid != 0 && pid != m.self_pid {
                m.hwnd = hwnd;
                m.pid = pid;
                return 0;
            }
        }
        1
    }

    pub struct Guard(Handle);

    impl Drop for Guard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { CloseHandle(self.0) };
                self.0 = ptr::null_mut();
            }
        }
    }

    /// Returns `Some(guard)` if we are the primary instance, or `None` if an existing
    /// instance is already running (restoring & focusing its window only when `wake_existing`).
    pub fn acquire_or_wake(wake_existing: bool) -> Option<Guard> {
        let name: Vec<u16> = "Local\\JLU-DrCOM-NG-NSH-SingleInstance\0"
            .encode_utf16()
            .collect();
        let handle = unsafe { CreateMutexW(ptr::null(), 0, name.as_ptr()) };
        if handle.is_null() {
            return Some(Guard(ptr::null_mut()));
        }
        let last_err = unsafe { GetLastError() };
        if last_err == ERROR_ALREADY_EXISTS {
            if wake_existing {
                let mut m = Match {
                    hwnd: ptr::null_mut(),
                    pid: 0,
                    self_pid: unsafe { GetCurrentProcessId() },
                };
                unsafe { EnumWindows(enum_cb, (&mut m as *mut Match) as Lparam) };
                if !m.hwnd.is_null() {
                    unsafe {
                        AllowSetForegroundWindow(m.pid);
                        if IsIconic(m.hwnd) != 0 {
                            ShowWindow(m.hwnd, SW_RESTORE);
                        } else {
                            ShowWindow(m.hwnd, SW_SHOW);
                        }
                        SetForegroundWindow(m.hwnd);
                    }
                }
            }
            unsafe { CloseHandle(handle) };
            return None;
        }
        Some(Guard(handle))
    }

    pub fn should_enforce(flags: &super::CliFlags) -> bool {
        if flags.no_single_instance || flags.has_data_dir_arg {
            return false;
        }
        if let Ok(d) = std::env::var("DRCOM_DATA_DIR")
            && !d.trim().is_empty()
        {
            return false;
        }
        true
    }
}

/// Fast headless tray-only boot for `--autostart` / `--minimized` on Windows.
/// Returns `true` when `drcomd.exe` is already running or was launched cleanly,
/// meaning the GUI window should NOT be created at all.
#[cfg(target_os = "windows")]
fn try_boot_tray_only() -> bool {
    use nsh_app_ui_nsh::backend::config::{ConfigStore, default_data_dir, resolve_api_port};
    use nsh_app_ui_nsh::backend::daemon;

    let data_dir = default_data_dir();
    let api_port = resolve_api_port(daemon::DEFAULT_API_PORT);
    let mut cfg_store = ConfigStore::new(&data_dir);
    let cfg = cfg_store.load();

    if !cfg.auth.native_core {
        return false;
    }
    if daemon::daemon_is_up(api_port) {
        return true;
    }
    if daemon::daemon_path().is_none() {
        return false;
    }

    let want_auto_login = cfg.ui.auto_login_on_launch
        && cfg
            .active_account()
            .is_some_and(|a| a.auto_login && a.has_password());
    let start_idle = !want_auto_login;

    match daemon::spawn_daemon_with_mode(&cfg_store.config_path, api_port, true, start_idle) {
        Ok(_child) => true,
        Err(_) => false,
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
fn main() -> std::process::ExitCode {
    env_logger::init();
    let args: Vec<String> = std::env::args().collect();
    let flags = parse_cli_flags(&args);
    let start_minimized = flags.start_minimized();

    #[cfg(target_os = "windows")]
    let _instance_guard = if single_instance::should_enforce(&flags) {
        match single_instance::acquire_or_wake(!start_minimized) {
            Some(g) => Some(g),
            None => return std::process::ExitCode::SUCCESS,
        }
    } else {
        None
    };

    #[cfg(target_os = "windows")]
    if start_minimized && !flags.no_tray && try_boot_tray_only() {
        return std::process::ExitCode::SUCCESS;
    }

    let _ = start_minimized;
    platform::run_app(
        platform::AppSource::Rust(platform::Root::of::<nsh_app_ui_nsh::App>()),
        platform::AppOptions {
            title: "JLU DrCOM NG · 吉林大学校园网认证".to_owned(),
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            app_id: "io.github.hzsfn.jlu-drcom-ng".to_owned(),
            size: (1120, 780),
            ..Default::default()
        },
    )
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
compile_error!(
    "Run this binary on macOS, Windows or Linux; use the TSX entry with nsh run for iOS and Android."
);

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|&v| v.to_owned()).collect()
    }

    #[test]
    fn parse_cli_flags_recognizes_autostart_minimized_and_overrides() {
        let f1 = parse_cli_flags(&s(&["JLU-DrCOM-NG.exe", "--autostart", "--minimized"]));
        assert!(f1.autostart);
        assert!(f1.minimized);
        assert!(f1.start_minimized());
        assert!(!f1.no_tray);
        assert!(!f1.has_data_dir_arg);

        let f2 = parse_cli_flags(&s(&[
            "JLU-DrCOM-NG.exe",
            "--no-tray",
            "--no-single-instance",
            "--data-dir",
            r"C:\tmp\d",
            "--api-port",
            "61455",
        ]));
        assert!(!f2.start_minimized());
        assert!(f2.no_tray);
        assert!(f2.no_single_instance);
        assert!(f2.has_data_dir_arg);

        let f3 = parse_cli_flags(&s(&["JLU-DrCOM-NG.exe", "--data-dir=C:\\tmp\\d2", "--minimized"]));
        assert!(f3.start_minimized());
        assert!(f3.has_data_dir_arg);
    }
}
