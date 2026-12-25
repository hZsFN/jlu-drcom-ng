//! Runs the Pure Rust JLU DrCOM NG application on the native desktop backend.

#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

#[cfg(target_os = "linux")]
use nsh_platform_linux as platform;
#[cfg(target_os = "macos")]
use nsh_platform_macos as platform;
#[cfg(target_os = "windows")]
use nsh_platform_windows as platform;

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
    /// instance was woken and this process should exit cleanly with code 0.
    pub fn acquire_or_wake() -> Option<Guard> {
        let name: Vec<u16> = "Local\\JLU-DrCOM-NG-NSH-SingleInstance\0"
            .encode_utf16()
            .collect();
        let handle = unsafe { CreateMutexW(ptr::null(), 0, name.as_ptr()) };
        if handle.is_null() {
            return Some(Guard(ptr::null_mut()));
        }
        let last_err = unsafe { GetLastError() };
        if last_err == ERROR_ALREADY_EXISTS {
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
            unsafe { CloseHandle(handle) };
            return None;
        }
        Some(Guard(handle))
    }

    pub fn should_enforce() -> bool {
        let args: Vec<String> = std::env::args().collect();
        if args.iter().any(|a| a == "--no-single-instance") {
            return false;
        }
        if args
            .iter()
            .any(|a| a == "--data-dir" || a.starts_with("--data-dir="))
        {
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

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
fn main() -> std::process::ExitCode {
    env_logger::init();
    #[cfg(target_os = "windows")]
    let _instance_guard = if single_instance::should_enforce() {
        match single_instance::acquire_or_wake() {
            Some(g) => Some(g),
            None => return std::process::ExitCode::SUCCESS,
        }
    } else {
        None
    };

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
