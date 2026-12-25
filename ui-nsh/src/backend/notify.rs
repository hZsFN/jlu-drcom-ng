//! Out-of-band notification channels: desktop toast, HTTP webhook POST,
//! and external command hook with injection-safe per-token substitution.

use std::process::Command;
use std::thread;
use std::time::Duration;

use serde_json::json;

use crate::backend::config::NotifyConfig;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotifyEvent {
    pub kind: String,
    pub title: String,
    pub body: String,
    pub detail: String,
}

impl NotifyEvent {
    pub fn new(
        kind: impl Into<String>,
        title: impl Into<String>,
        body: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            kind: kind.into(),
            title: title.into(),
            body: body.into(),
            detail: detail.into(),
        }
    }

    pub fn to_json(&self) -> serde_json::Value {
        json!({
            "event": self.kind,
            "title": self.title,
            "body": self.body,
            "detail": self.detail,
        })
    }
}

pub fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

pub fn is_valid_webhook_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

/// Split a command template into argv tokens respecting quotes, BEFORE placeholder substitution.
pub fn split_command_template(template: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = template.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '\\' if in_double => {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            c if c.is_whitespace() && !in_single && !in_double => {
                if !current.is_empty() {
                    args.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        args.push(current);
    }
    args
}

/// Render an external hook command safely: tokenize first, substitute per token second.
pub fn render_command_argv(template: &str, ev: &NotifyEvent) -> Vec<String> {
    split_command_template(template)
        .into_iter()
        .map(|tok| {
            tok.replace("{event}", &ev.kind)
                .replace("{title}", &ev.title)
                .replace("{body}", &ev.body)
                .replace("{detail}", &ev.detail)
        })
        .collect()
}

/// Dispatch a notification event asynchronously across all configured sinks.
pub fn dispatch(cfg: &NotifyConfig, ev: &NotifyEvent) {
    if !cfg.notify_on.is_empty() && !cfg.notify_on.iter().any(|k| k == &ev.kind) {
        return;
    }
    if cfg.desktop {
        let ev_c = ev.clone();
        let _ = thread::Builder::new()
            .name("drcom-toast".to_owned())
            .spawn(move || send_desktop_toast(&ev_c));
    }
    if !cfg.webhook.trim().is_empty() {
        let url = cfg.webhook.trim().to_owned();
        let ev_c = ev.clone();
        let _ = thread::Builder::new()
            .name("drcom-webhook".to_owned())
            .spawn(move || send_webhook(&url, &ev_c));
    }
    if !cfg.command.trim().is_empty() {
        let tpl = cfg.command.clone();
        let ev_c = ev.clone();
        let _ = thread::Builder::new()
            .name("drcom-notify-cmd".to_owned())
            .spawn(move || run_command(&tpl, &ev_c));
    }
}

fn send_desktop_toast(ev: &NotifyEvent) {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const TOAST_PS: &str = r#"
$ErrorActionPreference = 'Stop'
[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType=WindowsRuntime] > $null
[Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType=WindowsRuntime] > $null
$xml = New-Object Windows.Data.Xml.Dom.XmlDocument
$xml.LoadXml($env:DRCOM_TOAST_XML)
$toast = New-Object Windows.UI.Notifications.ToastNotification $xml
[Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier($env:DRCOM_TOAST_APPID).Show($toast)
"#;
        let xml = format!(
            "<toast><visual><binding template='ToastGeneric'><text>{}</text><text>{}</text></binding></visual></toast>",
            xml_escape(&ev.title),
            xml_escape(&ev.body),
        );
        let _ = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", TOAST_PS])
            .env("DRCOM_TOAST_XML", xml)
            .env(
                "DRCOM_TOAST_APPID",
                r"{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\WindowsPowerShell\v1.0\powershell.exe",
            )
            .creation_flags(0x0800_0000)
            .output();
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = Command::new("notify-send")
            .args(["-a", "JLU DrCOM NG", &ev.title, &ev.body])
            .output();
    }
}

fn send_webhook(url: &str, ev: &NotifyEvent) {
    if !is_valid_webhook_url(url) {
        return;
    }
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(8)))
        .build()
        .new_agent();
    let _ = agent
        .post(url)
        .header("Content-Type", "application/json; charset=utf-8")
        .send_json(ev.to_json());
}

fn run_command(template: &str, ev: &NotifyEvent) {
    let argv = render_command_argv(template, ev);
    let Some((prog, args)) = argv.split_first() else {
        return;
    };
    let mut cmd = Command::new(prog);
    cmd.args(args);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let _ = cmd.output();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_escape_handles_all_entities() {
        assert_eq!(xml_escape("<a&b>\"'"), "&lt;a&amp;b&gt;&quot;&apos;");
    }

    #[test]
    fn webhook_url_validation() {
        assert!(is_valid_webhook_url("https://hook.example/drcom"));
        assert!(is_valid_webhook_url("http://127.0.0.1:9000/hook"));
        assert!(!is_valid_webhook_url("file:///etc/passwd"));
        assert!(!is_valid_webhook_url("ftp://example.com"));
    }

    #[test]
    fn command_argv_prevents_quote_injection() {
        let ev = NotifyEvent::new("online", "OK\" --evil", "IP 10.0.0.1", "detail");
        let argv = render_command_argv("notify-send \"{title}\" --body={body}", &ev);
        assert_eq!(argv, vec!["notify-send", "OK\" --evil", "--body=IP 10.0.0.1"]);
    }
}
