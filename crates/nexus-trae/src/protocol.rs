//! Trae 双区端点、设备签名、本机客户端会话解码、模型目录与额度解析。

use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};
use base64::Engine;
use rand::{Rng, RngExt};
use ring::rand::SystemRandom;
use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_ASN1_SIGNING};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256, Sha512};

pub const CLIENT_ID: &str = "ono9krqynydwx5";
pub const SOLO_CLIENT_ID: &str = "en1oxy7wnw8j9n";
pub const APP_ID: &str = "6eefa01c-1036-4c7e-9ca5-d891f63bfcd8";
pub const CLIENT_VERSION: &str = "0.1.69";
pub const CLIENT_VERSION_CODE: &str = "20260917";
pub const BRAND: &str = "ASUS TUF Gaming A15 FA507RM_FA507RM";

pub const FUNCTIONS: &[&str] = &[
    "chat_v3",
    "solo_work_lite",
    "solo_agent",
    "solo_agent_lite",
    "solo_coder",
    "builder_v3",
    "builder",
];

pub const ROUTE_PREFIXES: &[&str] = &["trae/", "trae-cn/", "trae-global/"];

pub const DOMESTIC_MODELS: &[&str] = &[
    "deepseek-v4.1-flash",
    "DeepSeek-V4-Pro",
    "DeepSeek-V4-Flash",
    "glm-5.3",
    "glm-5.3-flash",
    "glm-5.2",
    "glm-5",
    "kimi-k2.6",
    "qwen-3.7-plus",
    "doubao-seed-2.1-pro",
];

pub const GLOBAL_MODELS: &[&str] = &[
    "gpt-5.4",
    "gemini-3-flash",
    "kimi-k2.5",
    "minimax-m2",
    "deepseek-v3.2",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TraeBackend {
    Domestic,
    Global,
}

impl TraeBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            TraeBackend::Domestic => "domestic",
            TraeBackend::Global => "global",
        }
    }

    pub fn from_raw(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "global" | "intl" | "international" | "trae-global" | "trae.ai" => TraeBackend::Global,
            _ => TraeBackend::Domestic,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            TraeBackend::Domestic => "国内版",
            TraeBackend::Global => "国际版",
        }
    }

    pub fn web_host(self) -> &'static str {
        match self {
            TraeBackend::Domestic => "https://www.trae.cn",
            TraeBackend::Global => "https://www.trae.ai",
        }
    }

    pub fn console_host(self) -> &'static str {
        match self {
            TraeBackend::Domestic => "https://console.enterprise.trae.cn",
            TraeBackend::Global => "https://console.enterprise.trae.ai",
        }
    }

    pub fn default_auth_host(self) -> &'static str {
        match self {
            TraeBackend::Domestic => "https://api.trae.cn",
            TraeBackend::Global => "https://growsg-normal.trae.ai",
        }
    }

    pub fn default_api_endpoint(
        self,
        region: Option<&str>,
        enterprise_host: Option<&str>,
    ) -> String {
        if let Some(ent) = enterprise_host.map(str::trim).filter(|s| !s.is_empty()) {
            let with_scheme = if ent.starts_with("http://") || ent.starts_with("https://") {
                ent.trim_end_matches('/').to_string()
            } else {
                format!("https://{}", ent.trim_end_matches('/'))
            };
            return with_scheme;
        }
        match self {
            TraeBackend::Domestic => "https://trae-api-cn.mchost.guru".to_string(),
            TraeBackend::Global => {
                let is_us = region
                    .map(|r| r.trim().to_ascii_uppercase().starts_with("US"))
                    .unwrap_or(false);
                if is_us {
                    "https://coreva-normal.trae.ai".to_string()
                } else {
                    "https://coresg-normal.trae.ai".to_string()
                }
            }
        }
    }

    pub fn pay_host(self, region: Option<&str>, endpoint: &str) -> &'static str {
        match self {
            TraeBackend::Domestic => "https://api.trae.cn",
            TraeBackend::Global => {
                let is_us = region
                    .map(|r| r.trim().to_ascii_uppercase().starts_with("US"))
                    .unwrap_or(false)
                    || endpoint.to_ascii_lowercase().contains("api-us")
                    || endpoint.to_ascii_lowercase().contains("coreva");
                if is_us {
                    "https://api-us-east.trae.ai"
                } else {
                    "https://api-sg-central.trae.ai"
                }
            }
        }
    }

    pub fn ide_version(self) -> &'static str {
        match self {
            TraeBackend::Domestic => "3.3.65",
            TraeBackend::Global => "3.5.51",
        }
    }

    pub fn plugin_version(self) -> &'static str {
        match self {
            TraeBackend::Domestic => "2.3.24254",
            TraeBackend::Global => "2.3.62834",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TraeUsageSnapshot {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    pub unit: String,
    pub used: f64,
    pub limit: f64,
    pub remaining: f64,
    pub used_percent: Option<f64>,
    pub unlimited: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_at: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TraeCheckinSnapshot {
    pub outcome: String,
    pub checked_in_today: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reward_credits: Option<f64>,
    pub message: String,
    pub checked_at: String,
}

pub fn catalog_for_backend(backend: TraeBackend) -> Vec<String> {
    let slice = match backend {
        TraeBackend::Domestic => DOMESTIC_MODELS,
        TraeBackend::Global => GLOBAL_MODELS,
    };
    slice.iter().map(|s| (*s).to_string()).collect()
}

pub fn all_static_model_ids() -> Vec<String> {
    let mut out = Vec::new();
    for m in DOMESTIC_MODELS.iter().chain(GLOBAL_MODELS.iter()) {
        if !out.iter().any(|x: &String| x.eq_ignore_ascii_case(m)) {
            out.push((*m).to_string());
        }
    }
    out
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

pub fn random_digits(len: usize) -> String {
    let mut rng = rand::rng();
    let mut out = String::with_capacity(len);
    for i in 0..len {
        let d: u8 = if i == 0 {
            rng.random_range(1..=9)
        } else {
            rng.random_range(0..=9)
        };
        out.push(char::from(b'0' + d));
    }
    out
}

pub fn random_hex(bytes_len: usize) -> String {
    let mut rng = rand::rng();
    let mut buf = vec![0u8; bytes_len];
    rng.fill_bytes(&mut buf);
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// 生成 P-256 设备公私钥对：返回 `(SPKI PEM 公钥, PKCS#8 Base64 私钥)`。
pub fn generate_device_keypair() -> Option<(String, String)> {
    const P256_SPKI_PREFIX: &[u8] = &[
        0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08,
        0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00,
    ];
    let rng = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).ok()?;
    let kp =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &rng).ok()?;
    let mut spki = Vec::with_capacity(P256_SPKI_PREFIX.len() + kp.public_key().as_ref().len());
    spki.extend_from_slice(P256_SPKI_PREFIX);
    spki.extend_from_slice(kp.public_key().as_ref());
    let pub_b64 = base64::engine::general_purpose::STANDARD.encode(&spki);
    let pub_pem = format!("-----BEGIN PUBLIC KEY-----\n{pub_b64}\n-----END PUBLIC KEY-----\n");
    let priv_b64 = base64::engine::general_purpose::STANDARD.encode(pkcs8.as_ref());
    Some((pub_pem, priv_b64))
}

pub fn sign_device_proof(
    path: &str,
    client_id: &str,
    refresh_token: &str,
    pkcs8_b64: &str,
    timestamp_secs: i64,
    nonce: &str,
) -> Option<Value> {
    let pkcs8_bytes = base64::engine::general_purpose::STANDARD
        .decode(pkcs8_b64.trim())
        .ok()?;
    let rng = SystemRandom::new();
    let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &pkcs8_bytes, &rng).ok()?;
    let payload = format!("POST\n{path}\n{client_id}\n{refresh_token}\n{timestamp_secs}\n{nonce}");
    let sig = kp.sign(&rng, payload.as_bytes()).ok()?;
    Some(serde_json::json!({
        "Signature": base64::engine::general_purpose::STANDARD.encode(sig.as_ref()),
        "Timestamp": timestamp_secs,
        "Nonce": nonce,
    }))
}

pub fn jwt_exp_epoch(token: &str) -> Option<i64> {
    let part = token.split('.').nth(1)?;
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(part)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(part))
        .ok()?;
    let v: Value = serde_json::from_slice(&raw).ok()?;
    let exp = v.get("exp").and_then(Value::as_i64)?;
    Some(if exp > 100_000_000_000 {
        exp / 1000
    } else {
        exp
    })
}

pub fn is_saas_jwt(token: &str) -> bool {
    let Some(part) = token.split('.').nth(1) else {
        return false;
    };
    let Ok(raw) = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(part)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(part))
    else {
        return false;
    };
    let Ok(v) = serde_json::from_slice::<Value>(&raw) else {
        return false;
    };
    let scope = v
        .get("scope")
        .and_then(Value::as_str)
        .or_else(|| {
            v.get("data")
                .and_then(|d| d.get("scope"))
                .and_then(Value::as_str)
        })
        .unwrap_or("");
    scope.eq_ignore_ascii_case("saas")
}

pub fn build_ide_headers(
    token: &str,
    uid: &str,
    device_id: &str,
    machine_id: &str,
) -> Vec<(String, String)> {
    vec![
        ("Content-Type".to_string(), "application/json".to_string()),
        (
            "Authorization".to_string(),
            format!("Cloud-IDE-JWT {token}"),
        ),
        ("X-Cloudide-Token".to_string(), token.to_string()),
        ("x-ide-token".to_string(), token.to_string()),
        ("x-uid".to_string(), uid.to_string()),
        ("x-app-id".to_string(), APP_ID.to_string()),
        ("x-device-id".to_string(), device_id.to_string()),
        ("x-machine-id".to_string(), machine_id.to_string()),
        ("x-request-id".to_string(), uuid::Uuid::new_v4().to_string()),
        ("x-app-version".to_string(), CLIENT_VERSION.to_string()),
        (
            "x-app-version-code".to_string(),
            CLIENT_VERSION_CODE.to_string(),
        ),
        ("x-ide-version".to_string(), CLIENT_VERSION.to_string()),
        (
            "x-ide-version-code".to_string(),
            CLIENT_VERSION_CODE.to_string(),
        ),
        ("x-ide-version-type".to_string(), "stable".to_string()),
        ("x-device-cpu".to_string(), "AMD".to_string()),
        ("x-device-brand".to_string(), BRAND.to_string()),
        ("x-device-type".to_string(), "windows".to_string()),
        ("x-os-version".to_string(), "Windows 10".to_string()),
        ("x-system-type".to_string(), "Windows".to_string()),
    ]
}

/// Trae CN 签到专用 15 位设备号（固定按账号派生，不随机轮换）。
pub fn ug_device_15(device_id: &str, uid: &str) -> String {
    if device_id.len() == 15 && device_id.chars().all(|c| c.is_ascii_digit()) {
        return device_id.to_string();
    }
    let mut hasher = Sha256::new();
    hasher.update(format!("trae-cn-device\0{device_id}\0{uid}").as_bytes());
    let digest = hasher.finalize();
    let mut acc: u128 = 0;
    for b in &digest[..15] {
        acc = (acc << 8) | u128::from(*b);
    }
    let val = 100_000_000_000_000u128 + (acc % 900_000_000_000_000u128);
    val.to_string()
}

pub fn build_ug_headers(token: &str, device_id_15: &str) -> Vec<(String, String)> {
    let ua = format!(
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) TRAE-SOLO-CN/{CLIENT_VERSION} Chrome/120.0.6099.291 Electron/28.2.10 Safari/537.36"
    );
    vec![
        ("Content-Type".to_string(), "application/json".to_string()),
        (
            "Authorization".to_string(),
            format!("Cloud-IDE-JWT {token}"),
        ),
        ("User-Agent".to_string(), ua),
        ("x-device-id".to_string(), device_id_15.to_string()),
        ("x-device-brand".to_string(), BRAND.to_string()),
        ("x-device-type".to_string(), "Windows".to_string()),
        ("x-os-version".to_string(), "10.0.22631".to_string()),
        ("x-app-version".to_string(), CLIENT_VERSION.to_string()),
    ]
}

fn seeded_bytes(seed: &str, salt: &str, count: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(count + 32);
    let mut i: u32 = 0;
    while out.len() < count {
        let mut h = Sha256::new();
        h.update(format!("{salt}:{seed}").as_bytes());
        h.update(i.to_be_bytes());
        out.extend_from_slice(&h.finalize());
        i += 1;
    }
    out.truncate(count);
    out
}

pub fn build_client_shape_headers(token: &str, uid: &str) -> Vec<(String, String)> {
    let dev_id: String = seeded_bytes(uid, "devid", 15)
        .into_iter()
        .map(|b| char::from(b'0' + (b % 10)))
        .collect();
    let mut m = seeded_bytes(uid, "market", 16);
    m[6] = (m[6] & 0x0f) | 0x40;
    m[8] = (m[8] & 0x3f) | 0x80;
    let hex_m: String = m.iter().map(|b| format!("{b:02x}")).collect();
    let market_uid = format!(
        "{}-{}-{}-{}-{}",
        &hex_m[0..8],
        &hex_m[8..12],
        &hex_m[12..16],
        &hex_m[16..20],
        &hex_m[20..32]
    );
    let sess_hex: String = seeded_bytes(uid, "sess", 32)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();

    vec![
        (
            "Authorization".to_string(),
            format!("Cloud-IDE-JWT {token}"),
        ),
        ("Accept".to_string(), "*/*".to_string()),
        ("Accept-Language".to_string(), "zh-CN".to_string()),
        ("Content-Type".to_string(), "application/json".to_string()),
        (
            "User-Agent".to_string(),
            "VSCode 1.107.1 (TRAE SOLO CN)".to_string(),
        ),
        (
            "x-market-client-id".to_string(),
            "VSCode 1.107.1".to_string(),
        ),
        ("x-market-user-id".to_string(), market_uid),
        ("x-user-region".to_string(), "CN".to_string()),
        ("x-device-id".to_string(), dev_id),
        ("x-lgw-req-sdk-type".to_string(), "3".to_string()),
        ("package-type".to_string(), "stable_cn".to_string()),
        ("x-lscbd-aid".to_string(), "787976".to_string()),
        ("x-lscbd-platform".to_string(), "windows".to_string()),
        ("app-version".to_string(), "0.1.45".to_string()),
        (
            "x-tt-trace-id".to_string(),
            format!("00-{}-01", random_hex(8)),
        ),
        ("vscode-sessionid".to_string(), sess_hex),
        ("x-request-id".to_string(), uuid::Uuid::new_v4().to_string()),
    ]
}

/// 解码本机 Trae 客户端 `storage.json` 里的 `iCubeAuthInfo://icube.cloudide`。
pub fn decode_local_client_auth(raw: &str) -> Option<Value> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('{') {
        return serde_json::from_str::<Value>(trimmed).ok();
    }
    let buf = base64::engine::general_purpose::STANDARD
        .decode(trimmed)
        .ok()?;
    if buf.len() <= 102 {
        return None;
    }
    let header_hex: String = buf[..6].iter().map(|b| format!("{b:02x}")).collect();
    let salt: Vec<u8> = match header_hex.as_str() {
        "746305100000" => {
            const A: [u8; 64] = [
                82, 9, 106, 213, 48, 54, 165, 56, 191, 64, 163, 158, 129, 243, 215, 251, 124, 227,
                57, 130, 155, 47, 255, 135, 52, 142, 67, 68, 196, 222, 233, 203, 84, 123, 148, 50,
                166, 194, 35, 61, 238, 76, 149, 11, 66, 250, 195, 78, 8, 46, 161, 102, 40, 217, 36,
                178, 118, 91, 162, 73, 109, 139, 209, 37,
            ];
            const B: [u8; 64] = [
                31, 221, 168, 51, 136, 7, 199, 49, 177, 18, 16, 89, 39, 128, 236, 95, 96, 81, 127,
                169, 25, 181, 74, 13, 45, 229, 122, 159, 147, 201, 156, 239, 160, 224, 59, 77, 174,
                42, 245, 176, 200, 235, 187, 60, 131, 83, 153, 97, 23, 43, 4, 126, 186, 119, 214,
                38, 225, 105, 20, 99, 85, 33, 12, 125,
            ];
            A.iter().zip(B.iter()).map(|(x, y)| x ^ y).collect()
        }
        "123920200203" => {
            const A: [u8; 64] = [
                191, 192, 216, 250, 122, 246, 220, 97, 31, 254, 98, 27, 8, 72, 71, 176, 135, 99,
                96, 18, 127, 101, 203, 104, 211, 102, 191, 125, 37, 72, 150, 156, 51, 229, 121, 35,
                17, 153, 141, 177, 110, 131, 150, 128, 172, 255, 254, 6, 18, 140, 55, 62, 236, 249,
                135, 64, 135, 12, 117, 4, 89, 149, 168, 209,
            ];
            const B: [u8; 64] = [
                246, 204, 26, 232, 232, 70, 129, 109, 223, 146, 169, 242, 23, 241, 105, 145, 50,
                196, 165, 42, 254, 120, 3, 54, 244, 207, 209, 85, 53, 6, 138, 106, 175, 148, 31,
                204, 186, 186, 165, 182, 87, 142, 49, 10, 39, 110, 26, 154, 86, 56, 173, 125, 18,
                64, 198, 225, 99, 99, 83, 82, 191, 134, 76, 170,
            ];
            A.iter().zip(B.iter()).map(|(x, y)| x ^ y).collect()
        }
        _ => return None,
    };

    let rand_hash = Sha512::digest(&buf[6..38]);
    let mut key_hasher = Sha512::new();
    key_hasher.update(rand_hash);
    key_hasher.update(&salt);
    let key_material = key_hasher.finalize();

    let mut cipher_buf = buf[38..].to_vec();
    let dec =
        cbc::Decryptor::<aes::Aes128>::new_from_slices(&key_material[..16], &key_material[16..32])
            .ok()?;
    let plain = dec.decrypt_padded_mut::<Pkcs7>(&mut cipher_buf).ok()?;
    if plain.len() < 64 {
        return None;
    }
    let body = &plain[64..];
    if Sha512::digest(body).as_slice() != &plain[..64] {
        return None;
    }
    serde_json::from_slice::<Value>(body).ok()
}

fn round2(n: f64) -> f64 {
    (n * 100.0).round() / 100.0
}

fn num_of(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n.as_f64().filter(|f| f.is_finite()),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok().filter(|f| f.is_finite()),
        _ => None,
    }
}

fn epoch_to_iso(raw: Option<&Value>) -> Option<String> {
    let v = raw?;
    if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(n) = s.parse::<i64>() {
            let secs = if n > 100_000_000_000 { n / 1000 } else { n };
            return time::OffsetDateTime::from_unix_timestamp(secs)
                .ok()
                .and_then(|t| {
                    t.format(&time::format_description::well_known::Rfc3339)
                        .ok()
                });
        }
        return Some(s.to_string());
    }
    let n = v.as_i64()?;
    if n <= 0 {
        return None;
    }
    let secs = if n > 100_000_000_000 { n / 1000 } else { n };
    time::OffsetDateTime::from_unix_timestamp(secs)
        .ok()
        .and_then(|t| {
            t.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
}

pub fn parse_domestic_credits(body: &Value) -> TraeUsageSnapshot {
    let packs = body
        .get("user_entitlement_pack_list")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut limit = 0.0f64;
    let mut used = 0.0f64;
    let mut unlimited = false;
    let mut soonest_end: Option<i64> = None;

    let now_secs = time::OffsetDateTime::now_utc().unix_timestamp();
    for p in packs {
        let base = p.get("entitlement_base_info").unwrap_or(&Value::Null);
        let Some(l) = num_of(base.get("quota").and_then(|q| q.get("credits_limit"))) else {
            continue;
        };
        let u = num_of(p.get("usage").and_then(|u| u.get("credits_amount"))).unwrap_or(0.0);
        if (l - (-1.0)).abs() < f64::EPSILON {
            unlimited = true;
        } else if l >= 0.0 {
            limit += l;
        }
        if u > 0.0 {
            used += u;
        }
        let end_raw = base
            .get("end_time")
            .or_else(|| base.get("expire_time"))
            .or_else(|| p.get("end_time"));
        if let Some(end_n) = end_raw.and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
        }) {
            let end_secs = if end_n > 100_000_000_000 {
                end_n / 1000
            } else {
                end_n
            };
            let has_left = (l - (-1.0)).abs() < f64::EPSILON || (l > 0.0 && u < l);
            if end_secs > now_secs && has_left {
                soonest_end = Some(soonest_end.map_or(end_secs, |prev| prev.min(end_secs)));
            }
        }
    }

    let plan = if body
        .get("is_credits_billing")
        .and_then(Value::as_bool)
        .unwrap_or(limit > 0.0)
    {
        Some("积分套餐".to_string())
    } else {
        Some("免费版".to_string())
    };
    let remaining = if unlimited {
        0.0
    } else {
        round2((limit - used).max(0.0))
    };
    let used_percent = if unlimited || limit <= 0.0 {
        None
    } else {
        Some(round2(((used / limit) * 100.0).clamp(0.0, 100.0)))
    };
    let reset_at = soonest_end.and_then(|secs| {
        time::OffsetDateTime::from_unix_timestamp(secs)
            .ok()
            .and_then(|t| {
                t.format(&time::format_description::well_known::Rfc3339)
                    .ok()
            })
    });

    TraeUsageSnapshot {
        plan,
        unit: "积分".to_string(),
        used: round2(used),
        limit: round2(limit),
        remaining,
        used_percent,
        unlimited,
        reset_at,
    }
}

pub fn parse_global_dollars(body: &Value) -> TraeUsageSnapshot {
    let packs = body
        .get("user_entitlement_pack_list")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for p in packs {
        let Some(base) = p.get("entitlement_base_info") else {
            continue;
        };
        let Some(quota) = base.get("quota") else {
            continue;
        };
        let basic = num_of(quota.get("basic_usage_limit")).unwrap_or(0.0);
        let bonus = num_of(quota.get("bonus_usage_limit")).unwrap_or(0.0);
        let used_basic =
            num_of(p.get("usage").and_then(|u| u.get("basic_usage_amount"))).unwrap_or(0.0);
        let used_bonus =
            num_of(p.get("usage").and_then(|u| u.get("bonus_usage_amount"))).unwrap_or(0.0);
        let limit = round2(basic + bonus);
        let used = round2(used_basic + used_bonus);
        let remaining = round2((limit - used).max(0.0));
        let used_percent = if limit > 0.0 {
            Some(round2(((used / limit) * 100.0).clamp(0.0, 100.0)))
        } else {
            None
        };
        let plan = p
            .get("display_desc")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .or_else(|| Some("Free".to_string()));
        return TraeUsageSnapshot {
            plan,
            unit: "USD".to_string(),
            used,
            limit,
            remaining,
            used_percent,
            unlimited: false,
            reset_at: epoch_to_iso(base.get("end_time")),
        };
    }
    TraeUsageSnapshot {
        plan: Some("Free".to_string()),
        unit: "USD".to_string(),
        ..TraeUsageSnapshot::default()
    }
}

pub fn parse_batch_models(body: &Value) -> Vec<String> {
    let groups = body
        .get("function_configs")
        .or_else(|| body.get("data").and_then(|d| d.get("function_configs")))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut out = Vec::new();
    for g in groups {
        let Some(list) = g.get("config_info_list").and_then(Value::as_array) else {
            continue;
        };
        for m in list {
            if m.get("config_switch").and_then(Value::as_bool) == Some(false) {
                continue;
            }
            if let Some(usage) = m.get("usage").and_then(Value::as_str) {
                if !usage.is_empty() && usage != "chat_completion" {
                    continue;
                }
            }
            if m.get("is_invisible_to_user").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            let Some(id) = m
                .get("config_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.to_ascii_lowercase().starts_with("custom_model"))
            else {
                continue;
            };
            if !out
                .iter()
                .any(|existing: &String| existing.eq_ignore_ascii_case(id))
            {
                out.push(id.to_string());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn generates_device_keypair_and_signs_proof() {
        let (pub_pem, priv_b64) = generate_device_keypair().unwrap();
        assert!(pub_pem.starts_with("-----BEGIN PUBLIC KEY-----"));
        let proof = sign_device_proof(
            "/trae/api/v3/oauth/ExchangeToken",
            SOLO_CLIENT_ID,
            "rt_123",
            &priv_b64,
            1_700_000_000,
            "nonce123",
        )
        .unwrap();
        assert!(proof["Signature"].as_str().unwrap().len() > 40);
    }

    #[test]
    fn parses_domestic_credits_and_ug_device() {
        let dev = ug_device_15("1234567890123456", "998877");
        assert_eq!(dev.len(), 15);
        assert!(!dev.starts_with('0'));

        let snap = parse_domestic_credits(&json!({
            "is_credits_billing": true,
            "user_entitlement_pack_list": [
                {
                    "entitlement_base_info": {
                        "quota": { "credits_limit": 1000 },
                        "end_time": 4_102_444_800i64
                    },
                    "usage": { "credits_amount": 235.5 }
                }
            ]
        }));
        assert_eq!(snap.limit, 1000.0);
        assert_eq!(snap.used, 235.5);
        assert_eq!(snap.remaining, 764.5);
        assert_eq!(snap.used_percent, Some(23.55));
    }
}
