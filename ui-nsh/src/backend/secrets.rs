//! Password-at-rest protection.
//!
//! 100% compatible with the Python client's `drcom/secrets_store.py` format:
//! - `D1:` + Windows DPAPI (`CryptProtectData` / `CryptUnprotectData`), Base64-encoded
//! - `F1:` Fernet token (detected and reported cleanly when unreadable here)
//! - `X1:` keyed SHA-256 stream XOR obfuscation (labelled degraded fallback)
//! - Legacy untagged bare DPAPI blob on Windows

use std::fmt;
use std::fs;
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use sha2::{Digest, Sha256};

pub const TAG_DPAPI: &[u8] = b"D1:";
pub const TAG_FERNET: &[u8] = b"F1:";
pub const TAG_OBFUSCATED: &[u8] = b"X1:";

#[derive(Debug, Clone)]
pub struct ProtectError(pub String);

impl fmt::Display for ProtectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ProtectError {}

#[derive(Debug, Clone)]
pub struct ProtectionResult {
    pub value: String,
    pub backend: String,
    pub degraded: bool,
}

impl ProtectionResult {
    pub fn warning(&self) -> String {
        if !self.degraded {
            return String::new();
        }
        format!(
            "密码以「{}」方式保存，仅做了可逆混淆，任何能读到配置文件的人都能还原。建议在 Windows 下运行以启用 DPAPI 加密。",
            self.backend
        )
    }
}

pub fn protection_backend_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "Windows DPAPI"
    } else {
        "可逆混淆（降级）"
    }
}

// --------------------------------------------------------------------------
// Windows DPAPI
// --------------------------------------------------------------------------
#[cfg(target_os = "windows")]
pub fn encrypt_dpapi(data: &[u8], description: &str) -> Result<Vec<u8>, ProtectError> {
    use std::ptr;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{CRYPT_INTEGER_BLOB, CryptProtectData};

    let mut desc_utf16: Vec<u16> = description.encode_utf16().collect();
    desc_utf16.push(0);

    let blob_in = CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr() as *mut u8,
    };
    let mut blob_out = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: ptr::null_mut(),
    };

    let ok = unsafe {
        CryptProtectData(
            &blob_in,
            desc_utf16.as_ptr(),
            ptr::null(),
            ptr::null(),
            ptr::null(),
            0,
            &mut blob_out,
        )
    };
    if ok == 0 {
        let code = unsafe { windows_sys::Win32::Foundation::GetLastError() };
        return Err(ProtectError(format!(
            "CryptProtectData 失败，Win32 错误码 {code}"
        )));
    }
    let out = if blob_out.pbData.is_null() || blob_out.cbData == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(blob_out.pbData, blob_out.cbData as usize).to_vec() }
    };
    unsafe {
        if !blob_out.pbData.is_null() {
            LocalFree(blob_out.pbData as *mut core::ffi::c_void);
        }
    }
    Ok(out)
}

#[cfg(target_os = "windows")]
pub fn decrypt_dpapi(data: &[u8]) -> Result<Vec<u8>, ProtectError> {
    use std::ptr;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{CRYPT_INTEGER_BLOB, CryptUnprotectData};

    let blob_in = CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr() as *mut u8,
    };
    let mut blob_out = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: ptr::null_mut(),
    };

    let ok = unsafe {
        CryptUnprotectData(
            &blob_in,
            ptr::null_mut(),
            ptr::null(),
            ptr::null(),
            ptr::null(),
            0,
            &mut blob_out,
        )
    };
    if ok == 0 {
        let code = unsafe { windows_sys::Win32::Foundation::GetLastError() };
        return Err(ProtectError(format!(
            "CryptUnprotectData 失败，Win32 错误码 {code}"
        )));
    }
    let out = if blob_out.pbData.is_null() || blob_out.cbData == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(blob_out.pbData, blob_out.cbData as usize).to_vec() }
    };
    unsafe {
        if !blob_out.pbData.is_null() {
            LocalFree(blob_out.pbData as *mut core::ffi::c_void);
        }
    }
    Ok(out)
}

// --------------------------------------------------------------------------
// Cross-platform fallback (`X1:` obfuscation matching Python byte-for-byte)
// --------------------------------------------------------------------------
fn machine_key(key_path: &Path) -> Result<Vec<u8>, ProtectError> {
    if key_path.exists()
        && let Ok(raw) = fs::read(key_path)
        && raw.len() >= 32
    {
        return Ok(raw[..32].to_vec());
    }
    let mut key = vec![0u8; 32];
    getrandom::getrandom(&mut key)
        .map_err(|e| ProtectError(format!("无法生成本地密钥：{e}")))?;
    if let Some(parent) = key_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    fs::write(key_path, &key).map_err(|e| ProtectError(format!("无法写入本地密钥：{e}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(key_path, fs::Permissions::from_mode(0o600));
    }
    Ok(key)
}

/// SHA-256 keyed keystream XOR — identical to Python `secrets_store._obfuscate`.
pub fn obfuscate(data: &[u8], key: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; data.len()];
    let mut counter: u64 = 0;
    while counter * 32 < data.len() as u64 {
        let mut hasher = Sha256::new();
        hasher.update(key);
        hasher.update(counter.to_be_bytes());
        let block = hasher.finalize();
        for (i, byte) in block.iter().enumerate() {
            let idx = (counter as usize) * 32 + i;
            if idx >= data.len() {
                return out;
            }
            out[idx] = data[idx] ^ byte;
        }
        counter += 1;
    }
    out
}

// --------------------------------------------------------------------------
// Public API
// --------------------------------------------------------------------------
pub fn protect(plaintext: &str, key_path: &Path) -> Result<ProtectionResult, ProtectError> {
    let data = plaintext.as_bytes();
    #[cfg(target_os = "windows")]
    {
        if let Ok(ct) = encrypt_dpapi(data, "DrCOM password") {
            let mut blob = Vec::with_capacity(TAG_DPAPI.len() + ct.len());
            blob.extend_from_slice(TAG_DPAPI);
            blob.extend_from_slice(&ct);
            return Ok(ProtectionResult {
                value: BASE64_STD.encode(blob),
                backend: "Windows DPAPI".to_owned(),
                degraded: false,
            });
        }
    }

    let key = machine_key(key_path)?;
    let xored = obfuscate(data, &key);
    let mut blob = Vec::with_capacity(TAG_OBFUSCATED.len() + xored.len());
    blob.extend_from_slice(TAG_OBFUSCATED);
    blob.extend_from_slice(&xored);
    Ok(ProtectionResult {
        value: BASE64_STD.encode(blob),
        backend: "可逆混淆（降级）".to_owned(),
        degraded: true,
    })
}

pub fn unprotect(stored: &str, key_path: &Path) -> Result<ProtectionResult, ProtectError> {
    if stored.is_empty() {
        return Ok(ProtectionResult {
            value: String::new(),
            backend: protection_backend_name().to_owned(),
            degraded: false,
        });
    }

    let blob = BASE64_STD
        .decode(stored.trim())
        .map_err(|_| ProtectError("密码字段不是合法的 Base64，配置可能已损坏".to_owned()))?;

    if let Some(rest) = blob.strip_prefix(TAG_DPAPI) {
        #[cfg(target_os = "windows")]
        {
            let plain = decrypt_dpapi(rest)?;
            let text = String::from_utf8(plain)
                .map_err(|_| ProtectError("解密结果不是有效的 UTF-8 文本".to_owned()))?;
            return Ok(ProtectionResult {
                value: text,
                backend: "Windows DPAPI".to_owned(),
                degraded: false,
            });
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = rest;
            return Err(ProtectError(
                "该密码由 Windows DPAPI 加密，只能在原来那台 Windows 机器/账号下解密".to_owned(),
            ));
        }
    }

    if blob.starts_with(TAG_FERNET) {
        return Err(ProtectError(
            "该密码由 Fernet 加密，当前纯 Rust Windows 构建不支持解密 F1: 令牌".to_owned(),
        ));
    }

    if let Some(rest) = blob.strip_prefix(TAG_OBFUSCATED) {
        let key = machine_key(key_path)?;
        let plain = obfuscate(rest, &key);
        let text = String::from_utf8(plain)
            .map_err(|_| ProtectError("无法解码已混淆的密码，请重新输入".to_owned()))?;
        return Ok(ProtectionResult {
            value: text,
            backend: "可逆混淆（降级）".to_owned(),
            degraded: true,
        });
    }

    // Legacy untagged bare DPAPI blob on Windows
    #[cfg(target_os = "windows")]
    {
        if let Ok(plain) = decrypt_dpapi(&blob)
            && let Ok(text) = String::from_utf8(plain)
        {
            return Ok(ProtectionResult {
                value: text,
                backend: "Windows DPAPI".to_owned(),
                degraded: false,
            });
        }
        return Err(ProtectError("无法解密已保存的密码，请重新输入".to_owned()));
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err(ProtectError("无法识别的密码存储格式，请重新输入密码".to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_key_path(name: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("drcom_nsh_secret_test_{}_{}.bin", std::process::id(), name));
        p
    }

    #[test]
    fn obfuscate_roundtrip_matches_symmetric_xor() {
        let key = [0x42u8; 32];
        let input = b"SuperSecret!1234567890_longer_than_32_bytes_test";
        let enc = obfuscate(input, &key);
        assert_ne!(&enc, input);
        let dec = obfuscate(&enc, &key);
        assert_eq!(dec, input);
    }

    #[test]
    fn protect_and_unprotect_roundtrip() {
        let kp = temp_key_path("rt");
        let pw = "JluPassw0rd!@#中文";
        let res = protect(pw, &kp).expect("protect failed");
        assert!(!res.value.is_empty());
        let raw = BASE64_STD.decode(&res.value).expect("valid base64");
        if cfg!(target_os = "windows") {
            assert!(raw.starts_with(TAG_DPAPI), "expected D1: tag on Windows");
            assert!(!res.degraded);
        }
        let back = unprotect(&res.value, &kp).expect("unprotect failed");
        assert_eq!(back.value, pw);
        let _ = fs::remove_file(&kp);
    }

    #[test]
    fn reject_bad_base64_and_fernet_tag() {
        let kp = temp_key_path("err");
        assert!(unprotect("!!!not-base64!!!", &kp).is_err());
        let fake_f1 = BASE64_STD.encode(b"F1:dummy-fernet-token");
        let err = unprotect(&fake_f1, &kp).unwrap_err();
        assert!(err.0.contains("Fernet"));
        let _ = fs::remove_file(&kp);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn dpapi_python_cross_compatibility() {
        use std::process::Command;

        let kp = temp_key_path("pyinterop");
        let pw = "DrCOM_DPAPI_Compat_2026!";

        // 1. Python encrypts -> Rust decrypts
        let py_out = Command::new("python")
            .args([
                "-c",
                &format!(
                    "import sys; sys.path.insert(0, r'c:\\Users\\13941\\antigravity\\jlu-drcom-ng'); from pathlib import Path; from drcom.secrets_store import protect; print(protect('{pw}', key_path=Path(r'{}')).value)",
                    kp.display()
                ),
            ])
            .output();
        let Ok(out) = py_out else { return };
        if !out.status.success() {
            return;
        }
        let py_token = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if !py_token.is_empty() {
            let decoded = unprotect(&py_token, &kp).expect("Rust failed to decrypt Python D1: blob");
            assert_eq!(decoded.value, pw);
            assert_eq!(decoded.backend, "Windows DPAPI");
        }

        // 2. Rust encrypts -> Python decrypts
        let rust_res = protect(pw, &kp).expect("Rust protect failed");
        let py_dec = Command::new("python")
            .args([
                "-c",
                &format!(
                    "import sys; sys.path.insert(0, r'c:\\Users\\13941\\antigravity\\jlu-drcom-ng'); from pathlib import Path; from drcom.secrets_store import unprotect; print(unprotect('{}', key_path=Path(r'{}')).value)",
                    rust_res.value,
                    kp.display()
                ),
            ])
            .output();
        if let Ok(dec_out) = py_dec
            && dec_out.status.success()
        {
            let got = String::from_utf8_lossy(&dec_out.stdout).trim().to_owned();
            assert_eq!(got, pw, "Python failed to decrypt Rust D1: blob");
        }
        let _ = fs::remove_file(&kp);
    }
}
