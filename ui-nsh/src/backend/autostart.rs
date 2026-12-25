//! Autostart management and shell open helpers.
//!
//! - Windows: Scheduled Task (`schtasks` UTF-16LE XML) + legacy `HKCU\...\Run` cleanup.
//! - Linux: `systemd --user` service unit + XDG autostart `.desktop` fallback.

use std::path::Path;
#[cfg(not(target_os = "windows"))]
use std::path::PathBuf;
use std::process::Command;

pub const TASK_NAME: &str = "JLU-DrCOM-NG";
pub const SYSTEMD_UNIT: &str = "jlu-drcom-ng.service";
pub const RUN_VALUE: &str = "JLU-DrCOM-NG";
pub const DESKTOP_FILE: &str = "jlu-drcom-ng.desktop";
const TASK_PRIORITY: u8 = 3;

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Build the Windows Task Scheduler XML definition (`PT0S` unlimited lifetime, priority 3).
pub fn build_task_xml(command: &str, arguments: &str, user_id: &str, working_dir: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>JLU DrCOM NG campus-network client, started at logon.</Description>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
      <UserId>{user}</UserId>
      <Delay>PT0S</Delay>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>true</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <IdleSettings>
      <StopOnIdleEnd>false</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>{TASK_PRIORITY}</Priority>
    <RestartOnFailure>
      <Interval>PT1M</Interval>
      <Count>3</Count>
    </RestartOnFailure>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{cmd}</Command>
      <Arguments>{args}</Arguments>
      <WorkingDirectory>{wd}</WorkingDirectory>
    </Exec>
  </Actions>
</Task>
"#,
        user = xml_escape(user_id),
        cmd = xml_escape(command),
        args = xml_escape(arguments),
        wd = xml_escape(working_dir),
    )
}

/// Build a Linux `systemd --user` service unit.
pub fn build_systemd_unit(command: &str, arguments: &str, working_dir: &str) -> String {
    let quoted_cmd = if command.contains(' ') {
        format!("\"{}\"", command.replace('"', "\\\""))
    } else {
        command.to_owned()
    };
    let exec = if arguments.trim().is_empty() {
        quoted_cmd
    } else {
        format!("{quoted_cmd} {}", arguments.trim())
    };
    let wd_line = if working_dir.trim().is_empty() {
        String::new()
    } else {
        format!("WorkingDirectory={}\n", working_dir.trim())
    };
    format!(
        "[Unit]\n\
Description=JLU DrCOM NG Campus Network Client\n\
After=network-online.target\n\
Wants=network-online.target\n\n\
[Service]\n\
Type=simple\n\
{wd_line}ExecStart={exec}\n\
Restart=on-failure\n\
RestartSec=5s\n\n\
[Install]\n\
WantedBy=default.target\n"
    )
}

fn is_safe_open_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

#[allow(dead_code)]
fn run_hidden(program: &str, args: &[&str]) -> (bool, String) {
    let mut cmd = Command::new(program);
    cmd.args(args);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    match cmd.output() {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let msg = if !stderr.trim().is_empty() {
                stderr.trim().to_owned()
            } else {
                stdout.trim().to_owned()
            };
            (out.status.success(), msg)
        }
        Err(e) => (false, e.to_string()),
    }
}

pub fn is_autostart_enabled() -> bool {
    #[cfg(target_os = "windows")]
    {
        task_exists() || legacy_run_exists()
    }
    #[cfg(not(target_os = "windows"))]
    {
        systemd_service_exists() || xdg_desktop_exists()
    }
}

pub fn enable_autostart() -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| format!("无法获取当前程序路径：{e}"))?;
    let workdir = exe
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let exe_str = exe.to_string_lossy().into_owned();

    #[cfg(target_os = "windows")]
    {
        let user_id = current_windows_user();
        let xml = build_task_xml(&exe_str, "--autostart --minimized", &user_id, &workdir);
        let tmp_path = std::env::temp_dir().join(format!("jlu-drcom-task-{}.xml", std::process::id()));
        write_utf16_le_bom(&tmp_path, &xml).map_err(|e| format!("无法写入任务定义：{e}"))?;
        let tmp_s = tmp_path.to_string_lossy().into_owned();
        let (ok, msg) = run_hidden("schtasks", &["/Create", "/TN", TASK_NAME, "/XML", &tmp_s, "/F"]);
        let _ = std::fs::remove_file(&tmp_path);
        if ok {
            // Remove any legacy Run key so the app isn't launched twice at logon.
            let _ = remove_legacy_run_key();
            Ok(format!("已注册计划任务「{TASK_NAME}」（登录时启动，无延迟）"))
        } else {
            Err(format!("注册计划任务失败：{msg}"))
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        if systemd_available() {
            let unit_path = systemd_unit_path();
            if let Some(parent) = unit_path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("创建 systemd 目录失败：{e}"))?;
            }
            let content = build_systemd_unit(&exe_str, "--autostart --minimized", &workdir);
            std::fs::write(&unit_path, content)
                .map_err(|e| format!("写入 systemd unit 失败：{e}"))?;
            let _ = run_hidden("systemctl", &["--user", "daemon-reload"]);
            let (ok, msg) = run_hidden("systemctl", &["--user", "enable", SYSTEMD_UNIT]);
            if !ok {
                return Err(format!("启用 systemd 用户服务失败：{msg}"));
            }
            let _ = std::fs::remove_file(xdg_desktop_path());
            Ok(format!("已启用 systemd 用户服务「{SYSTEMD_UNIT}」"))
        } else {
            let path = xdg_desktop_path();
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("创建 autostart 目录失败：{e}"))?;
            }
            let desktop = format!(
                "[Desktop Entry]\n\
Type=Application\n\
Name=JLU DrCOM NG\n\
Comment=吉林大学校园网认证客户端\n\
Exec=\"{exe_str}\" --autostart --minimized\n\
X-GNOME-Autostart-enabled=true\n\
Terminal=false\n"
            );
            std::fs::write(&path, desktop).map_err(|e| format!("写入 {} 失败：{e}", path.display()))?;
            Ok(format!("已写入 {}", path.display()))
        }
    }
}

pub fn disable_autostart() -> Result<String, String> {
    #[cfg(target_os = "windows")]
    {
        let (ok, msg) = run_hidden("schtasks", &["/Delete", "/TN", TASK_NAME, "/F"]);
        let _ = remove_legacy_run_key();
        if ok || msg.to_lowercase().contains("cannot find") || msg.contains("找不到") {
            Ok("已取消开机自启（已清理计划任务与旧版 Run 项）".to_owned())
        } else {
            Err(format!("删除计划任务失败：{msg}"))
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = run_hidden("systemctl", &["--user", "disable", "--now", SYSTEMD_UNIT]);
        let _ = std::fs::remove_file(systemd_unit_path());
        let _ = std::fs::remove_file(xdg_desktop_path());
        let _ = run_hidden("systemctl", &["--user", "daemon-reload"]);
        Ok("已取消开机自启".to_owned())
    }
}

pub fn open_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() || !is_safe_open_url(trimmed) {
        return false;
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", trimmed])
            .creation_flags(0x0800_0000)
            .spawn()
            .is_ok()
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("open").arg(trimmed).spawn().is_ok()
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        Command::new("xdg-open").arg(trimmed).spawn().is_ok()
    }
}

pub fn open_in_file_manager(path: &Path) -> bool {
    #[cfg(target_os = "windows")]
    {
        let mut cmd = Command::new("explorer");
        if path.is_file() {
            cmd.arg(format!("/select,{}", path.display()));
        } else {
            cmd.arg(path);
        }
        cmd.spawn().is_ok()
    }
    #[cfg(target_os = "macos")]
    {
        if path.is_file() {
            Command::new("open").args(["-R"]).arg(path).spawn().is_ok()
        } else {
            Command::new("open").arg(path).spawn().is_ok()
        }
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        let target = if path.is_file() {
            path.parent().unwrap_or(path)
        } else {
            path
        };
        Command::new("xdg-open").arg(target).spawn().is_ok()
    }
}

const EMBEDDED_TROUBLESHOOTING_MD: &str = include_str!("../../assets/troubleshooting.md");

pub fn read_troubleshooting_guide_from(exe_dir: Option<&Path>, cwd: Option<&Path>) -> String {
    let mut candidates = Vec::new();
    if let Some(dir) = exe_dir {
        candidates.push(dir.join("docs").join("troubleshooting.md"));
        candidates.push(dir.join("troubleshooting.md"));
        candidates.push(dir.join("assets").join("troubleshooting.md"));
        candidates.push(dir.join("nsh").join("assets").join("troubleshooting.md"));
        candidates.push(dir.join("_internal").join("docs").join("troubleshooting.md"));
        candidates.push(dir.join("..").join("..").join("assets").join("troubleshooting.md"));
        candidates.push(
            dir.join("..")
                .join("..")
                .join("..")
                .join("docs")
                .join("troubleshooting.md"),
        );
        candidates.push(
            dir.join("..")
                .join("..")
                .join("..")
                .join("ui-nsh")
                .join("assets")
                .join("troubleshooting.md"),
        );
    }
    if let Some(dir) = cwd {
        candidates.push(dir.join("docs").join("troubleshooting.md"));
        candidates.push(dir.join("assets").join("troubleshooting.md"));
        candidates.push(dir.join("..").join("docs").join("troubleshooting.md"));
    }
    for p in candidates {
        if let Ok(text) = std::fs::read_to_string(&p)
            && !text.is_empty()
        {
            return text;
        }
    }
    EMBEDDED_TROUBLESHOOTING_MD.to_owned()
}

pub fn read_troubleshooting_guide() -> String {
    let exe_path = std::env::current_exe().ok();
    let exe_dir = exe_path.as_deref().and_then(Path::parent);
    let cwd = std::env::current_dir().ok();
    read_troubleshooting_guide_from(exe_dir, cwd.as_deref())
}

// ---------------------------------------------------------------------------
// Windows helpers
// ---------------------------------------------------------------------------
#[cfg(target_os = "windows")]
fn current_windows_user() -> String {
    let domain = std::env::var("USERDOMAIN").unwrap_or_default();
    let user = std::env::var("USERNAME").unwrap_or_default();
    if !domain.is_empty() && !user.is_empty() {
        format!("{domain}\\{user}")
    } else {
        user
    }
}

#[cfg(target_os = "windows")]
fn write_utf16_le_bom(path: &Path, content: &str) -> std::io::Result<()> {
    let mut bytes = Vec::with_capacity(2 + content.len() * 2);
    bytes.extend_from_slice(&[0xFF, 0xFE]);
    for u in content.encode_utf16() {
        bytes.extend_from_slice(&u.to_le_bytes());
    }
    std::fs::write(path, bytes)
}

#[cfg(target_os = "windows")]
pub fn task_exists() -> bool {
    run_hidden("schtasks", &["/Query", "/TN", TASK_NAME]).0
}

#[cfg(target_os = "windows")]
pub fn task_command() -> String {
    if !task_exists() {
        return String::new();
    }
    let ps = format!(
        "(Get-ScheduledTask -TaskName '{TASK_NAME}').Actions | ForEach-Object {{ $_.Execute + ' ' + $_.Arguments }}"
    );
    let (ok, out) = run_hidden("powershell", &["-NoProfile", "-Command", &ps]);
    if ok { out } else { String::new() }
}

#[cfg(target_os = "windows")]
fn to_wide_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(target_os = "windows")]
pub fn legacy_run_exists() -> bool {
    use windows_sys::Win32::System::Registry::{
        HKEY_CURRENT_USER, KEY_READ, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
    };
    let subkey = to_wide_z(r"Software\Microsoft\Windows\CurrentVersion\Run");
    let value = to_wide_z(RUN_VALUE);
    unsafe {
        let mut hkey = std::ptr::null_mut();
        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut hkey) != 0 {
            return false;
        }
        let mut size: u32 = 0;
        let rc = RegQueryValueExW(
            hkey,
            value.as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut size,
        );
        RegCloseKey(hkey);
        rc == 0
    }
}

#[cfg(target_os = "windows")]
pub fn remove_legacy_run_key() -> bool {
    use windows_sys::Win32::System::Registry::{
        HKEY_CURRENT_USER, KEY_SET_VALUE, RegCloseKey, RegDeleteValueW, RegOpenKeyExW,
    };
    let subkey = to_wide_z(r"Software\Microsoft\Windows\CurrentVersion\Run");
    let value = to_wide_z(RUN_VALUE);
    unsafe {
        let mut hkey = std::ptr::null_mut();
        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_SET_VALUE, &mut hkey) != 0 {
            return false;
        }
        let rc = RegDeleteValueW(hkey, value.as_ptr());
        RegCloseKey(hkey);
        rc == 0
    }
}

// ---------------------------------------------------------------------------
// Linux helpers
// ---------------------------------------------------------------------------
#[cfg(not(target_os = "windows"))]
pub fn systemd_unit_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let home = std::env::var_os("HOME").unwrap_or_else(|| "/tmp".into());
            PathBuf::from(home).join(".config")
        });
    base.join("systemd").join("user").join(SYSTEMD_UNIT)
}

#[cfg(not(target_os = "windows"))]
pub fn xdg_desktop_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let home = std::env::var_os("HOME").unwrap_or_else(|| "/tmp".into());
            PathBuf::from(home).join(".config")
        });
    base.join("autostart").join(DESKTOP_FILE)
}

#[cfg(not(target_os = "windows"))]
pub fn systemd_available() -> bool {
    run_hidden("systemctl", &["--user", "show-environment"]).0
}

#[cfg(not(target_os = "windows"))]
pub fn systemd_service_exists() -> bool {
    systemd_unit_path().exists()
}

#[cfg(not(target_os = "windows"))]
pub fn systemd_service_command() -> String {
    let Ok(text) = std::fs::read_to_string(systemd_unit_path()) else {
        return String::new();
    };
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("ExecStart=") {
            return rest.trim().to_owned();
        }
    }
    String::new()
}

#[cfg(not(target_os = "windows"))]
pub fn xdg_desktop_exists() -> bool {
    xdg_desktop_path().exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_xml_escapes_and_sets_lifetime() {
        let xml = build_task_xml(
            r#"C:\Apps\A&B\jlu-drcom.exe"#,
            "--autostart --minimized",
            r#"CORP\alice"#,
            r#"C:\Apps\A&B"#,
        );
        assert!(xml.contains("A&amp;B"));
        assert!(xml.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(xml.contains("<Priority>3</Priority>"));
        assert!(xml.contains("<RestartOnFailure>"));
    }

    #[test]
    fn systemd_unit_format() {
        let unit = build_systemd_unit("/opt/jlu drcom/app", "--autostart", "/opt/jlu drcom");
        assert!(unit.contains("WorkingDirectory=/opt/jlu drcom"));
        assert!(unit.contains("ExecStart=\"/opt/jlu drcom/app\" --autostart"));
        assert!(unit.contains("Restart=on-failure"));
    }

    #[test]
    fn open_url_rejects_non_http() {
        assert!(is_safe_open_url("https://github.com/hZsFN/jlu-drcom-ng"));
        assert!(is_safe_open_url("http://127.0.0.1:8848/status"));
        assert!(!is_safe_open_url("file:///etc/passwd"));
        assert!(!is_safe_open_url("javascript:alert(1)"));
        assert!(!open_url("file:///C:/Windows/System32/calc.exe"));
    }

    #[test]
    fn troubleshooting_guide_reads_disk_or_embedded_fallback() {
        let empty = std::env::temp_dir().join(format!("drcom_empty_guide_{}", std::process::id()));
        let text = read_troubleshooting_guide_from(Some(&empty), None);
        assert!(!text.is_empty(), "embedded fallback must return guide text");

        let custom = std::env::temp_dir().join(format!("drcom_custom_guide_{}", std::process::id()));
        std::fs::create_dir_all(custom.join("docs")).unwrap();
        std::fs::write(custom.join("docs").join("troubleshooting.md"), "# Custom Guide").unwrap();
        assert_eq!(
            read_troubleshooting_guide_from(Some(&custom), None),
            "# Custom Guide"
        );
        let _ = std::fs::remove_dir_all(&custom);
    }
}
