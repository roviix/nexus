//! 解密 Grok Build / Cursor 3.33+ 的 `cursor-safe-storage:v1:<base64>` 凭证。
//!
//! 实测 Grok Build 3.33.23（`out/main.js` `cursorAuthTokenStorageCodec.js`）：
//! - 写盘时把 `cursorAuth/accessToken` 与 `cursorAuth/refreshToken` 用 Electron `safeStorage.encryptString`
//!   加密并加上前缀 `cursor-safe-storage:v1:`；
//! - 读盘时若值**不带**该前缀，直接按明文 JWT 读入（并在下次写盘时由桌面端自己加密）；
//! - 因此冷切写明文即可被新版桌面端原生识别，而 Nexus 读取本机当前登录态（收录、备份、网关复用、热切确认）
//!   需要透明解开 `cursor-safe-storage:v1:`，否则拿到的是密文前缀而不是 JWT。
//!
//! 加密格式：
//! - macOS：`base64("v10" | "v11" + AES-128-CBC(PBKDF2-HMAC-SHA1(keychain_password, "saltysalt", 1003, 16), iv=16×' '))`
//!   钥匙串 service 名为 `"Cursor Safe Storage"`（或未来改名后的 `"Grok Build Safe Storage"`）。
//! - Windows：`base64(CryptProtectData(utf8))`（标准 Win32 DPAPI）。

use base64::Engine;
use std::sync::Mutex;

pub const SAFE_STORAGE_PREFIX: &str = "cursor-safe-storage:v1:";

const SALT: &[u8] = b"saltysalt";
const ITERATIONS: u32 = 1003;
const IV: [u8; 16] = [0x20u8; 16];

#[cfg(target_os = "macos")]
const SAFE_STORAGE_SERVICES: &[&str] = &[
    "Cursor Safe Storage",
    "Grok Build Safe Storage",
    "Cursor",
    "Grok Build",
];

/// 这格值是否是 Electron safeStorage 密文。
pub fn is_safe_storage_value(value: &str) -> bool {
    value.trim_start().starts_with(SAFE_STORAGE_PREFIX)
}

/// 若值带 `cursor-safe-storage:v1:` 前缀，尝试解密为 UTF-8 明文；解不开或平台不支持时返回 `None`。
/// 不带前缀的值直接返回 `None`（调用方保留原值）。
pub fn decode_if_encrypted(raw: &str) -> Option<String> {
    let encoded = raw.trim().strip_prefix(SAFE_STORAGE_PREFIX)?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .ok()?;
    decode_os_blob(&bytes)
}

/// 由口令派生 Electron macOS safeStorage 的 AES-128 密钥。
pub fn derive_macos_key(password: &str) -> [u8; 16] {
    let mut key = [0u8; 16];
    pbkdf2::pbkdf2_hmac::<sha1::Sha1>(password.as_bytes(), SALT, ITERATIONS, &mut key);
    key
}

/// 用给定密钥解开 macOS Electron `v10`/`v11` 信封（纯函数，不碰系统钥匙串，便于单测）。
pub fn decrypt_v10_bytes(blob: &[u8], key: &[u8; 16]) -> Option<String> {
    use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};

    if blob.len() <= 3 {
        return None;
    }
    let prefix = &blob[..3];
    if prefix != b"v10" && prefix != b"v11" {
        return None;
    }
    let dec = cbc::Decryptor::<aes::Aes128>::new(key.into(), &IV.into());
    let plain = dec.decrypt_padded_vec_mut::<Pkcs7>(&blob[3..]).ok()?;
    String::from_utf8(plain).ok()
}

/// 把明文打成 `cursor-safe-storage:v1:` + macOS `v10` 信封（单测用）。
#[cfg(test)]
pub fn encrypt_v10_prefixed(plain: &str, key: &[u8; 16]) -> String {
    use aes::cipher::{block_padding::Pkcs7, BlockEncryptMut, KeyIvInit};

    let enc = cbc::Encryptor::<aes::Aes128>::new(key.into(), &IV.into());
    let ct = enc.encrypt_padded_vec_mut::<Pkcs7>(plain.as_bytes());
    let mut raw = b"v10".to_vec();
    raw.extend(ct);
    format!(
        "{SAFE_STORAGE_PREFIX}{}",
        base64::engine::general_purpose::STANDARD.encode(raw)
    )
}

#[cfg(target_os = "macos")]
static MACOS_KEY_CACHE: Mutex<Option<Vec<[u8; 16]>>> = Mutex::new(None);

#[cfg(target_os = "macos")]
fn cached_macos_keys() -> Vec<[u8; 16]> {
    let mut guard = MACOS_KEY_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(keys) = guard.as_ref() {
        return keys.clone();
    }
    let mut keys = Vec::new();
    for service in SAFE_STORAGE_SERVICES {
        let out = std::process::Command::new("/usr/bin/security")
            .args(["find-generic-password", "-s", service, "-w"])
            .output();
        if let Ok(out) = out {
            if out.status.success() {
                let pw = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !pw.is_empty() {
                    let key = derive_macos_key(&pw);
                    if !keys.contains(&key) {
                        keys.push(key);
                    }
                }
            }
        }
    }
    if !keys.is_empty() {
        *guard = Some(keys.clone());
    }
    keys
}

#[cfg(target_os = "macos")]
fn decode_os_blob(blob: &[u8]) -> Option<String> {
    for key in cached_macos_keys() {
        if let Some(plain) = decrypt_v10_bytes(blob, &key) {
            return Some(plain);
        }
    }
    None
}

#[cfg(target_os = "windows")]
fn decode_os_blob(blob: &[u8]) -> Option<String> {
    if blob.is_empty() {
        return None;
    }
    // Windows Electron safeStorage.encryptString 直接走 DPAPI CryptProtectData。
    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }

    #[link(name = "crypt32")]
    extern "system" {
        fn CryptUnprotectData(
            data_in: *const DataBlob,
            data_descr: *mut *mut u16,
            optional_entropy: *const DataBlob,
            reserved: *mut core::ffi::c_void,
            prompt_struct: *const core::ffi::c_void,
            flags: u32,
            data_out: *mut DataBlob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn LocalFree(hmem: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
    }

    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;
    let mut input_buf = blob.to_vec();
    let input = DataBlob {
        cb_data: u32::try_from(input_buf.len()).ok()?,
        pb_data: input_buf.as_mut_ptr(),
    };
    let mut output = DataBlob {
        cb_data: 0,
        pb_data: std::ptr::null_mut(),
    };
    let ok = unsafe {
        CryptUnprotectData(
            &input,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    if ok == 0 || output.pb_data.is_null() {
        return None;
    }
    let slice = unsafe { std::slice::from_raw_parts(output.pb_data, output.cb_data as usize) };
    let decoded = String::from_utf8(slice.to_vec()).ok();
    unsafe {
        LocalFree(output.pb_data.cast());
    }
    decoded
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn decode_os_blob(blob: &[u8]) -> Option<String> {
    // Linux Electron basic_text / peanuts 兜底：v10 使用固定口令 "peanuts"（1 次迭代）。
    use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};
    if blob.len() <= 3 || &blob[..3] != b"v10" {
        return None;
    }
    let mut key = [0u8; 16];
    pbkdf2::pbkdf2_hmac::<sha1::Sha1>(b"peanuts", SALT, 1, &mut key);
    let dec = cbc::Decryptor::<aes::Aes128>::new(&key.into(), &IV.into());
    let plain = dec.decrypt_padded_vec_mut::<Pkcs7>(&blob[3..]).ok()?;
    String::from_utf8(plain).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_cursor_safe_storage_v10_envelope() {
        let key = derive_macos_key("sample-keychain-secret==");
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1c2VyXzAxIn0.sig";
        let wrapped = encrypt_v10_prefixed(jwt, &key);
        assert!(is_safe_storage_value(&wrapped));
        assert!(!is_safe_storage_value(jwt));

        let b64 = wrapped.strip_prefix(SAFE_STORAGE_PREFIX).unwrap();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .unwrap();
        assert_eq!(decrypt_v10_bytes(&bytes, &key).as_deref(), Some(jwt));
        assert_eq!(decrypt_v10_bytes(&bytes, &derive_macos_key("wrong")), None);
    }

    #[test]
    fn rejects_non_v10_v11_prefixes() {
        let key = derive_macos_key("secret");
        assert_eq!(decrypt_v10_bytes(b"v99abcdef", &key), None);
        assert_eq!(decrypt_v10_bytes(b"v1", &key), None);
    }
}
