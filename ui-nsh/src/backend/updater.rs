//! GitHub Releases updater with HTTPS-only mirror validation, SHA-256 verification,
//! and platform asset selection / apply flow matching `drcom/updater.py`.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::backend::APP_VERSION;

pub const GITHUB_OWNER: &str = "hZsFN";
pub const GITHUB_REPO: &str = "jlu-drcom-ng";
pub const RELEASES_API: &str = "https://api.github.com/repos/hZsFN/jlu-drcom-ng/releases?per_page=20";
pub const LATEST_RELEASE_API: &str = "https://api.github.com/repos/hZsFN/jlu-drcom-ng/releases/latest";
pub const RELEASES_PAGE_URL: &str = "https://github.com/hZsFN/jlu-drcom-ng/releases";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub version: String,
    pub tag: String,
    pub name: String,
    pub body: String,
    pub published_at: String,
    pub html_url: String,
    pub asset_name: Option<String>,
    pub asset_url: Option<String>,
    pub asset_sha256: Option<String>,
    pub asset_size: u64,
    pub can_auto_install: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub name: String,
    pub url: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyResult {
    pub started: bool,
    pub should_exit: bool,
    pub kind: String,
    pub message: String,
}

/// Comparable parsed version `(core_nums, is_stable, pre_rank, pre_num)`.
pub fn parse_version(raw: &str) -> (Vec<u32>, u8, u8, u32) {
    let re = Regex::new(
        r"(?i)^\s*v?(?P<core>\d+(?:\.\d+)*)(?:[-+.]?(?P<pre_tag>alpha|beta|rc|a|b)[.-]?(?P<pre_num>\d*))?",
    )
    .expect("valid regex");
    let Some(caps) = re.captures(raw) else {
        return (vec![0, 0, 0], 0, 0, 0);
    };
    let mut core: Vec<u32> = caps["core"]
        .split('.')
        .filter_map(|p| p.parse::<u32>().ok())
        .collect();
    while core.len() < 3 {
        core.push(0);
    }
    let Some(pre_tag) = caps.name("pre_tag") else {
        return (core, 1, 99, 0);
    };
    let rank = match pre_tag.as_str().to_ascii_lowercase().as_str() {
        "a" | "alpha" => 1,
        "b" | "beta" => 2,
        "rc" => 3,
        _ => 0,
    };
    let pre_num = caps
        .name("pre_num")
        .and_then(|m| m.as_str().parse::<u32>().ok())
        .unwrap_or(0);
    (core, 0, rank, pre_num)
}

pub fn is_newer(latest: &str, current: &str) -> bool {
    parse_version(latest) > parse_version(current)
}

/// Ensure a URL uses HTTPS and has a non-empty host.
pub fn ensure_https_url(url: &str) -> Result<String, String> {
    let trimmed = url.trim();
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return Err(format!("出于安全考虑仅允许 HTTPS 更新地址：{trimmed}"));
    };
    let authority = rest.split('/').next().unwrap_or("");
    if !scheme.eq_ignore_ascii_case("https") || authority.is_empty() {
        return Err(format!("出于安全考虑仅允许 HTTPS 更新地址：{trimmed}"));
    }
    Ok(trimmed.to_owned())
}

/// Optionally prepend a validated HTTPS-only mirror prefix.
pub fn apply_mirror(url: &str, mirror_prefix: &str) -> Result<String, String> {
    let clean_url = ensure_https_url(url)?;
    let prefix = mirror_prefix.trim();
    if prefix.is_empty() {
        return Ok(clean_url);
    }
    let clean_prefix = ensure_https_url(prefix)
        .map_err(|_| format!("镜像前缀必须使用 HTTPS 协议：{prefix}"))?;
    if clean_url.starts_with(&clean_prefix) {
        return Ok(clean_url);
    }
    Ok(format!("{}/{}", clean_prefix.trim_end_matches('/'), clean_url))
}

/// Parse `SHA256SUMS.txt` into `filename -> lowercase_64hex`.
pub fn parse_sha256sums(text: &str) -> BTreeMap<String, String> {
    let re = Regex::new(r"^\s*([0-9a-fA-F]{64})\s+[* ]?(.+?)\s*$").expect("valid regex");
    let mut out = BTreeMap::new();
    for line in text.lines() {
        if let Some(caps) = re.captures(line) {
            let digest = caps[1].to_ascii_lowercase();
            let raw_name = caps[2].trim();
            if let Some(name) = Path::new(raw_name).file_name().and_then(|s| s.to_str()) {
                out.insert(name.to_owned(), digest);
            }
        }
    }
    out
}

fn path_is_dev_build(path: &Path) -> bool {
    let norm = path.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
    norm.ends_with("/target/debug")
        || norm.ends_with("/target/release")
        || norm.contains("/target/debug/")
        || norm.contains("/target/release/")
}

fn path_is_program_install_dir(path: &Path) -> bool {
    let norm = path
        .to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_ascii_lowercase();
    if norm.contains("/program files/") || norm.contains("/program files (x86)/") {
        return true;
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let programs = format!(
            "{}/programs/",
            local.replace('\\', "/").trim_end_matches('/').to_ascii_lowercase()
        );
        if norm.starts_with(&programs) {
            return true;
        }
    }
    false
}

fn has_uninstaller_exe(dir: &Path) -> bool {
    if dir.join("unins000.exe").exists() {
        return true;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        name.starts_with("unins") && name.ends_with(".exe")
    })
}

#[cfg(target_os = "windows")]
fn inno_registry_matches(base: &Path) -> bool {
    use windows_sys::Win32::System::Registry::{
        HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, RegCloseKey, RegOpenKeyExW,
        RegQueryValueExW,
    };
    let subkey: Vec<u16> = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{8F3A2B14-6C5D-4E7A-9B21-3D4F5E6A7B8C}_is1"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let val_name: Vec<u16> = "InstallLocation"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let resolved = base
        .to_string_lossy()
        .trim_end_matches(['\\', '/'])
        .to_ascii_lowercase();

    for root in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        unsafe {
            let mut hkey = std::ptr::null_mut();
            if RegOpenKeyExW(root, subkey.as_ptr(), 0, KEY_READ, &mut hkey) != 0 {
                continue;
            }
            let mut buf = vec![0_u16; 512];
            let mut byte_len = (buf.len() * 2) as u32;
            let rc = RegQueryValueExW(
                hkey,
                val_name.as_ptr(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &mut byte_len,
            );
            RegCloseKey(hkey);
            if rc == 0 {
                let u16_len = (byte_len as usize / 2).min(buf.len());
                let slice = &buf[..u16_len];
                let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
                let loc = String::from_utf16_lossy(&slice[..end])
                    .trim_end_matches(['\\', '/'])
                    .to_ascii_lowercase();
                if loc == resolved {
                    return true;
                }
            }
        }
    }
    false
}

#[cfg(not(target_os = "windows"))]
fn inno_registry_matches(_base: &Path) -> bool {
    false
}

pub fn detect_install_kind(app_dir: Option<&Path>) -> &'static str {
    let base = match app_dir {
        Some(p) => p.to_path_buf(),
        None => match std::env::current_exe() {
            Ok(exe) => exe.parent().map(Path::to_path_buf).unwrap_or_default(),
            Err(_) => return "source",
        },
    };
    if base.as_os_str().is_empty() {
        return "source";
    }
    if cfg!(target_os = "windows") {
        if path_is_dev_build(&base) {
            return "source";
        }
        if has_uninstaller_exe(&base)
            || path_is_program_install_dir(&base)
            || (app_dir.is_none() && inno_registry_matches(&base))
        {
            return "windows_installer";
        }
        "windows_portable"
    } else if cfg!(target_os = "linux") {
        if path_is_dev_build(&base) {
            "source"
        } else {
            "linux_bundle"
        }
    } else {
        "source"
    }
}

pub fn select_asset(assets: &[ReleaseAsset], install_kind: &str, arch: &str) -> Option<ReleaseAsset> {
    let candidates: Vec<&ReleaseAsset> = assets
        .iter()
        .filter(|a| a.name != "SHA256SUMS.txt" && a.name != "SHA256SUMS")
        .collect();
    if candidates.is_empty() {
        return None;
    }

    let find = |pred: &dyn Fn(&ReleaseAsset) -> bool| -> Option<ReleaseAsset> {
        candidates.iter().find(|a| pred(a)).copied().cloned()
    };

    let arch_lower = arch.to_ascii_lowercase();
    let norm_arch = match arch_lower.as_str() {
        "amd64" | "x86_64" | "x64" => "x86_64",
        "arm64" | "aarch64" => "arm64",
        other => other,
    };

    match install_kind {
        "windows_installer" => find(&|a| {
            let l = a.name.to_ascii_lowercase();
            l.ends_with("-setup.exe") || (l.ends_with(".exe") && l.contains("setup"))
        })
        .or_else(|| {
            find(&|a| {
                let l = a.name.to_ascii_lowercase();
                l.contains("windows") && l.ends_with(".zip")
            })
        }),
        "windows_portable" => find(&|a| {
            let l = a.name.to_ascii_lowercase();
            l.contains("windows") && l.ends_with(".zip")
        })
        .or_else(|| {
            find(&|a| {
                let l = a.name.to_ascii_lowercase();
                l.ends_with(".exe") && l.contains("setup")
            })
        }),
        "linux_bundle" => {
            let arch_tokens: &[&str] = if norm_arch == "arm64" {
                &["arm64", "aarch64"]
            } else {
                &["x86_64", "amd64", "x64"]
            };
            find(&|a| {
                let l = a.name.to_ascii_lowercase();
                a.name.starts_with("JLU-DrCOM-NG")
                    && l.contains("linux")
                    && l.ends_with(".tar.gz")
                    && arch_tokens.iter().any(|t| l.contains(t))
            })
            .or_else(|| {
                find(&|a| {
                    let l = a.name.to_ascii_lowercase();
                    l.contains("linux") && l.ends_with(".tar.gz")
                })
            })
        }
        _ => candidates.first().copied().cloned(),
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file = std::fs::File::open(path).map_err(|e| format!("无法读取文件：{e}"))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0_u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|e| format!("读取文件失败：{e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    Ok(digest.iter().map(|b| format!("{b:02x}")).collect())
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn fetch_bytes(url: &str, accept: &str, timeout_secs: u64, max_bytes: usize) -> Result<Vec<u8>, String> {
    ensure_https_url(url)?;
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(timeout_secs)))
        .build()
        .new_agent();
    let resp = agent
        .get(url)
        .header("Accept", accept)
        .header("User-Agent", &format!("JLU-DrCOM-NG/{APP_VERSION}"))
        .call()
        .map_err(|e| format!("请求失败：{e}"))?;
    let mut buf = Vec::new();
    resp.into_body()
        .into_reader()
        .take((max_bytes + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| format!("读取响应失败：{e}"))?;
    if buf.len() > max_bytes {
        return Err(format!("响应体过大，超过 {max_bytes} 字节限制"));
    }
    Ok(buf)
}

fn parse_release_entry(v: &Value) -> (ReleaseInfo, Vec<ReleaseAsset>, String) {
    let tag = v.get("tag_name").and_then(Value::as_str).unwrap_or("").trim();
    let version = tag
        .trim_start_matches(['v', 'V'])
        .to_owned();
    let mut assets = Vec::new();
    let mut sha_url = String::new();

    if let Some(arr) = v.get("assets").and_then(Value::as_array) {
        for item in arr {
            let raw_name = item.get("name").and_then(Value::as_str).unwrap_or("");
            let Some(name) = Path::new(raw_name).file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let url = item
                .get("browser_download_url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if name.is_empty() || url.is_empty() {
                continue;
            }
            let raw_digest = item
                .get("digest")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let stripped = raw_digest.strip_prefix("sha256:").unwrap_or(&raw_digest);
            let sha256 = if is_valid_sha256_hex(stripped) {
                stripped.to_owned()
            } else {
                String::new()
            };
            assets.push(ReleaseAsset {
                name: name.to_owned(),
                url: url.to_owned(),
                size: item.get("size").and_then(Value::as_u64).unwrap_or(0),
                sha256,
            });
            if name == "SHA256SUMS.txt" || name == "SHA256SUMS" {
                sha_url = url.to_owned();
            }
        }
    }

    let info = ReleaseInfo {
        version: version.clone(),
        tag: tag.to_owned(),
        name: v
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(tag)
            .to_owned(),
        body: v.get("body").and_then(Value::as_str).unwrap_or("").to_owned(),
        published_at: v
            .get("published_at")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        html_url: v
            .get("html_url")
            .and_then(Value::as_str)
            .unwrap_or(RELEASES_PAGE_URL)
            .to_owned(),
        ..Default::default()
    };
    (info, assets, sha_url)
}

/// Query GitHub Releases for the latest stable version matching this platform.
pub fn check_latest(current_version: &str, mirror_prefix: &str) -> Result<(bool, ReleaseInfo), String> {
    let api_url = apply_mirror(RELEASES_API, mirror_prefix)?;
    let raw = match fetch_bytes(&api_url, "application/vnd.github+json", 12, 4 * 1024 * 1024) {
        Ok(bytes) => bytes,
        Err(_) => {
            let fallback = apply_mirror(LATEST_RELEASE_API, mirror_prefix)?;
            fetch_bytes(&fallback, "application/vnd.github+json", 12, 4 * 1024 * 1024)?
        }
    };
    let parsed: Value = serde_json::from_slice(&raw).map_err(|e| format!("解析 Release JSON 失败：{e}"))?;
    let entries: Vec<&Value> = if let Some(arr) = parsed.as_array() {
        arr.iter().collect()
    } else if parsed.is_object() {
        vec![&parsed]
    } else {
        return Err("GitHub Release API 返回格式无效".to_owned());
    };

    let kind = detect_install_kind(None);
    let arch = std::env::consts::ARCH;

    let mut best_match: Option<(ReleaseInfo, ReleaseAsset, String)> = None;
    let mut best_any: Option<ReleaseInfo> = None;

    for entry in entries {
        if entry.get("draft").and_then(Value::as_bool).unwrap_or(false)
            || entry.get("prerelease").and_then(Value::as_bool).unwrap_or(false)
        {
            continue;
        }
        let (info, assets, sha_url) = parse_release_entry(entry);
        if best_any
            .as_ref()
            .is_none_or(|b| parse_version(&info.version) > parse_version(&b.version))
        {
            best_any = Some(info.clone());
        }
        if let Some(asset) = select_asset(&assets, kind, arch)
            && best_match
                .as_ref()
                .is_none_or(|(b, _, _)| parse_version(&info.version) > parse_version(&b.version))
        {
            best_match = Some((info, asset, sha_url));
        }
    }

    if let Some((mut info, mut asset, sha_url)) = best_match {
        if asset.sha256.is_empty() && !sha_url.is_empty()
            && let Ok(url) = apply_mirror(&sha_url, mirror_prefix)
            && let Ok(bytes) = fetch_bytes(&url, "*/*", 12, 256 * 1024)
        {
            let sums = parse_sha256sums(&String::from_utf8_lossy(&bytes));
            if let Some(digest) = sums.get(&asset.name) {
                asset.sha256 = digest.clone();
            }
        }
        info.asset_name = Some(asset.name);
        info.asset_url = Some(asset.url);
        info.asset_sha256 = if asset.sha256.is_empty() {
            None
        } else {
            Some(asset.sha256)
        };
        info.asset_size = asset.size;
        info.can_auto_install = kind != "source" && info.asset_sha256.is_some();
        let has_update = is_newer(&info.version, current_version);
        return Ok((has_update, info));
    }

    if let Some(info) = best_any {
        return Ok((false, info));
    }

    Ok((
        false,
        ReleaseInfo {
            version: current_version.trim_start_matches(['v', 'V']).to_owned(),
            html_url: RELEASES_PAGE_URL.to_owned(),
            ..Default::default()
        },
    ))
}

/// Download `info.asset_url` and enforce 64-hex SHA-256 verification before renaming into place.
pub fn download_and_verify<F>(
    info: &ReleaseInfo,
    dest_dir: &Path,
    mirror_prefix: &str,
    mut on_progress: F,
) -> Result<PathBuf, String>
where
    F: FnMut(u64, u64, &str),
{
    let asset_name = info
        .asset_name
        .as_deref()
        .ok_or_else(|| "没有可用的安装包资产。".to_owned())?;
    let asset_url = info
        .asset_url
        .as_deref()
        .ok_or_else(|| "缺少安装包下载地址。".to_owned())?;
    let expected = info
        .asset_sha256
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| is_valid_sha256_hex(s))
        .ok_or_else(|| format!("资产 {asset_name} 缺少有效的 SHA-256 校验值，已拒绝下载。"))?;

    let safe_name = Path::new(asset_name)
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| format!("非法文件名：{asset_name}"))?;
    std::fs::create_dir_all(dest_dir).map_err(|e| format!("无法创建下载目录：{e}"))?;
    let final_path = dest_dir.join(safe_name);

    if final_path.exists()
        && let Ok(existing) = sha256_file(&final_path)
        && existing == expected
    {
        let size = std::fs::metadata(&final_path).map(|m| m.len()).unwrap_or(0);
        on_progress(size, size, "已复用本地校验通过的安装包");
        return Ok(final_path);
    }

    let url = apply_mirror(asset_url, mirror_prefix)?;
    let part_path = dest_dir.join(format!("{safe_name}.part"));
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(120)))
        .build()
        .new_agent();
    let resp = agent
        .get(&url)
        .header("User-Agent", &format!("JLU-DrCOM-NG/{APP_VERSION}"))
        .call()
        .map_err(|e| format!("下载失败：{e}"))?;
    let total = if info.asset_size > 0 {
        info.asset_size
    } else {
        resp.headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0)
    };

    let mut file = std::fs::File::create(&part_path).map_err(|e| format!("无法创建临时文件：{e}"))?;
    let mut reader = resp.into_body().into_reader();
    let mut hasher = Sha256::new();
    let mut buf = vec![0_u8; 64 * 1024];
    let mut downloaded = 0_u64;

    loop {
        let n = match reader.read(&mut buf) {
            Ok(n) => n,
            Err(e) => {
                let _ = std::fs::remove_file(&part_path);
                return Err(format!("下载中断：{e}"));
            }
        };
        if n == 0 {
            break;
        }
        if let Err(e) = file.write_all(&buf[..n]) {
            let _ = std::fs::remove_file(&part_path);
            return Err(format!("写入临时文件失败：{e}"));
        }
        hasher.update(&buf[..n]);
        downloaded += n as u64;
        on_progress(downloaded, total, &format!("已下载 {safe_name}"));
    }
    drop(file);

    let actual: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if actual != expected {
        let _ = std::fs::remove_file(&part_path);
        return Err(format!(
            "SHA-256 校验失败（预期 {}…，实际 {}…），已删除损坏文件",
            &expected[..16],
            &actual[..16]
        ));
    }

    std::fs::rename(&part_path, &final_path).map_err(|e| format!("移动安装包失败：{e}"))?;
    on_progress(downloaded, total.max(downloaded), "SHA-256 校验通过");
    Ok(final_path)
}

/// Validate a single archive member path against Zip Slip / absolute path / drive-letter attacks.
pub fn validate_archive_entry_path(name: &str) -> Result<(), String> {
    if name.is_empty() || name.contains('\0') {
        return Err(format!("压缩包包含非法路径：{name:?}"));
    }
    if name.starts_with('/') || name.starts_with('\\') {
        return Err(format!("压缩包包含绝对路径，已拒绝解压：{name}"));
    }
    let bytes = name.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(format!("压缩包包含盘符路径，已拒绝解压：{name}"));
    }
    for part in name.split(['/', '\\']) {
        if part == ".." {
            return Err(format!("压缩包包含危险路径跳转（..），已拒绝解压：{name}"));
        }
    }
    Ok(())
}

/// Pure-std ZIP Central Directory validator: checks every member path and rejects symlinks/Zip Slip.
pub fn validate_zip_entries(archive: &Path) -> Result<Vec<String>, String> {
    use std::io::{Seek, SeekFrom};

    const EOCD_SIG: u32 = 0x0605_4b50;
    const CD_SIG: u32 = 0x0201_4b50;
    const EOCD_MIN_LEN: usize = 22;
    const MAX_COMMENT_LEN: usize = 65_535;
    const S_IFMT: u32 = 0o170_000;
    const S_IFLNK: u32 = 0o120_000;

    let mut file = std::fs::File::open(archive).map_err(|e| format!("无法打开更新包：{e}"))?;
    let file_len = file
        .metadata()
        .map_err(|e| format!("无法读取更新包元数据：{e}"))?
        .len();
    if file_len < EOCD_MIN_LEN as u64 {
        return Err("无效的 ZIP 压缩包（文件过短）".to_owned());
    }

    let tail_len = file_len.min((EOCD_MIN_LEN + MAX_COMMENT_LEN) as u64) as usize;
    file.seek(SeekFrom::End(-(tail_len as i64)))
        .map_err(|e| format!("读取 ZIP 结尾失败：{e}"))?;
    let mut tail = vec![0_u8; tail_len];
    file.read_exact(&mut tail)
        .map_err(|e| format!("读取 ZIP 中央目录索引失败：{e}"))?;

    let mut eocd_pos = None;
    for i in (0..=(tail_len - EOCD_MIN_LEN)).rev() {
        let sig = u32::from_le_bytes([tail[i], tail[i + 1], tail[i + 2], tail[i + 3]]);
        if sig == EOCD_SIG {
            let comment_len = u16::from_le_bytes([tail[i + 20], tail[i + 21]]) as usize;
            if i + EOCD_MIN_LEN + comment_len == tail_len {
                eocd_pos = Some(i);
                break;
            }
        }
    }
    let Some(pos) = eocd_pos else {
        return Err("无效的 ZIP 压缩包（找不到中央目录结束标记）".to_owned());
    };

    let total_entries = u16::from_le_bytes([tail[pos + 10], tail[pos + 11]]) as u32;
    let cd_size = u32::from_le_bytes([
        tail[pos + 12],
        tail[pos + 13],
        tail[pos + 14],
        tail[pos + 15],
    ]);
    let cd_offset = u32::from_le_bytes([
        tail[pos + 16],
        tail[pos + 17],
        tail[pos + 18],
        tail[pos + 19],
    ]);
    if total_entries == 0xFFFF || cd_size == 0xFFFF_FFFF || cd_offset == 0xFFFF_FFFF {
        return Err("不支持的 ZIP64 更新包格式".to_owned());
    }
    if (cd_offset as u64).saturating_add(cd_size as u64) > file_len {
        return Err("ZIP 中央目录边界越界".to_owned());
    }

    file.seek(SeekFrom::Start(cd_offset as u64))
        .map_err(|e| format!("定位 ZIP 中央目录失败：{e}"))?;
    let mut cd = vec![0_u8; cd_size as usize];
    file.read_exact(&mut cd)
        .map_err(|e| format!("读取 ZIP 中央目录失败：{e}"))?;

    let mut offset = 0_usize;
    let mut names = Vec::with_capacity(total_entries as usize);
    for _ in 0..total_entries {
        if offset + 46 > cd.len() {
            return Err("ZIP 中央目录条目损坏（长度不足）".to_owned());
        }
        let sig = u32::from_le_bytes([cd[offset], cd[offset + 1], cd[offset + 2], cd[offset + 3]]);
        if sig != CD_SIG {
            return Err("ZIP 中央目录条目签名无效".to_owned());
        }
        let version_made_by = u16::from_le_bytes([cd[offset + 4], cd[offset + 5]]);
        let name_len = u16::from_le_bytes([cd[offset + 28], cd[offset + 29]]) as usize;
        let extra_len = u16::from_le_bytes([cd[offset + 30], cd[offset + 31]]) as usize;
        let comment_len = u16::from_le_bytes([cd[offset + 32], cd[offset + 33]]) as usize;
        let ext_attr = u32::from_le_bytes([
            cd[offset + 38],
            cd[offset + 39],
            cd[offset + 40],
            cd[offset + 41],
        ]);
        let name_start = offset + 46;
        let name_end = name_start + name_len;
        if name_end + extra_len + comment_len > cd.len() {
            return Err("ZIP 中央目录文件名越界".to_owned());
        }
        let name = std::str::from_utf8(&cd[name_start..name_end])
            .map_err(|_| "ZIP 条目文件名不是有效的 UTF-8".to_owned())?;
        validate_archive_entry_path(name)?;
        // Reject Unix symlinks encoded in external_attr.
        if (version_made_by >> 8) == 3 {
            let mode = (ext_attr >> 16) & 0xFFFF;
            if (mode & S_IFMT) == S_IFLNK {
                return Err(format!("压缩包包含符号链接，已拒绝解压：{name}"));
            }
        }
        names.push(name.to_owned());
        offset = name_end + extra_len + comment_len;
    }
    Ok(names)
}

fn unwrap_single_root(dest_root: &Path) -> PathBuf {
    let Ok(entries) = std::fs::read_dir(dest_root) else {
        return dest_root.to_path_buf();
    };
    let visible: Vec<_> = entries
        .flatten()
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .collect();
    if visible.len() == 1 && visible[0].path().is_dir() {
        visible[0].path()
    } else {
        dest_root.to_path_buf()
    }
}

fn extract_zip_safely(archive: &Path, dest_dir: &Path) -> Result<PathBuf, String> {
    let _entries = validate_zip_entries(archive)?;
    std::fs::create_dir_all(dest_dir).map_err(|e| format!("创建解压目录失败：{e}"))?;

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let tar_ok = Command::new("tar.exe")
            .args(["-xf"])
            .arg(archive)
            .arg("-C")
            .arg(dest_dir)
            .creation_flags(0x0800_0000)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);

        if !tar_ok {
            let esc = |p: &Path| p.to_string_lossy().replace('\'', "''");
            let ps_cmd = format!(
                "Expand-Archive -LiteralPath '{}' -DestinationPath '{}' -Force",
                esc(archive),
                esc(dest_dir)
            );
            let out = Command::new("powershell")
                .args(["-NoProfile", "-NonInteractive", "-Command", &ps_cmd])
                .creation_flags(0x0800_0000)
                .output()
                .map_err(|e| format!("解压更新包失败：{e}"))?;
            if !out.status.success() {
                let err = String::from_utf8_lossy(&out.stderr);
                return Err(format!("解压更新包失败：{}", err.trim()));
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let out = Command::new("unzip")
            .args(["-o", "-q"])
            .arg(archive)
            .arg("-d")
            .arg(dest_dir)
            .output()
            .map_err(|e| format!("解压更新包失败：{e}"))?;
        if !out.status.success() {
            return Err("解压更新包失败（unzip 返回非零）".to_owned());
        }
    }

    Ok(unwrap_single_root(dest_dir))
}

/// Build the detached Windows `.cmd` helper script that replaces a portable install safely.
/// Uses `ping -n 2 127.0.0.1 >nul` instead of `timeout` because detached processes redirect stdin.
pub fn build_portable_swap_script(
    source_dir: &Path,
    app_dir: &Path,
    stage_root: &Path,
    exe_path: Option<&Path>,
    restart: bool,
    wait_pid: u32,
) -> String {
    let relaunch_line = if restart && let Some(exe) = exe_path {
        format!("if exist \"{}\" start \"\" \"{}\"\r\n", exe.display(), exe.display())
    } else {
        String::new()
    };
    format!(
        "@echo off\r\n\
setlocal\r\n\
:waitloop\r\n\
tasklist /FI \"PID eq {wait_pid}\" 2>nul | find \"{wait_pid}\" >nul\r\n\
if not errorlevel 1 (\r\n\
    ping -n 2 127.0.0.1 >nul\r\n\
    goto waitloop\r\n\
)\r\n\
taskkill /F /IM drcomd.exe >nul 2>&1\r\n\
ping -n 2 127.0.0.1 >nul\r\n\
xcopy /E /Y /I /Q \"{src}\\*\" \"{app}\\\" >nul\r\n\
rmdir /S /Q \"{stage}\" >nul 2>&1\r\n\
{relaunch}\
del \"%~f0\" >nul 2>&1\r\n",
        src = source_dir.display(),
        app = app_dir.display(),
        stage = stage_root.display(),
        relaunch = relaunch_line,
    )
}

#[cfg(target_os = "windows")]
fn spawn_portable_swap_script(
    source_dir: &Path,
    app_dir: &Path,
    stage_root: &Path,
    exe_path: Option<&Path>,
    restart: bool,
    wait_pid: u32,
) -> Result<PathBuf, String> {
    use std::os::windows::process::CommandExt;

    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let script_path = std::env::temp_dir().join(format!("drcom-update-{wait_pid}-{ts}.cmd"));
    let script = build_portable_swap_script(source_dir, app_dir, stage_root, exe_path, restart, wait_pid);
    std::fs::write(&script_path, script.as_bytes())
        .map_err(|e| format!("无法写入更新替换脚本：{e}"))?;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    Command::new("cmd.exe")
        .args(["/c"])
        .arg(&script_path)
        .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
        .spawn()
        .map_err(|e| format!("启动更新替换脚本失败：{e}"))?;
    Ok(script_path)
}

/// Apply a verified downloaded update package.
pub fn apply_update(package_path: &Path, restart: bool) -> Result<ApplyResult, String> {
    let exe_path = std::env::current_exe().ok();
    let app_dir = exe_path
        .as_deref()
        .and_then(Path::parent)
        .map(Path::to_path_buf);
    apply_update_with_context(package_path, restart, None, app_dir.as_deref(), exe_path.as_deref())
}

/// Internal/testable apply entry with explicit install kind and paths.
pub fn apply_update_with_context(
    package_path: &Path,
    restart: bool,
    install_kind: Option<&str>,
    app_dir: Option<&Path>,
    exe_path: Option<&Path>,
) -> Result<ApplyResult, String> {
    if !package_path.exists() {
        return Err(format!("更新包不存在：{}", package_path.display()));
    }
    let kind = install_kind.unwrap_or_else(|| detect_install_kind(app_dir));
    if kind == "source" {
        return Ok(ApplyResult {
            started: false,
            should_exit: false,
            kind: kind.to_owned(),
            message: format!(
                "当前以源码方式运行，请通过 git pull 更新，或手动打开 {}",
                package_path.display()
            ),
        });
    }

    let ext_lower = package_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    if cfg!(target_os = "windows") && kind == "windows_installer" && ext_lower.ends_with(".exe") {
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            let mut cmd = Command::new(package_path);
            cmd.args([
                "/SP-",
                "/SILENT",
                "/CLOSEAPPLICATIONS",
                "/RESTARTAPPLICATIONS",
            ]);
            if restart {
                cmd.arg("/relaunch=1");
            }
            cmd.creation_flags(0x0000_0008); // DETACHED_PROCESS
            cmd.spawn().map_err(|e| format!("启动安装程序失败：{e}"))?;
        }
        return Ok(ApplyResult {
            started: true,
            should_exit: true,
            kind: kind.to_owned(),
            message: "已启动安装程序完成自动更新，程序即将退出并重启…".to_owned(),
        });
    }

    if ext_lower.ends_with(".zip") {
        let parent = package_path
            .parent()
            .unwrap_or_else(|| Path::new("."));
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let stage_root = parent.join(format!("staged-{ts}"));
        let content_root = match extract_zip_safely(package_path, &stage_root) {
            Ok(root) => root,
            Err(err) => {
                let _ = std::fs::remove_dir_all(&stage_root);
                return Err(err);
            }
        };

        #[cfg(target_os = "windows")]
        {
            let target_dir = app_dir
                .ok_or_else(|| "无法确定便携版应用目录，已取消自动替换。".to_owned())?;
            if let Err(err) = spawn_portable_swap_script(
                &content_root,
                target_dir,
                &stage_root,
                exe_path,
                restart,
                std::process::id(),
            ) {
                let _ = std::fs::remove_dir_all(&stage_root);
                return Err(err);
            }
            return Ok(ApplyResult {
                started: true,
                should_exit: true,
                kind: kind.to_owned(),
                message: "更新包已校验并解压，正在后台替换文件并重启…".to_owned(),
            });
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (content_root, exe_path);
            let _ = std::fs::remove_dir_all(&stage_root);
        }
    }

    Ok(ApplyResult {
        started: false,
        should_exit: false,
        kind: kind.to_owned(),
        message: format!(
            "更新包已校验通过并保存在：{}（请退出程序后解压替换）",
            package_path.display()
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_parsing_and_comparison() {
        assert!(is_newer("2.4.0", "2.3.0"));
        assert!(is_newer("v2.3.1", "2.3.0"));
        assert!(is_newer("2.3.0", "2.3.0-rc1"));
        assert!(is_newer("2.3.0-rc2", "2.3.0-beta1"));
        assert!(!is_newer("2.3.0", "2.3.0"));
        assert!(!is_newer("2.2.9", "2.3.0"));
    }

    #[test]
    fn mirror_validation_enforces_https() {
        assert_eq!(
            apply_mirror("https://github.com/a/b", "").unwrap(),
            "https://github.com/a/b"
        );
        assert_eq!(
            apply_mirror("https://github.com/a/b", "https://mirror.example/").unwrap(),
            "https://mirror.example/https://github.com/a/b"
        );
        assert!(apply_mirror("http://github.com/a/b", "").is_err());
        assert!(apply_mirror("https://github.com/a/b", "http://mirror.example/").is_err());
        assert!(apply_mirror("https://github.com/a/b", "ftp://mirror.example/").is_err());
    }

    #[test]
    fn sha256sums_and_file_verification() {
        let digest = sha256_hex(b"hello world");
        assert_eq!(
            digest,
            "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9"
        );
        let sums = parse_sha256sums(&format!(
            "{digest}  *dir/JLU-DrCOM-NG-Setup.exe\nnot-a-valid-line\n"
        ));
        assert_eq!(sums.get("JLU-DrCOM-NG-Setup.exe"), Some(&digest));

        let tmp = std::env::temp_dir().join(format!("drcom-sha-test-{}.bin", std::process::id()));
        std::fs::write(&tmp, b"hello world").unwrap();
        assert_eq!(sha256_file(&tmp).unwrap(), digest);
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn asset_selection_picks_matching_platform() {
        let assets = vec![
            ReleaseAsset {
                name: "SHA256SUMS.txt".to_owned(),
                url: "https://example/sums".to_owned(),
                ..Default::default()
            },
            ReleaseAsset {
                name: "JLU-DrCOM-NG-2.4.0-windows-x86_64.zip".to_owned(),
                url: "https://example/win.zip".to_owned(),
                ..Default::default()
            },
            ReleaseAsset {
                name: "JLU-DrCOM-NG-2.4.0-Setup.exe".to_owned(),
                url: "https://example/setup.exe".to_owned(),
                ..Default::default()
            },
            ReleaseAsset {
                name: "JLU-DrCOM-NG-2.4.0-linux-x86_64.tar.gz".to_owned(),
                url: "https://example/linux.tar.gz".to_owned(),
                ..Default::default()
            },
        ];
        assert_eq!(
            select_asset(&assets, "windows_installer", "x86_64").unwrap().name,
            "JLU-DrCOM-NG-2.4.0-Setup.exe"
        );
        assert_eq!(
            select_asset(&assets, "windows_portable", "x86_64").unwrap().name,
            "JLU-DrCOM-NG-2.4.0-windows-x86_64.zip"
        );
        assert_eq!(
            select_asset(&assets, "linux_bundle", "x86_64").unwrap().name,
            "JLU-DrCOM-NG-2.4.0-linux-x86_64.tar.gz"
        );
    }

    fn build_stored_zip(entries: &[(&str, &[u8], u16, u32)]) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut cd = Vec::new();

        for &(name, data, version_made_by, ext_attr) in entries {
            let local_offset = buf.len() as u32;
            let name_bytes = name.as_bytes();
            let size = data.len() as u32;

            // Local file header
            buf.extend_from_slice(&0x0403_4b50_u32.to_le_bytes());
            buf.extend_from_slice(&20_u16.to_le_bytes());
            buf.extend_from_slice(&0_u16.to_le_bytes());
            buf.extend_from_slice(&0_u16.to_le_bytes()); // store
            buf.extend_from_slice(&0_u16.to_le_bytes());
            buf.extend_from_slice(&0_u16.to_le_bytes());
            buf.extend_from_slice(&0_u32.to_le_bytes()); // crc unused by validator
            buf.extend_from_slice(&size.to_le_bytes());
            buf.extend_from_slice(&size.to_le_bytes());
            buf.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            buf.extend_from_slice(&0_u16.to_le_bytes());
            buf.extend_from_slice(name_bytes);
            buf.extend_from_slice(data);

            // Central directory header
            cd.extend_from_slice(&0x0201_4b50_u32.to_le_bytes());
            cd.extend_from_slice(&version_made_by.to_le_bytes());
            cd.extend_from_slice(&20_u16.to_le_bytes());
            cd.extend_from_slice(&0_u16.to_le_bytes());
            cd.extend_from_slice(&0_u16.to_le_bytes());
            cd.extend_from_slice(&0_u16.to_le_bytes());
            cd.extend_from_slice(&0_u16.to_le_bytes());
            cd.extend_from_slice(&0_u32.to_le_bytes());
            cd.extend_from_slice(&size.to_le_bytes());
            cd.extend_from_slice(&size.to_le_bytes());
            cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0_u16.to_le_bytes());
            cd.extend_from_slice(&0_u16.to_le_bytes());
            cd.extend_from_slice(&0_u16.to_le_bytes());
            cd.extend_from_slice(&0_u16.to_le_bytes());
            cd.extend_from_slice(&ext_attr.to_le_bytes());
            cd.extend_from_slice(&local_offset.to_le_bytes());
            cd.extend_from_slice(name_bytes);
        }

        let cd_offset = buf.len() as u32;
        let cd_size = cd.len() as u32;
        let count = entries.len() as u16;
        buf.extend_from_slice(&cd);

        // EOCD
        buf.extend_from_slice(&0x0605_4b50_u32.to_le_bytes());
        buf.extend_from_slice(&0_u16.to_le_bytes());
        buf.extend_from_slice(&0_u16.to_le_bytes());
        buf.extend_from_slice(&count.to_le_bytes());
        buf.extend_from_slice(&count.to_le_bytes());
        buf.extend_from_slice(&cd_size.to_le_bytes());
        buf.extend_from_slice(&cd_offset.to_le_bytes());
        buf.extend_from_slice(&0_u16.to_le_bytes());
        buf
    }

    #[test]
    fn detect_install_kind_distinguishes_source_portable_and_installer() {
        let root = std::env::temp_dir().join(format!("drcom-kind-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);

        let dev_release = root.join("ui-nsh").join("target").join("release");
        let dev_debug = root.join("ui-nsh").join("target").join("debug");
        let portable = root.join("JLU-DrCOM-NG-3.0.0");
        let installer = root.join("InstalledApp");
        std::fs::create_dir_all(&dev_release).unwrap();
        std::fs::create_dir_all(&dev_debug).unwrap();
        std::fs::create_dir_all(&portable).unwrap();
        std::fs::create_dir_all(&installer).unwrap();
        std::fs::write(portable.join("drcomd.exe"), b"bin").unwrap();
        std::fs::write(installer.join("unins000.exe"), b"unins").unwrap();

        assert_eq!(detect_install_kind(Some(&dev_release)), "source");
        assert_eq!(detect_install_kind(Some(&dev_debug)), "source");
        if cfg!(target_os = "windows") {
            assert_eq!(detect_install_kind(Some(&portable)), "windows_portable");
            assert_eq!(detect_install_kind(Some(&installer)), "windows_installer");
            assert_eq!(
                detect_install_kind(Some(Path::new(r"C:\Program Files\JLU-DrCOM-NG"))),
                "windows_installer"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn zip_slip_and_symlink_validation() {
        assert!(validate_archive_entry_path("JLU-DrCOM-NG-3.0.0/JLU-DrCOM-NG.exe").is_ok());
        assert!(validate_archive_entry_path("../evil.exe").is_err());
        assert!(validate_archive_entry_path("foo/../../evil.exe").is_err());
        assert!(validate_archive_entry_path("foo\\..\\evil.exe").is_err());
        assert!(validate_archive_entry_path("/etc/passwd").is_err());
        assert!(validate_archive_entry_path("\\Windows\\System32\\a.dll").is_err());
        assert!(validate_archive_entry_path("C:\\evil.exe").is_err());

        let tmp_dir = std::env::temp_dir().join(format!("drcom-zip-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp_dir);

        let good_zip = tmp_dir.join("good.zip");
        std::fs::write(
            &good_zip,
            build_stored_zip(&[("JLU-DrCOM-NG-3.0.1/readme.txt", b"ok", 0, 0)]),
        )
        .unwrap();
        let names = validate_zip_entries(&good_zip).unwrap();
        assert_eq!(names, vec!["JLU-DrCOM-NG-3.0.1/readme.txt"]);

        let slip_zip = tmp_dir.join("slip.zip");
        std::fs::write(
            &slip_zip,
            build_stored_zip(&[("JLU-DrCOM-NG-3.0.1/../../evil.txt", b"bad", 0, 0)]),
        )
        .unwrap();
        assert!(validate_zip_entries(&slip_zip).is_err());

        let link_zip = tmp_dir.join("link.zip");
        let symlink_attr = 0o120_777_u32 << 16;
        std::fs::write(
            &link_zip,
            build_stored_zip(&[("JLU-DrCOM-NG-3.0.1/sym", b"/etc/passwd", 3 << 8, symlink_attr)]),
        )
        .unwrap();
        assert!(validate_zip_entries(&link_zip).is_err());

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn portable_swap_script_contains_wait_kill_copy_relaunch_and_cleanup() {
        let script = build_portable_swap_script(
            Path::new(r"C:\data\updates\staged-1\JLU-DrCOM-NG-3.0.1"),
            Path::new(r"C:\Apps\JLU-DrCOM-NG"),
            Path::new(r"C:\data\updates\staged-1"),
            Some(Path::new(r"C:\Apps\JLU-DrCOM-NG\JLU-DrCOM-NG.exe")),
            true,
            4242,
        );
        assert!(script.contains("PID eq 4242"));
        assert!(script.contains("taskkill /F /IM drcomd.exe"));
        assert!(script.contains("ping -n 2 127.0.0.1 >nul"));
        assert!(script.contains("xcopy /E /Y /I /Q \"C:\\data\\updates\\staged-1\\JLU-DrCOM-NG-3.0.1\\*\" \"C:\\Apps\\JLU-DrCOM-NG\\\""));
        assert!(script.contains("rmdir /S /Q \"C:\\data\\updates\\staged-1\""));
        assert!(script.contains("start \"\" \"C:\\Apps\\JLU-DrCOM-NG\\JLU-DrCOM-NG.exe\""));
        assert!(script.contains("del \"%~f0\""));

        let no_restart = build_portable_swap_script(
            Path::new(r"C:\src"),
            Path::new(r"C:\dst"),
            Path::new(r"C:\stage"),
            Some(Path::new(r"C:\dst\JLU-DrCOM-NG.exe")),
            false,
            100,
        );
        assert!(!no_restart.contains("start \"\""));
    }
}
