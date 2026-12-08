//! Kimi Work 协议常量、桌面端文件寻址、Moonshot 工具参数清洗与额度解析。

use base64::Engine;
use nexus_core::{now_iso, AppError, ErrorCode, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub const ROUTE_PREFIXES: &[&str] = &["kimi-work/", "kimi/"];
pub const WORK_BASE_URL: &str = "https://agent-gw.kimi.com/coding/v1";
pub const REFRESH_URL: &str =
    "https://auth.kimi.com/api/account.gateway.v1.AuthService/RefreshToken";
pub const STATS_URL: &str =
    "https://www.kimi.com/apiv2/kimi.gateway.membership.v2.MembershipService/GetSubscriptionStats";
pub const CONFIG_URL: &str =
    "https://www.kimi.com/apiv2/kimi.gateway.config.v1.ConfigService/DescribeKimiWorkConfig";

pub const CLI_VERSION: &str = "0.36.0";
pub const DAIMON_VERSION: &str = "0.6.10";
pub const DESKTOP_VERSION: &str = "3.2.17";

pub const STATIC_MODELS: &[&str] = &[
    "k3d1-agent",
    "k3d1-agent-fast",
    "k3-agent",
    "k3-agent-fast",
    "k2d8-preview",
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KimiWorkUsage {
    /// 月度共享池已用百分比（0–100）。
    pub percent_used: f64,
    /// Kimi Code 在同一池子里的占比（0–100），供抽屉展示。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_percent_used: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expire_at: Option<String>,
    pub checked_at: String,
}

#[derive(Debug, Clone)]
pub struct KimiDesktopFound {
    pub account_ref: String,
    pub label: String,
    pub user_id: Option<String>,
    pub device_id: Option<String>,
    pub work_token: String,
    pub web_token: Option<String>,
    pub web_refresh: Option<String>,
}

pub fn strip_route_prefix(model: &str) -> &str {
    let m = model.trim();
    for p in ROUTE_PREFIXES {
        if m.len() >= p.len() && m.as_bytes()[..p.len()].eq_ignore_ascii_case(p.as_bytes()) {
            return m[p.len()..].trim();
        }
    }
    m
}

pub fn owns_model(base_model: &str) -> bool {
    let clean = strip_route_prefix(base_model);
    let bare = clean.strip_suffix("-fast").unwrap_or(clean);
    STATIC_MODELS
        .iter()
        .any(|m| m.eq_ignore_ascii_case(clean) || m.eq_ignore_ascii_case(bare))
        || bare.to_ascii_lowercase().starts_with("k3")
        || bare.to_ascii_lowercase().starts_with("k2d")
        || bare.eq_ignore_ascii_case("kimi-for-coding")
}

/// 拆分 `<id>-fast` 后缀，返回发给上游的模型名与是否附加 `X-Kimi-Model-Speed: fast`。
pub fn resolve_model_and_speed(raw_model: &str) -> (String, bool) {
    let clean = strip_route_prefix(raw_model);
    let lower = clean.to_ascii_lowercase();
    if let Some(idx) = lower.strip_suffix("-fast").map(|s| s.len()) {
        let base = clean[..idx].trim();
        if !base.is_empty() {
            return (base.to_string(), true);
        }
    }
    (clean.to_string(), false)
}

pub fn account_ref_for_user(user_id: &str) -> String {
    let mut h = Sha256::new();
    h.update(b"kimi-work-account\0");
    h.update(user_id.trim().as_bytes());
    hex_encode(&h.finalize())
}

pub fn account_ref_for_token(token: &str) -> String {
    let mut h = Sha256::new();
    h.update(b"kimi-work-token\0");
    h.update(token.trim().as_bytes());
    hex_encode(&h.finalize())
}

pub fn label_for_ref(account_ref: &str) -> String {
    let short: String = account_ref.chars().take(6).collect();
    format!("Kimi Work · {short}")
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

pub fn desktop_platform_tag() -> &'static str {
    if cfg!(target_os = "macos") {
        "mac"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "web"
    }
}

pub fn desktop_user_agent() -> &'static str {
    if cfg!(target_os = "macos") {
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) kimi-desktop/3.2.17 Chrome/150.0.7871.250 Electron/43.7.3 Safari/537.36"
    } else if cfg!(target_os = "windows") {
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) kimi-desktop/3.2.17 Chrome/150.0.7871.250 Electron/43.7.3 Safari/537.36"
    } else {
        "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) kimi-desktop/3.2.17 Chrome/150.0.7871.250 Electron/43.7.3 Safari/537.36"
    }
}

pub fn work_headers(device_id: Option<&str>, speed_fast: bool) -> Vec<(String, String)> {
    let os_tag = if cfg!(target_os = "macos") {
        format!("macOS {}", std::env::consts::ARCH)
    } else if cfg!(target_os = "windows") {
        format!("Windows {}", std::env::consts::ARCH)
    } else {
        format!("Linux {}", std::env::consts::ARCH)
    };
    let mut out = vec![
        ("User-Agent".into(), format!("kimi-code-cli/{CLI_VERSION}")),
        ("X-Msh-Platform".into(), "kimi-code-cli".into()),
        ("X-Msh-Version".into(), CLI_VERSION.into()),
        ("X-Msh-Daimon-Version".into(), DAIMON_VERSION.into()),
        ("X-Msh-Device-Model".into(), ascii_clean(&os_tag)),
        ("X-Msh-Device-Name".into(), "nexus-desktop".into()),
        ("X-Msh-Os-Version".into(), "1.0".into()),
    ];
    if let Some(dev) = device_id.map(str::trim).filter(|d| is_valid_device_id(d)) {
        out.push(("X-Msh-Device-Id".into(), dev.to_string()));
    }
    if speed_fast {
        out.push(("X-Kimi-Model-Speed".into(), "fast".into()));
    }
    out
}

pub fn is_valid_device_id(raw: &str) -> bool {
    !raw.is_empty() && raw.len() <= 128 && raw.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

fn ascii_clean(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_graphic() || *c == ' ')
        .collect::<String>()
        .trim()
        .to_string()
}

pub fn default_kimi_user_data_dir() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME").map(PathBuf::from)?;
        Some(home.join("Library/Application Support/kimi-desktop"))
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(appdata) = std::env::var_os("APPDATA").filter(|s| !s.is_empty()) {
            return Some(PathBuf::from(appdata).join("kimi-desktop"));
        }
        let profile = std::env::var_os("USERPROFILE").map(PathBuf::from)?;
        Some(profile.join("AppData").join("Roaming").join("kimi-desktop"))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|s| !s.is_empty()) {
            return Some(PathBuf::from(xdg).join("kimi-desktop"));
        }
        let home = std::env::var_os("HOME").map(PathBuf::from)?;
        Some(home.join(".config/kimi-desktop"))
    }
}

pub fn resolve_share_dir(user_data: &Path) -> PathBuf {
    let pointer = user_data.join("daimon-storage.json");
    if let Ok(raw) = std::fs::read_to_string(&pointer) {
        let stripped = raw.trim_start_matches('\u{FEFF}');
        if stripped.len() <= 64 * 1024 {
            if let Ok(v) = serde_json::from_str::<Value>(stripped) {
                if let Some(dir) = v.get("shareDir").and_then(Value::as_str) {
                    let p = PathBuf::from(dir.trim());
                    if p.is_absolute() {
                        return p;
                    }
                }
            }
        }
    }
    user_data.join("daimon-share")
}

/// 扫描本机 Kimi 桌面端的登录凭证。原文件只读不动。
pub fn scan_kimi_desktop(user_data_override: Option<&Path>) -> Result<Vec<KimiDesktopFound>> {
    let user_data = match user_data_override {
        Some(p) => p.to_path_buf(),
        None => default_kimi_user_data_dir()
            .ok_or_else(|| AppError::new(ErrorCode::NotLoggedIn, "无法定位本机用户目录"))?,
    };
    let share_dir = resolve_share_dir(&user_data);
    let config_path = share_dir.join("daimon").join("config.json");
    if !config_path.is_file() {
        return Err(AppError::new(
            ErrorCode::NotLoggedIn,
            format!(
                "没找到本机 Kimi 桌面端登录文件（{}）。请先打开 Kimi 桌面端并登录 Work 会员。",
                config_path.display()
            ),
        ));
    }
    let raw = std::fs::read_to_string(&config_path)
        .map_err(|e| AppError::new(ErrorCode::Io, format!("读取 Kimi 桌面端配置失败：{e}")))?;
    let stripped = raw.trim_start_matches('\u{FEFF}');
    let cfg: Value = serde_json::from_str(stripped)
        .map_err(|e| AppError::invalid(format!("Kimi 桌面端配置格式异常：{e}")))?;

    let device_id = std::fs::read_to_string(
        share_dir
            .join("daimon")
            .join("runtime")
            .join("kimi-code")
            .join("home")
            .join("device_id"),
    )
    .ok()
    .map(|s| s.trim().to_string())
    .filter(|s| is_valid_device_id(s));

    let mut found_by_ref: HashMap<String, KimiDesktopFound> = HashMap::new();

    // 1. 当前活跃的 credentials
    if let Some(creds) = cfg.get("credentials") {
        let base_url = creds
            .pointer("/kimiCode/baseUrl")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .trim_end_matches('/');
        let api_key = creds
            .pointer("/kimiCode/apiKey")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if base_url.eq_ignore_ascii_case(WORK_BASE_URL) && !api_key.is_empty() {
            let web_token = creds
                .pointer("/kimiWeb/accessToken")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let web_refresh = creds
                .pointer("/kimiWeb/refreshToken")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let user_id = creds
                .pointer("/kimiWeb/userId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| web_token.as_deref().and_then(jwt_sub));
            let account_ref = match &user_id {
                Some(uid) => account_ref_for_user(uid),
                None => account_ref_for_token(api_key),
            };
            let label = label_for_ref(&account_ref);
            found_by_ref.insert(
                account_ref.clone(),
                KimiDesktopFound {
                    account_ref,
                    label,
                    user_id,
                    device_id: device_id.clone(),
                    work_token: api_key.to_string(),
                    web_token,
                    web_refresh,
                },
            );
        }
    }

    // 2. 多账号密钥池 kimi-code-key.json
    let pool_path = share_dir.join("daimon").join("kimi-code-key.json");
    if let Ok(pool_raw) = std::fs::read_to_string(&pool_path) {
        let pool_stripped = pool_raw.trim_start_matches('\u{FEFF}');
        if pool_stripped.len() <= 1024 * 1024 {
            if let Ok(pool) = serde_json::from_str::<Value>(pool_stripped) {
                if let Some(keys) = pool.get("keys").and_then(Value::as_array) {
                    for entry in keys {
                        let uid = entry
                            .get("userId")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        let key = entry
                            .get("apiKey")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        if let (Some(uid), Some(key)) = (uid, key) {
                            let account_ref = account_ref_for_user(uid);
                            found_by_ref.entry(account_ref.clone()).or_insert_with(|| {
                                KimiDesktopFound {
                                    label: label_for_ref(&account_ref),
                                    account_ref,
                                    user_id: Some(uid.to_string()),
                                    device_id: device_id.clone(),
                                    work_token: key.to_string(),
                                    web_token: None,
                                    web_refresh: None,
                                }
                            });
                        }
                    }
                }
            }
        }
    }

    let mut out: Vec<KimiDesktopFound> = found_by_ref.into_values().collect();
    out.sort_by(|a, b| a.label.cmp(&b.label));
    if out.is_empty() {
        return Err(AppError::new(
            ErrorCode::NotLoggedIn,
            "本机 Kimi 桌面端尚未登录 Work 会员，请先在桌面端开启 Work 后再试。",
        ));
    }
    Ok(out)
}

pub fn jwt_exp_ms(token: &str) -> Option<i64> {
    let payload = jwt_payload(token)?;
    payload.get("exp").and_then(Value::as_i64).map(|s| s * 1000)
}

pub fn jwt_sub(token: &str) -> Option<String> {
    let payload = jwt_payload(token)?;
    payload
        .get("sub")
        .or_else(|| payload.get("user_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn jwt_payload(token: &str) -> Option<Value> {
    let mut parts = token.trim().split('.');
    let _ = parts.next()?;
    let body = parts.next()?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(body)
        .or_else(|_| base64::engine::general_purpose::STANDARD.decode(body))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn parse_subscription_stats(v: &Value) -> KimiWorkUsage {
    let bal = v
        .get("subscriptionBalance")
        .or_else(|| v.get("subscription_balance"))
        .unwrap_or(v);
    let ratio = bal
        .get("amountUsedRatio")
        .or_else(|| bal.get("amount_used_ratio"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let code_ratio = bal
        .get("kimiCodeUsedRatio")
        .or_else(|| bal.get("kimi_code_used_ratio"))
        .and_then(Value::as_f64);
    let expire_at = bal
        .get("expireTime")
        .or_else(|| bal.get("expire_time"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    KimiWorkUsage {
        percent_used: (ratio * 100.0).clamp(0.0, 100.0),
        code_percent_used: code_ratio.map(|r| (r * 100.0).clamp(0.0, 100.0)),
        expire_at,
        checked_at: now_iso(),
    }
}

/// 判断 403 是否属于会员月度额度用完（需改判为 429 Quota 触发通道换号）。
pub fn is_spent_quota_403(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    lower.contains("resource_exhausted")
        || lower.contains("usage limit")
        || lower.contains("billing cycle")
        || lower.contains("insufficient balance")
        || lower.contains("quota")
}

/// 清洗 OpenAI `tools[].function.parameters`，满足 Moonshot Flavored JSON Schema 校验：
/// 1. 节点同时有 `$ref` 与 `type`：若目标无嵌套 `$ref` 则内联展开，否则去掉父节点 `type`；
/// 2. 节点同时有 `anyOf` 与 `type`：去掉父节点 `type`；
/// 3. 含 `enum` 或 `const` 但缺 `type`：按字面量补齐 `type`；
/// 4. `$defs` / `definitions` 里缺少 `type`/`anyOf`/`$ref` 的节点按 `properties` / `items` 补齐 `type`。
pub fn sanitize_moonshot_tool_schema(schema: &mut Value) {
    let mut defs = HashMap::new();
    for key in ["$defs", "definitions"] {
        if let Some(obj) = schema.get_mut(key).and_then(Value::as_object_mut) {
            for (name, def_val) in obj.iter_mut() {
                infer_missing_container_type(def_val);
                defs.insert(format!("#/{key}/{name}"), def_val.clone());
            }
        }
    }
    rewrite_schema_node(schema, &defs, 0);
}

fn infer_missing_container_type(node: &mut Value) {
    let Some(obj) = node.as_object_mut() else {
        return;
    };
    if obj.contains_key("type") || obj.contains_key("anyOf") || obj.contains_key("$ref") {
        return;
    }
    if obj.contains_key("properties") || obj.contains_key("additionalProperties") {
        obj.insert("type".into(), json!("object"));
    } else if obj.contains_key("items") {
        obj.insert("type".into(), json!("array"));
    }
}

fn contains_nested_ref(v: &Value) -> bool {
    match v {
        Value::Object(m) => m.contains_key("$ref") || m.values().any(contains_nested_ref),
        Value::Array(arr) => arr.iter().any(contains_nested_ref),
        _ => false,
    }
}

fn rewrite_schema_node(node: &mut Value, defs: &HashMap<String, Value>, depth: usize) {
    if depth > 24 {
        return;
    }
    match node {
        Value::Object(obj) => {
            if let Some(ref_str) = obj.get("$ref").and_then(Value::as_str).map(str::to_string) {
                if obj.contains_key("type") {
                    if let Some(target) = defs.get(&ref_str).and_then(Value::as_object) {
                        if !contains_nested_ref(&Value::Object(target.clone())) {
                            let mut merged: Map<String, Value> = target.clone();
                            obj.remove("$ref");
                            for (k, v) in obj.clone() {
                                if k != "type" || !merged.contains_key("type") {
                                    merged.insert(k, v);
                                }
                            }
                            *obj = merged;
                        } else {
                            obj.remove("type");
                        }
                    } else {
                        obj.remove("type");
                    }
                }
            }

            if obj.contains_key("anyOf") && obj.contains_key("type") {
                obj.remove("type");
            }

            if !obj.contains_key("type") && !obj.contains_key("anyOf") && !obj.contains_key("$ref")
            {
                if let Some(en) = obj.get("enum").and_then(Value::as_array) {
                    if let Some(inferred) = infer_enum_type(en) {
                        obj.insert("type".into(), inferred);
                    }
                } else if let Some(cn) = obj.get("const") {
                    if let Some(inferred) = scalar_json_type(cn) {
                        obj.insert("type".into(), json!(inferred));
                    }
                }
            }

            for v in obj.values_mut() {
                rewrite_schema_node(v, defs, depth + 1);
            }
        }
        Value::Array(arr) => {
            for v in arr.iter_mut() {
                rewrite_schema_node(v, defs, depth + 1);
            }
        }
        _ => {}
    }
}

fn scalar_json_type(v: &Value) -> Option<&'static str> {
    match v {
        Value::String(_) => Some("string"),
        Value::Bool(_) => Some("boolean"),
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                Some("integer")
            } else {
                Some("number")
            }
        }
        Value::Null => Some("null"),
        Value::Array(_) => Some("array"),
        Value::Object(_) => Some("object"),
    }
}

fn infer_enum_type(values: &[Value]) -> Option<Value> {
    let mut non_null: Option<&'static str> = None;
    let mut has_null = false;
    for v in values {
        let t = scalar_json_type(v)?;
        if t == "null" {
            has_null = true;
            continue;
        }
        match non_null {
            None => non_null = Some(t),
            Some(prev) if prev == t => {}
            Some("integer") if t == "number" => non_null = Some("number"),
            Some("number") if t == "integer" => {}
            _ => return None,
        }
    }
    match (non_null, has_null) {
        (Some(t), true) => Some(json!([t, "null"])),
        (Some(t), false) => Some(json!(t)),
        (None, true) => Some(json!("null")),
        (None, false) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_daimon_storage_pointer_and_multi_account_pool() {
        let tmp = tempfile::tempdir().unwrap();
        let user_data = tmp.path().join("kimi-desktop");
        let custom_share = tmp.path().join("custom-share");
        std::fs::create_dir_all(custom_share.join("daimon/runtime/kimi-code/home")).unwrap();
        std::fs::create_dir_all(&user_data).unwrap();
        std::fs::write(
            user_data.join("daimon-storage.json"),
            format!(
                "\u{FEFF}{{\"version\":1,\"shareDir\":{}}}",
                serde_json::to_string(&custom_share.display().to_string()).unwrap()
            ),
        )
        .unwrap();
        std::fs::write(
            custom_share.join("daimon/runtime/kimi-code/home/device_id"),
            "dev-abc-123\n",
        )
        .unwrap();
        std::fs::write(
            custom_share.join("daimon/config.json"),
            json!({
                "credentials": {
                    "kimiCode": {
                        "apiKey": "sk-work-1",
                        "baseUrl": "https://agent-gw.kimi.com/coding/v1/"
                    },
                    "kimiWeb": {
                        "accessToken": "eyJhbGciOiJub25lIn0.eyJzdWIiOiJ1MSIsImV4cCI6MTk5OTk5OTk5OX0.sig",
                        "refreshToken": "ref-1",
                        "userId": "u1"
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            custom_share.join("daimon/kimi-code-key.json"),
            json!({
                "v": 2,
                "keys": [
                    { "userId": "u1", "apiKey": "sk-work-1" },
                    { "userId": "u2", "apiKey": "sk-work-2" }
                ]
            })
            .to_string(),
        )
        .unwrap();

        let list = scan_kimi_desktop(Some(&user_data)).unwrap();
        assert_eq!(list.len(), 2);
        let u1 = list
            .iter()
            .find(|a| a.user_id.as_deref() == Some("u1"))
            .unwrap();
        assert_eq!(u1.work_token, "sk-work-1");
        assert_eq!(u1.web_refresh.as_deref(), Some("ref-1"));
        assert_eq!(u1.device_id.as_deref(), Some("dev-abc-123"));
        let u2 = list
            .iter()
            .find(|a| a.user_id.as_deref() == Some("u2"))
            .unwrap();
        assert_eq!(u2.work_token, "sk-work-2");
    }

    #[test]
    fn sanitizes_moonshot_tool_schema_for_anyof_enum_and_ref() {
        let mut schema = json!({
            "type": "object",
            "$defs": {
                "Sub": {
                    "properties": { "path": { "type": "string" } }
                }
            },
            "properties": {
                "mode": {
                    "enum": ["fast", "deep", null]
                },
                "choice": {
                    "type": "string",
                    "anyOf": [{ "type": "string" }, { "type": "null" }]
                },
                "sub": {
                    "type": "object",
                    "$ref": "#/$defs/Sub"
                }
            }
        });
        sanitize_moonshot_tool_schema(&mut schema);
        assert_eq!(
            schema["properties"]["mode"]["type"],
            json!(["string", "null"])
        );
        assert!(schema["properties"]["choice"].get("type").is_none());
        assert!(schema["properties"]["sub"].get("$ref").is_none());
        assert_eq!(schema["properties"]["sub"]["type"], json!("object"));
    }

    #[test]
    fn detects_spent_quota_403_and_fast_model_suffix() {
        assert!(is_spent_quota_403(
            r#"{"error":{"message":"You've reached your usage limit for this billing cycle."}}"#
        ));
        assert!(!is_spent_quota_403(
            r#"{"error":{"message":"Forbidden IP"}}"#
        ));
        assert_eq!(
            resolve_model_and_speed("kimi-work/k3d1-agent-fast"),
            ("k3d1-agent".to_string(), true)
        );
        assert_eq!(
            resolve_model_and_speed("kimi/k3-agent"),
            ("k3-agent".to_string(), false)
        );
    }
}
