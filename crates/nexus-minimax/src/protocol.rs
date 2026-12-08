//! MiniMax Code 站点矩阵、设备码 PKCE、同域名重定向防护、签名与额度解析。

use md5::{Digest as Md5Digest, Md5};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const ROUTE_PREFIXES: &[&str] = &["minimax-code/", "minimax/"];
pub const CLIENT_ID: &str = "mcode-public";
pub const OAUTH_SCOPE: &str = "agent.default";
pub const OAUTH_AUDIENCE: &str = "agent-backend";
pub const SIGN_SECRET: &str = "I*7Cf%WZ#S&%1RlZJ&C2";

pub const STATIC_MODELS: &[&str] = &[
    "MiniMax-M3",
    "MiniMax-M3.1-Flash",
    "MiniMax-M3.1-Flash-Preview",
    "MiniMax-M2.7",
    "MiniMax-M2.7-highspeed",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MinimaxRegion {
    Cn,
    Global,
}

impl MinimaxRegion {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cn => "cn",
            Self::Global => "global",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "global" | "en" | "io" | "minimax-code-global" => Self::Global,
            _ => Self::Cn,
        }
    }

    pub fn display_label(self) -> &'static str {
        match self {
            Self::Cn => "国内站",
            Self::Global => "国际站",
        }
    }

    pub fn region_param(self) -> &'static str {
        match self {
            Self::Cn => "cn",
            Self::Global => "en",
        }
    }

    pub fn lang_param(self) -> &'static str {
        match self {
            Self::Cn => "zh",
            Self::Global => "en",
        }
    }

    pub fn account_base(self) -> &'static str {
        match self {
            Self::Cn => "https://account.minimax.cn",
            Self::Global => "https://account.minimax.io",
        }
    }

    pub fn llm_base(self) -> &'static str {
        match self {
            Self::Cn => "https://agent.minimax.cn",
            Self::Global => "https://agent.minimax.io",
        }
    }

    /// 供 `wire::Target` 使用的 Anthropic Messages 精确基地址（以 `#` 结尾，拼 `/messages`）。
    pub fn anthropic_wire_base(self) -> String {
        format!("{}/mavis/api/v1/llm/v1#", self.llm_base())
    }

    pub fn agent_bases(self) -> &'static [&'static str] {
        match self {
            Self::Cn => &["https://agent.minimaxi.com", "https://agent.minimax.cn"],
            Self::Global => &["https://agent.minimax.io"],
        }
    }

    pub fn platform_base(self) -> &'static str {
        match self {
            Self::Cn => "https://www.minimaxi.com",
            Self::Global => "https://platform.minimax.io",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MinimaxQuotaWindow {
    pub id: String,
    pub label: String,
    pub used_percent: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_at_ms: Option<i64>,
    #[serde(default)]
    pub unlimited: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MinimaxUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_title: Option<String>,
    #[serde(default)]
    pub has_token_plan: bool,
    #[serde(default)]
    pub windows: Vec<MinimaxQuotaWindow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit_balance: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkin_balance: Option<f64>,
    pub checked_at: String,
}

/// 拦截跨站 307 重定向（内地直连 `agent.minimax.io` 时 Akamai 会 307 到 `agent.minimaxi.com`，
/// 自动跟随会导致跨站 token 报 401 误伤登录态）。同域名最多允许 5 跳。
pub fn same_host_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 5 {
            return attempt.stop();
        }
        let prev_host = attempt
            .previous()
            .last()
            .and_then(|u| u.host_str())
            .unwrap_or("");
        let next_host = attempt.url().host_str().unwrap_or("");
        if !prev_host.is_empty() && !prev_host.eq_ignore_ascii_case(next_host) {
            attempt.stop()
        } else {
            attempt.follow()
        }
    })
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
    STATIC_MODELS.iter().any(|m| m.eq_ignore_ascii_case(clean))
        || clean.to_ascii_lowercase().starts_with("minimax-")
}

/// MiniMax Anthropic Messages 必带请求头（含 `accept-encoding: identity` 防止整包 gzip 阻塞流式）。
pub fn minimax_chat_headers(session_id: &str) -> Vec<(String, String)> {
    vec![
        ("x-api-key".into(), "sk-xxx".into()),
        ("anthropic-version".into(), "2023-06-01".into()),
        ("User-Agent".into(), "MiniMaxAgent".into()),
        ("X-Mavis-Agent-Id".into(), "main".into()),
        ("X-Mavis-Timezone-Offset".into(), "28800".into()),
        ("X-Mavis-Session-Id".into(), session_id.to_string()),
        ("accept-encoding".into(), "identity".into()),
    ]
}

pub fn mcode_query_string(
    region: MinimaxRegion,
    user_id: &str,
    now_ms: i64,
    checkin_mode: bool,
) -> String {
    let lang = region.lang_param();
    let os_name = if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "windows") {
        "win32"
    } else {
        "linux"
    };
    let uid = if user_id.trim().is_empty() {
        "0"
    } else {
        user_id.trim()
    };
    if checkin_mode {
        format!(
            "device_platform=web&is_desktop=1&desktop_version=0.6.12&biz_id=3&app_id=3001&version_code=22201&unix={now_ms}&timezone_offset=28800&sys_language={lang}&lang={lang}&device_id=0&os_name={os_name}&browser_name=mcode&user_id={uid}&client=mcode"
        )
    } else {
        format!(
            "device_platform=mcode&biz_id=3&app_id=3001&version_code=22201&unix={now_ms}&timezone_offset=28800&sys_language={lang}&lang={lang}&device_id=0&os_name={os_name}&browser_name=mcode&user_id={uid}&client=mcode"
        )
    }
}

/// 计算 `mcode` 账户与积分接口的 `x-timestamp` / `x-signature` / `yy` 签名头。
pub fn mcode_sign_headers(
    path_and_query: &str,
    json_body: Option<&str>,
    now_ms: i64,
) -> Vec<(&'static str, String)> {
    let ts = now_ms / 1000;
    let sig_input = match json_body {
        Some(body) => format!("{ts}{SIGN_SECRET}{body}"),
        None => format!("{ts}{SIGN_SECRET}"),
    };
    let x_sig = md5_hex(&sig_input);
    let encoded_at = encode_uri_component(path_and_query);
    let body_part = json_body.unwrap_or("{}");
    let now_md5 = md5_hex(&now_ms.to_string());
    let yy = md5_hex(&format!("{encoded_at}_{body_part}{now_md5}ooui"));
    vec![
        ("x-timestamp", ts.to_string()),
        ("x-signature", x_sig),
        ("yy", yy),
    ]
}

fn md5_hex(s: &str) -> String {
    let mut h = Md5::new();
    h.update(s.as_bytes());
    let digest = h.finalize();
    let mut out = String::with_capacity(32);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// 等同于 JS `encodeURIComponent`：保留 `A-Za-z0-9 - _ . ! ~ * ' ( )`，其余按 UTF-8 `%XX` 大写编码。
pub fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            )
        {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn parse_percent_field(
    v: Option<&Value>,
    remaining_opt: Option<&Value>,
    status: i64,
) -> Option<f64> {
    if status == 2 {
        return Some(100.0);
    }
    if let Some(val) = v {
        if let Some(n) = val.as_f64() {
            return Some(n.clamp(0.0, 100.0));
        }
        if let Some(s) = val.as_str() {
            let clean = s.trim().trim_end_matches('%').trim();
            if let Ok(n) = clean.parse::<f64>() {
                return Some(n.clamp(0.0, 100.0));
            }
        }
    }
    if let Some(rem) = remaining_opt.and_then(Value::as_f64) {
        return Some((100.0 - rem).clamp(0.0, 100.0));
    }
    None
}

pub fn parse_remains_windows(v: &Value) -> Vec<MinimaxQuotaWindow> {
    let Some(arr) = v.get("model_remains").and_then(Value::as_array) else {
        return Vec::new();
    };
    let target = arr
        .iter()
        .find(|item| {
            item.get("model_name")
                .and_then(Value::as_str)
                .is_some_and(|n| n.eq_ignore_ascii_case("general"))
        })
        .or_else(|| arr.first());
    let Some(item) = target else {
        return Vec::new();
    };

    let mut windows = Vec::new();
    let st_5h = item
        .get("current_interval_status")
        .and_then(Value::as_i64)
        .unwrap_or(1);
    if let Some(pct) = parse_percent_field(
        item.get("current_interval_used_percent"),
        item.get("current_interval_remaining_percent"),
        st_5h,
    ) {
        windows.push(MinimaxQuotaWindow {
            id: "five_hour".into(),
            label: "5 小时".into(),
            used_percent: pct,
            reset_at_ms: item.get("end_time").and_then(Value::as_i64),
            unlimited: st_5h == 3,
        });
    }

    let st_7d = item
        .get("current_weekly_status")
        .and_then(Value::as_i64)
        .unwrap_or(1);
    if let Some(pct) = parse_percent_field(
        item.get("current_weekly_used_percent"),
        item.get("current_weekly_remaining_percent"),
        st_7d,
    ) {
        windows.push(MinimaxQuotaWindow {
            id: "weekly".into(),
            label: "7 天".into(),
            used_percent: pct,
            reset_at_ms: item.get("weekly_end_time").and_then(Value::as_i64),
            unlimited: st_7d == 3,
        });
    }

    windows
}

pub fn is_quota_error(status: u16, body: &str) -> bool {
    if !matches!(status, 402 | 403 | 429) {
        return false;
    }
    let lower = body.to_ascii_lowercase();
    lower.contains("insufficient")
        || lower.contains("balance")
        || lower.contains("credit")
        || lower.contains("quota")
        || lower.contains("exhaust")
        || lower.contains("limit")
        || body.contains("余额")
        || body.contains("积分")
        || body.contains("额度")
        || body.contains("不足")
        || body.contains("用完")
        || body.contains("上限")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn signs_mcode_headers_deterministically() {
        let headers = mcode_sign_headers(
            "/v1/api/user/info?unix=1700000000000",
            None,
            1_700_000_000_000,
        );
        assert_eq!(headers.len(), 3);
        assert_eq!(headers[0], ("x-timestamp", "1700000000".to_string()));
        assert_eq!(headers[1].1.len(), 32);
        assert_eq!(headers[2].1.len(), 32);
    }

    #[test]
    fn parses_m_plan_5h_and_7d_windows() {
        let sample = json!({
            "model_remains": [
                {
                    "model_name": "general",
                    "end_time": 1790818000000_i64,
                    "current_interval_status": 1,
                    "current_interval_used_percent": "28%",
                    "weekly_end_time": 1791104800000_i64,
                    "current_weekly_status": 1,
                    "current_weekly_used_percent": "24%"
                }
            ]
        });
        let wins = parse_remains_windows(&sample);
        assert_eq!(wins.len(), 2);
        assert_eq!(wins[0].id, "five_hour");
        assert_eq!(wins[0].used_percent, 28.0);
        assert_eq!(wins[1].id, "weekly");
        assert_eq!(wins[1].used_percent, 24.0);
    }

    #[test]
    fn detects_quota_exhaustion_on_402_and_403() {
        assert!(is_quota_error(402, "当前账户积分不足"));
        assert!(is_quota_error(403, r#"{"message":"insufficient balance"}"#));
        assert!(!is_quota_error(401, "invalid token"));
    }
}
