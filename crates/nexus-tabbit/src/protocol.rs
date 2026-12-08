//! Tabbit 浏览器站点识别、Cookie 规范化、Chromium v10/v11 解密、模型目录与额度解析。

use aes::cipher::{BlockDecryptMut, KeyIvInit};
use base64::Engine;
use nexus_core::{AppError, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const SITE_CN: &str = "https://web.tabbit.com";
pub const SITE_GLOBAL: &str = "https://web.tabbit.ai";
pub const TABBIT_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/155.0.0.0 Safari/537.36";
pub const DEVICE_HASH: &str = "3713eb6543ed2726194a44f52cc053818ff123110f55cad8062070649ac9a40c";

pub const ROUTE_PREFIXES: &[&str] = &["tabbit/"];

pub const STATIC_MODELS: &[&str] = &[
    "Default",
    "DeepSeek-V4.1-Flash",
    "GLM-5.3-Flash",
    "GLM-5.3",
    "Qwen3.8-Max",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TabbitSite {
    Cn,
    Global,
}

impl TabbitSite {
    pub fn from_url(raw: &str) -> Self {
        if raw.to_ascii_lowercase().contains("tabbit.ai") {
            TabbitSite::Global
        } else {
            TabbitSite::Cn
        }
    }

    pub fn base_url(self) -> &'static str {
        match self {
            TabbitSite::Cn => SITE_CN,
            TabbitSite::Global => SITE_GLOBAL,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            TabbitSite::Cn => "国内站",
            TabbitSite::Global => "国际站",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TabbitUsageSnapshot {
    pub used_percent: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cycle_start: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cycle_end: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TabbitCheckinSnapshot {
    pub outcome: String,
    pub signed_today: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub streak_days: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reward: Option<f64>,
    pub message: String,
    pub checked_at: String,
}

pub fn all_static_model_ids() -> Vec<String> {
    STATIC_MODELS.iter().map(|s| (*s).to_string()).collect()
}

pub fn strip_route_prefix(model: &str) -> &str {
    let trimmed = model.trim();
    for p in ROUTE_PREFIXES {
        if trimmed.len() >= p.len() && trimmed[..p.len()].eq_ignore_ascii_case(p) {
            return &trimmed[p.len()..];
        }
    }
    trimmed
}

pub fn owns_model(model: &str) -> bool {
    let trimmed = model.trim();
    ROUTE_PREFIXES
        .iter()
        .any(|p| trimmed.len() >= p.len() && trimmed[..p.len()].eq_ignore_ascii_case(p))
}

pub fn normalize_site(raw: Option<&str>) -> String {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) if s.to_ascii_lowercase().contains("tabbit.ai") => SITE_GLOBAL.to_string(),
        Some(s) if s.starts_with("http://") || s.starts_with("https://") => {
            s.trim_end_matches('/').to_string()
        }
        _ => SITE_CN.to_string(),
    }
}

/// 从粘贴的裸 JWT 或完整 Cookie 行提取 `(标准化 Cookie 头, token 值, 可选 uid, 可选过期时间戳)`。
pub fn normalize_cookie_header(raw: &str) -> Result<(String, String, Option<String>, Option<i64>)> {
    let trimmed = raw
        .trim()
        .strip_prefix("Cookie:")
        .or_else(|| raw.trim().strip_prefix("cookie:"))
        .unwrap_or(raw.trim())
        .trim();
    if trimmed.is_empty() {
        return Err(AppError::invalid(
            "请粘贴 Tabbit 的 token 值或完整 Cookie 字符串。",
        ));
    }

    let (mut cookie_header, token_val, mut uid_opt) = if !trimmed.contains('=') {
        let tok = trimmed.trim_matches('"').trim().to_string();
        (format!("token={tok}"), tok, None)
    } else {
        let mut tok = String::new();
        let mut uid = None;
        for seg in trimmed.split(';') {
            let Some((k, v)) = seg.trim().split_once('=') else {
                continue;
            };
            let k = k.trim();
            let v = v.trim();
            if k == "token" && !v.is_empty() {
                tok = v.to_string();
            } else if k == "user_id" && !v.is_empty() {
                uid = Some(v.to_string());
            }
        }
        if tok.is_empty() {
            return Err(AppError::invalid(
                "Cookie 中未找到 `token=...` 字段，请确认已在 Tabbit 网页或客户端登录。",
            ));
        }
        (trimmed.to_string(), tok, uid)
    };

    let (claim_uid, exp_epoch) = parse_jwt_claims(&token_val);
    if uid_opt.is_none() {
        uid_opt = claim_uid;
    }
    if let Some(ref uid) = uid_opt {
        if !cookie_header.contains("user_id=") {
            cookie_header.push_str(&format!("; user_id={uid}; SAPISID={uid}"));
        }
    }
    if !cookie_header.contains("managed=") {
        cookie_header.push_str("; managed=tab_browser");
    }

    Ok((cookie_header, token_val, uid_opt, exp_epoch))
}

pub fn parse_jwt_claims(token: &str) -> (Option<String>, Option<i64>) {
    let Some(part) = token.split('.').nth(1) else {
        return (None, None);
    };
    let Ok(bytes) = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(part)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(part))
    else {
        return (None, None);
    };
    let Ok(v) = serde_json::from_slice::<Value>(&bytes) else {
        return (None, None);
    };
    let uid = v
        .get("sub")
        .or_else(|| v.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let exp = v.get("exp").and_then(Value::as_i64);
    (uid, exp)
}

pub fn build_tabbit_headers(cookie_header: &str, site: &str) -> Vec<(String, String)> {
    let clean_site = site.trim_end_matches('/');
    vec![
        ("Cookie".to_string(), cookie_header.to_string()),
        ("Accept".to_string(), "application/json".to_string()),
        ("User-Agent".to_string(), TABBIT_UA.to_string()),
        ("unique-uuid".to_string(), uuid::Uuid::new_v4().to_string()),
        ("Origin".to_string(), clean_site.to_string()),
        ("Referer".to_string(), format!("{clean_site}/newtab")),
    ]
}

/// 解密 macOS Chromium (Tabbit) `Cookies` 表中的 `encrypted_value`（`v10` / `v11` 前缀）。
pub fn decrypt_chromium_cookie(encrypted: &[u8], password: &str, host: &str) -> Result<String> {
    if encrypted.len() <= 3 {
        return Err(AppError::invalid("Cookie 密文过短。"));
    }
    let prefix = &encrypted[..3];
    if prefix != b"v10" && prefix != b"v11" {
        return Err(AppError::invalid("不支持的 Cookie 加密版本。"));
    }
    let ciphertext = &encrypted[3..];
    if ciphertext.is_empty() || ciphertext.len() % 16 != 0 {
        return Err(AppError::invalid("Cookie 密文长度不是分组倍数。"));
    }

    let mut key = [0u8; 16];
    pbkdf2::pbkdf2_hmac::<sha1::Sha1>(password.as_bytes(), b"saltysalt", 1003, &mut key);
    let iv = [0x20u8; 16];
    let mut buf = ciphertext.to_vec();
    let dec = cbc::Decryptor::<aes::Aes128>::new((&key).into(), (&iv).into());
    let decrypted = dec
        .decrypt_padded_mut::<aes::cipher::block_padding::NoPadding>(&mut buf)
        .map_err(|_| AppError::invalid("解密 Tabbit Cookie 失败。"))?;

    let pad = *decrypted.last().unwrap_or(&0) as usize;
    let unpadded = if (1..=16).contains(&pad) && pad <= decrypted.len() {
        &decrypted[..decrypted.len() - pad]
    } else {
        decrypted
    };

    let host_hash = Sha256::digest(host.as_bytes());
    let payload = if unpadded.len() > 32 && unpadded[..32] == host_hash[..] {
        &unpadded[32..]
    } else {
        unpadded
    };
    String::from_utf8(payload.to_vec()).map_err(|_| {
        AppError::invalid("解密后的 Tabbit Cookie 不是合法 UTF-8（钥匙串密码可能不匹配）。")
    })
}

pub fn parse_models_catalog(body: &Value) -> Vec<String> {
    let list = body
        .get("models")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut out = Vec::new();
    for m in list {
        if m.get("hidden").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let Some(name) = m
            .get("display_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if !out.iter().any(|x: &String| x == name) {
            out.push(name.to_string());
        }
    }
    out
}

pub fn parse_usage_snapshot(body: &Value) -> TabbitUsageSnapshot {
    let data = body.get("data").unwrap_or(body);
    let pct_raw = data
        .get("usage_percentage")
        .or_else(|| data.get("used_percentage"))
        .and_then(|v| {
            v.as_str()
                .map(|s| s.trim().trim_end_matches('%').to_string())
                .or_else(|| v.as_f64().map(|n| n.to_string()))
        });
    let used_percent = pct_raw
        .as_deref()
        .and_then(|s| s.parse::<f64>().ok())
        .map(|n| ((n * 100.0).round() / 100.0).clamp(0.0, 100.0))
        .unwrap_or(0.0);
    let usage_text = data
        .get("usage_percentage")
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .or_else(|| Some(format!("{used_percent}%")));
    let cycle_start = data
        .get("cycle_start_date")
        .or_else(|| data.get("start_date"))
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let cycle_end = data
        .get("cycle_end_date")
        .or_else(|| data.get("end_date"))
        .or_else(|| data.get("reset_date"))
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let plan = data
        .get("plan_name")
        .or_else(|| data.get("plan_type"))
        .or_else(|| data.get("tier"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(ToString::to_string);

    TabbitUsageSnapshot {
        used_percent,
        usage_text,
        cycle_start,
        cycle_end,
        plan,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::BlockEncryptMut;
    use serde_json::json;

    #[test]
    fn decrypts_v10_chromium_cookie_with_host_hash_prefix() {
        let password = "test-safe-storage-pw";
        let host = "web.tabbit.com";
        let secret_token = "eyJhbGciOiJub25lIn0.eyJzdWIiOiJ1MTIzIn0.sig";

        let mut plain = Vec::new();
        plain.extend_from_slice(&Sha256::digest(host.as_bytes()));
        plain.extend_from_slice(secret_token.as_bytes());
        let pad = 16 - (plain.len() % 16);
        plain.extend(std::iter::repeat_n(pad as u8, pad));

        let mut key = [0u8; 16];
        pbkdf2::pbkdf2_hmac::<sha1::Sha1>(password.as_bytes(), b"saltysalt", 1003, &mut key);
        let iv = [0x20u8; 16];
        let enc = cbc::Encryptor::<aes::Aes128>::new((&key).into(), (&iv).into());
        let cipher = enc.encrypt_padded_vec_mut::<aes::cipher::block_padding::NoPadding>(&plain);
        let mut blob = b"v10".to_vec();
        blob.extend_from_slice(&cipher);

        let out = decrypt_chromium_cookie(&blob, password, host).unwrap();
        assert_eq!(out, secret_token);
    }

    #[test]
    fn parses_usage_percentage_and_catalog() {
        let u = parse_usage_snapshot(&json!({
            "usage_percentage": "18.45%",
            "cycle_start_date": "2026.12.01",
            "cycle_end_date": "2026.12.08"
        }));
        assert_eq!(u.used_percent, 18.45);
        assert_eq!(u.cycle_end.as_deref(), Some("2026.12.08"));

        let models = parse_models_catalog(&json!({
            "models": [
                { "display_name": "Default", "hidden": false },
                { "display_name": "DeepSeek-V4.1-Flash", "hidden": false },
                { "display_name": "Hidden-Test", "hidden": true }
            ]
        }));
        assert_eq!(models, vec!["Default", "DeepSeek-V4.1-Flash"]);
    }
}
