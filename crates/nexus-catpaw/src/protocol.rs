//! 美团妙手 CatPaw 协议常量、双域鉴权头、三步会话请求体与余额解析。

use nexus_core::{now_iso, AppError, ErrorCode, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

pub const ROUTE_PREFIXES: &[&str] = &["catpaw/"];
pub const AGENT_BASE_URL: &str = "https://ai.catpaw.meituan.com";
pub const PASSPORT_BASE_URL: &str = "https://catx.nocode.cn";

pub const STATIC_MODELS: &[(&str, i64)] = &[
    ("longcat-2.0", 77),
    ("glm-5.3-flashx", 98),
    ("glm-5.3-flash", 91),
    ("glm-5.3", 89),
    ("deepseek-v4-flash", 63),
    ("deepseek-v4-pro", 64),
    ("minimax-m3", 70),
    ("kimi-k3", 83),
    ("auto", 0),
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatpawModelEntry {
    pub slug: String,
    pub model_type: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatpawUsage {
    pub available_credits: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_refresh_ms: Option<i64>,
    pub checked_at: String,
}

#[derive(Debug, Clone)]
pub struct CatpawLocalFound {
    pub access_token: String,
    pub uid: Option<String>,
    pub display_name: Option<String>,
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
    STATIC_MODELS
        .iter()
        .any(|(slug, _)| slug.eq_ignore_ascii_case(clean))
        || clean.to_ascii_lowercase().starts_with("longcat")
}

pub fn model_type_for_slug(raw_model: &str, custom: &[CatpawModelEntry]) -> i64 {
    let clean = strip_route_prefix(raw_model);
    if let Some(hit) = custom.iter().find(|e| e.slug.eq_ignore_ascii_case(clean)) {
        return hit.model_type;
    }
    if let Some((_, mt)) = STATIC_MODELS
        .iter()
        .find(|(slug, _)| slug.eq_ignore_ascii_case(clean))
    {
        return *mt;
    }
    77 // 默认回退 longcat-2.0
}

/// 生成 `ai.catpaw.meituan.com` 网关通用请求头（注意：使用 `Cookie: X-Passport-Token=<token>`，
/// 与 `catx.nocode.cn` 的 `X-Auth-Token` 严格区分）。
pub fn catpaw_gateway_headers(
    token: &str,
    span_id: Option<&str>,
    span_name: Option<&str>,
    sse: bool,
) -> Vec<(&'static str, String)> {
    let trace_id = uuid::Uuid::new_v4().simple().to_string();
    let req_id = uuid::Uuid::new_v4().to_string();
    let mut out = vec![
        ("Content-Type", "application/json".into()),
        ("Cookie", format!("X-Passport-Token={}", token.trim())),
        ("User-Agent", "axios/1.19.0".into()),
        ("m-appkey", "com.sankuai.mcopilot.cli".into()),
        ("m-debug", "true".into()),
        ("m-traceid", trace_id.clone()),
        ("x-trace-id", trace_id),
        ("x-request-id", req_id),
        ("x-agent-version", "1.2.0-beta.6".into()),
    ];
    if let Some(sid) = span_id {
        out.push(("m-spanid", sid.to_string()));
    }
    if let Some(sname) = span_name {
        out.push(("m-spanname", sname.to_string()));
    }
    if sse {
        out.push(("Accept", "text/event-stream".into()));
        out.push(("enableheartbeat", "true".into()));
    }
    out
}

pub fn build_round_body(conv_id: &str, msg_id: &str, prompt: &str, model_type: i64) -> Value {
    json!({
        "conversationId": conv_id,
        "message": {
            "type": "user",
            "messageId": msg_id,
            "content": [{ "type": "text", "text": prompt }],
            "finished": true,
        },
        "modelType": model_type,
        "source": "CatX",
        "mode": "CATX_APP",
        "permissionMode": "unsafeBypassPermissions",
        "toolVersion": "2.0.2",
        "repositories": [],
    })
}

pub fn build_event_body(conv_id: &str) -> Value {
    json!({
        "conversationId": conv_id,
        "eventType": "conversation",
        "data": { "status": "running" },
    })
}

pub fn build_turn_body(
    conv_id: &str,
    turn_id: &str,
    msg_id: &str,
    prompt: &str,
    model_type: i64,
) -> Value {
    json!({
        "conversationId": conv_id,
        "turnRequestId": turn_id,
        "message": {
            "type": "user",
            "messageId": msg_id,
            "content": [{ "type": "text", "text": prompt }],
            "finished": true,
        },
        "modelType": model_type,
        "source": "CatX",
        "mode": "CATX_APP",
        "permissionMode": "unsafeBypassPermissions",
        "toolConfigs": [],
        "toolVersion": "2.0.2",
    })
}

/// 检测妙手余额耗尽时的 HTTP 200 软拦截帧：
/// `message.model == null && message.modelDisplayName == null` 且首段文本以 `"当前余额不足以完成本次操作"` 开头。
pub fn is_credit_gate_exhausted(has_model_tag: bool, first_text: &str) -> bool {
    !has_model_tag
        && first_text
            .trim_start()
            .starts_with("当前余额不足以完成本次操作")
}

pub fn default_catpaw_auth_path() -> Option<PathBuf> {
    if let Some(ov) = std::env::var_os("CATPAW_AUTH_PATH").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(ov));
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)?;
    Some(home.join(".meituan-catpaw").join("auth.json"))
}

pub fn scan_local_catpaw(path_override: Option<&Path>) -> Result<CatpawLocalFound> {
    let path = match path_override {
        Some(p) => p.to_path_buf(),
        None => default_catpaw_auth_path()
            .ok_or_else(|| AppError::new(ErrorCode::NotLoggedIn, "无法定位本机用户目录"))?,
    };
    if !path.is_file() {
        return Err(AppError::new(
            ErrorCode::NotLoggedIn,
            format!(
                "没找到本机妙手桌面端登录文件（{}）。请先打开妙手桌面端并登录，或改用网页登录。",
                path.display()
            ),
        ));
    }
    let raw = std::fs::read_to_string(&path)
        .map_err(|e| AppError::new(ErrorCode::Io, format!("读取妙手登录文件失败：{e}")))?;
    let v: Value = serde_json::from_str(raw.trim_start_matches('\u{FEFF}'))
        .map_err(|e| AppError::invalid(format!("妙手登录文件格式无效：{e}")))?;

    let access_token = v
        .pointer("/auth/accessToken")
        .or_else(|| v.pointer("/auth/access_token"))
        .or_else(|| v.get("accessToken"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::new(ErrorCode::NotLoggedIn, "妙手登录文件里缺少有效令牌"))?
        .to_string();
    let uid = v
        .pointer("/account/uid")
        .and_then(|x| {
            x.as_str()
                .map(str::to_string)
                .or_else(|| x.as_i64().map(|n| n.to_string()))
        })
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let display_name = v
        .pointer("/account/name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    Ok(CatpawLocalFound {
        access_token,
        uid,
        display_name,
    })
}

fn parse_f64(v: Option<&Value>) -> Option<f64> {
    let val = v?;
    val.as_f64()
        .or_else(|| val.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
}

pub fn parse_balance_response(v: &Value) -> Option<CatpawUsage> {
    let data = v.get("data").unwrap_or(v);
    let credits = parse_f64(data.get("availableCredits"))
        .or_else(|| parse_f64(data.get("credit")))
        .or_else(|| parse_f64(data.get("balance")))
        .or_else(|| parse_f64(data.get("available")))?;
    let plan_name = data
        .pointer("/userPlan/planName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let next_refresh_ms = parse_f64(data.pointer("/userPlan/nextRefreshTime")).map(|n| n as i64);
    Some(CatpawUsage {
        available_credits: credits,
        plan_name,
        next_refresh_ms,
        checked_at: now_iso(),
    })
}

pub fn parse_model_types_response(v: &Value) -> Vec<CatpawModelEntry> {
    let Some(arr) = v.get("data").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        let Some(mt) = item.get("modelTypeId").and_then(Value::as_i64) else {
            continue;
        };
        if mt < 0 {
            continue;
        }
        let prov = item.get("provider").and_then(Value::as_str).unwrap_or("");
        if prov.eq_ignore_ascii_case("USER_CUSTOM") {
            continue;
        }
        let Some(raw_name) = item
            .get("modelTypeName")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let slug = raw_name.to_ascii_lowercase().replace(' ', "-");
        if !out.iter().any(|e: &CatpawModelEntry| e.slug == slug) {
            out.push(CatpawModelEntry {
                slug,
                model_type: mt,
                display_name: Some(raw_name.to_string()),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_local_catpaw_auth_and_parses_balance_and_credit_gate() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("auth.json");
        std::fs::write(
            &p,
            r#"{"auth":{"accessToken":"cp-tok-1"},"account":{"uid":"42","name":"张三"}}"#,
        )
        .unwrap();
        let found = scan_local_catpaw(Some(&p)).unwrap();
        assert_eq!(found.access_token, "cp-tok-1");
        assert_eq!(found.uid.as_deref(), Some("42"));
        assert_eq!(found.display_name.as_deref(), Some("张三"));

        let bal = json!({
            "code": 0,
            "data": {
                "availableCredits": "1134.67",
                "userPlan": { "planName": "体验版", "nextRefreshTime": "1796054400000" }
            }
        });
        let usage = parse_balance_response(&bal).unwrap();
        assert!((usage.available_credits - 1134.67).abs() < 0.01);
        assert_eq!(usage.plan_name.as_deref(), Some("体验版"));
        assert_eq!(usage.next_refresh_ms, Some(1_796_054_400_000));

        assert!(is_credit_gate_exhausted(
            false,
            "当前余额不足以完成本次操作，请前往充值"
        ));
        assert!(!is_credit_gate_exhausted(
            true,
            "当前余额不足以完成本次操作"
        ));
    }
}
