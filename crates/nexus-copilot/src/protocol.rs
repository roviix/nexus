//! GitHub Copilot 鉴权地址、请求头、静态模型目录与额度解析。

use nexus_core::{AppError, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const CLIENT_ID: &str = "Iv1.b507a08c87ecfe98";
pub const COPILOT_USER_AGENT: &str = "GitHubCopilotChat/0.37.0";
pub const EDITOR_VERSION: &str = "vscode/1.109.0";
pub const EDITOR_PLUGIN_VERSION: &str = "copilot-chat/0.37.0";
pub const COPILOT_INTEGRATION_ID: &str = "vscode-chat";
pub const GITHUB_API_VERSION: &str = "2025-05-01";

pub const ROUTE_PREFIXES: &[&str] = &["copilot/", "github-copilot/"];

pub const STATIC_MODELS: &[&str] = &[
    "claude-sonnet-4.6",
    "claude-opus-4.6",
    "claude-haiku-4.5",
    "claude-sonnet-4.5",
    "gpt-5.4",
    "gpt-5.3-codex",
    "gpt-5.2",
    "gpt-4.1",
    "gpt-4o",
    "o4-mini",
    "gemini-3.1-pro-preview",
    "gemini-3-flash-preview",
    "gemini-2.5-pro",
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CopilotQuotaWindow {
    pub id: String,
    pub label: String,
    pub used: Option<f64>,
    pub limit: Option<f64>,
    pub remaining: Option<f64>,
    pub used_percent: Option<f64>,
    pub unlimited: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overage_permitted: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overage_count: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CopilotUsageSnapshot {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub login: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_at: Option<String>,
    #[serde(default)]
    pub windows: Vec<CopilotQuotaWindow>,
}

pub fn all_static_model_ids() -> Vec<String> {
    STATIC_MODELS.iter().map(|s| (*s).to_string()).collect()
}

pub fn strip_route_prefix(model: &str) -> &str {
    let trimmed = model.trim();
    for prefix in ROUTE_PREFIXES {
        if trimmed.len() >= prefix.len() && trimmed[..prefix.len()].eq_ignore_ascii_case(prefix) {
            return &trimmed[prefix.len()..];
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

pub fn uses_responses_endpoint(model: &str) -> bool {
    let bare = normalize_copilot_model(model).to_ascii_lowercase();
    bare.contains("-codex") || bare.starts_with("codex-")
}

/// 归一化发往 GitHub Copilot 的模型名：
/// - 剥离路由前缀（`copilot/`、`github-copilot/`）；
/// - 兼容 Claude Code 发来的连字符版本号与日期尾巴（如 `claude-sonnet-4-6`、`claude-sonnet-4-5-20250929` → `claude-sonnet-4.6` / `claude-sonnet-4.5`）；
/// - 将 Opus 4.6 的 `[1m]` 映射为 Copilot 认的 `claude-opus-4.6-1m`，其余剥离 `[1m]`。
pub fn normalize_copilot_model(model: &str) -> String {
    let raw = strip_route_prefix(model).trim();
    if raw.is_empty() {
        return "claude-sonnet-4.6".to_string();
    }
    let wants_1m = raw.ends_with("[1m]") || raw.ends_with("[1M]") || raw.ends_with("-1m");
    let mut base = raw
        .strip_suffix("[1m]")
        .or_else(|| raw.strip_suffix("[1M]"))
        .or_else(|| raw.strip_suffix("-1m"))
        .unwrap_or(raw)
        .trim()
        .to_string();
    let lower_init = base.to_ascii_lowercase();
    if lower_init.starts_with("claude-") && base.len() > 9 {
        let split_at = base.len() - 9;
        if base.is_char_boundary(split_at) {
            let tail = &base[split_at..];
            if (tail.starts_with("-2025") || tail.starts_with("-2026"))
                && tail[1..].bytes().all(|b| b.is_ascii_digit())
            {
                base.truncate(split_at);
            }
        }
    }
    let mapped = match base.to_ascii_lowercase().as_str() {
        "claude-sonnet-4-6" => "claude-sonnet-4.6".to_string(),
        "claude-opus-4-6" => "claude-opus-4.6".to_string(),
        "claude-sonnet-4-5" => "claude-sonnet-4.5".to_string(),
        "claude-haiku-4-5" => "claude-haiku-4.5".to_string(),
        "claude-opus-4-5" => "claude-opus-4.5".to_string(),
        "claude-3-7-sonnet" => "claude-3.7-sonnet".to_string(),
        "claude-3-5-sonnet" => "claude-3.5-sonnet".to_string(),
        _ => base,
    };
    if wants_1m && mapped.eq_ignore_ascii_case("claude-opus-4.6") {
        "claude-opus-4.6-1m".to_string()
    } else {
        mapped
    }
}

/// 校验并归一化 GitHub 域名：空值默认为 `github.com`，企业版只接受干净域名（如 `company.ghe.com`）。
pub fn normalize_github_host(raw: Option<&str>) -> Result<String> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok("github.com".to_string());
    };
    let stripped = if let Some(rest) = s.strip_prefix("https://") {
        rest.trim_end_matches('/')
    } else if s.contains("://") {
        return Err(AppError::invalid("GitHub 企业域名只支持 HTTPS 地址。"));
    } else {
        s.trim_end_matches('/')
    };
    if stripped.is_empty()
        || stripped.contains('/')
        || stripped.contains('?')
        || stripped.contains('#')
        || stripped.contains('@')
        || stripped.contains(':')
        || !stripped.contains('.')
    {
        return Err(AppError::invalid(
            "请输入有效的 GitHub 企业域名（例如 company.ghe.com），不要带路径或端口。",
        ));
    }
    if !stripped
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
    {
        return Err(AppError::invalid("GitHub 域名包含非法字符。"));
    }
    Ok(stripped.to_ascii_lowercase())
}

pub fn device_code_url(github_host: &str) -> String {
    if github_host.starts_with("http://") || github_host.starts_with("https://") {
        return format!("{}/login/device/code", github_host.trim_end_matches('/'));
    }
    format!("https://{github_host}/login/device/code")
}

pub fn oauth_token_url(github_host: &str) -> String {
    if github_host.starts_with("http://") || github_host.starts_with("https://") {
        return format!(
            "{}/login/oauth/access_token",
            github_host.trim_end_matches('/')
        );
    }
    format!("https://{github_host}/login/oauth/access_token")
}

pub fn copilot_token_url(github_host: &str) -> String {
    if github_host.starts_with("http://") || github_host.starts_with("https://") {
        return format!(
            "{}/copilot_internal/v2/token",
            github_host.trim_end_matches('/')
        );
    }
    if github_host.eq_ignore_ascii_case("github.com")
        || github_host.to_ascii_lowercase().ends_with(".ghe.com")
    {
        format!("https://api.{github_host}/copilot_internal/v2/token")
    } else {
        format!("https://{github_host}/api/v3/copilot_internal/v2/token")
    }
}

pub fn copilot_user_url(github_host: &str) -> String {
    if github_host.starts_with("http://") || github_host.starts_with("https://") {
        return format!(
            "{}/copilot_internal/user",
            github_host.trim_end_matches('/')
        );
    }
    if github_host.eq_ignore_ascii_case("github.com")
        || github_host.to_ascii_lowercase().ends_with(".ghe.com")
    {
        format!("https://api.{github_host}/copilot_internal/user")
    } else {
        format!("https://{github_host}/api/v3/copilot_internal/user")
    }
}

pub fn default_api_endpoint(github_host: &str) -> String {
    if github_host.starts_with("http://") || github_host.starts_with("https://") {
        return github_host.trim_end_matches('/').to_string();
    }
    if github_host.eq_ignore_ascii_case("github.com") {
        "https://api.githubcopilot.com".to_string()
    } else {
        format!("https://copilot-api.{github_host}")
    }
}

pub fn build_copilot_headers(is_agent_turn: bool, has_vision: bool) -> Vec<(String, String)> {
    let mut headers = vec![
        ("User-Agent".to_string(), COPILOT_USER_AGENT.to_string()),
        ("Editor-Version".to_string(), EDITOR_VERSION.to_string()),
        (
            "Editor-Plugin-Version".to_string(),
            EDITOR_PLUGIN_VERSION.to_string(),
        ),
        (
            "Copilot-Integration-Id".to_string(),
            COPILOT_INTEGRATION_ID.to_string(),
        ),
        (
            "Openai-Intent".to_string(),
            "conversation-edits".to_string(),
        ),
        (
            "X-Initiator".to_string(),
            if is_agent_turn { "agent" } else { "user" }.to_string(),
        ),
        (
            "X-GitHub-Api-Version".to_string(),
            GITHUB_API_VERSION.to_string(),
        ),
    ];
    if has_vision {
        headers.push(("Copilot-Vision-Request".to_string(), "true".to_string()));
    }
    headers
}

fn num_of(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n.as_f64().filter(|f| f.is_finite()),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok().filter(|f| f.is_finite()),
        _ => None,
    }
}

fn round2(n: f64) -> f64 {
    (n * 100.0).round() / 100.0
}

fn parse_snapshot_window(id: &str, label: &str, snap: &Value) -> Option<CopilotQuotaWindow> {
    if !snap.is_object() {
        return None;
    }
    let has_quota = snap.get("has_quota").and_then(Value::as_bool);
    let unlimited_flag = snap
        .get("unlimited")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    // 已耗尽的席位可能返回 unlimited: true, has_quota: false，不能当成无限额。
    if unlimited_flag && has_quota != Some(false) {
        let credits_used = num_of(snap.get("credits_used"));
        return Some(CopilotQuotaWindow {
            id: id.to_string(),
            label: label.to_string(),
            used: credits_used.map(round2),
            limit: None,
            remaining: None,
            used_percent: None,
            unlimited: true,
            overage_permitted: snap.get("overage_permitted").and_then(Value::as_bool),
            overage_count: num_of(snap.get("overage_count")).map(round2),
        });
    }

    let limit = num_of(snap.get("entitlement"));
    let remaining = num_of(snap.get("quota_remaining")).or_else(|| num_of(snap.get("remaining")));
    let pct_rem = num_of(snap.get("percent_remaining"));

    let used = match (limit, remaining) {
        (Some(l), Some(r)) if l >= 0.0 => Some(round2((l - r).max(0.0))),
        _ => num_of(snap.get("credits_used")).map(round2),
    };
    let used_percent = if unlimited_flag && has_quota == Some(false) {
        Some(100.0)
    } else if let (Some(l), Some(u)) = (limit, used) {
        if l > 0.0 {
            Some(round2(((u / l) * 100.0).clamp(0.0, 100.0)))
        } else {
            None
        }
    } else {
        pct_rem.map(|p| round2((100.0 - p).clamp(0.0, 100.0)))
    };

    if limit.is_none() && remaining.is_none() && used.is_none() && used_percent.is_none() {
        return None;
    }

    Some(CopilotQuotaWindow {
        id: id.to_string(),
        label: label.to_string(),
        used,
        limit: limit.map(round2),
        remaining: remaining.map(round2),
        used_percent,
        unlimited: false,
        overage_permitted: snap.get("overage_permitted").and_then(Value::as_bool),
        overage_count: num_of(snap.get("overage_count")).map(round2),
    })
}

pub fn parse_usage_response(body: &Value) -> CopilotUsageSnapshot {
    let plan = body
        .get("copilot_plan")
        .or_else(|| body.get("plan"))
        .or_else(|| body.get("access_type_sku"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let login = body
        .get("login")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let reset_at = body
        .get("quota_reset_at")
        .or_else(|| body.get("quota_reset_date_utc"))
        .or_else(|| body.get("quota_reset_date"))
        .or_else(|| body.get("limited_user_reset_date"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s.len() == 10 && !s.contains('T') {
                format!("{s}T00:00:00Z")
            } else {
                s.to_string()
            }
        });

    let mut windows = Vec::new();
    if let Some(snaps) = body.get("quota_snapshots").and_then(Value::as_object) {
        for (key, label) in [
            ("premium_interactions", "高级请求"),
            ("chat", "对话额度"),
            ("completions", "代码补全"),
        ] {
            if let Some(snap) = snaps.get(key) {
                if let Some(win) = parse_snapshot_window(key, label, snap) {
                    windows.push(win);
                }
            }
        }
    }
    // 免费档旧版字段兼容：monthly_quotas + limited_user_quotas
    if windows.is_empty() {
        if let (Some(monthly), Some(rem)) = (
            body.get("monthly_quotas").and_then(Value::as_object),
            body.get("limited_user_quotas").and_then(Value::as_object),
        ) {
            for (key, label) in [("chat", "对话额度"), ("completions", "代码补全")] {
                if let (Some(l), Some(r)) = (num_of(monthly.get(key)), num_of(rem.get(key))) {
                    if l > 0.0 {
                        let used = round2((l - r).max(0.0));
                        windows.push(CopilotQuotaWindow {
                            id: key.to_string(),
                            label: label.to_string(),
                            used: Some(used),
                            limit: Some(round2(l)),
                            remaining: Some(round2(r)),
                            used_percent: Some(round2(((used / l) * 100.0).clamp(0.0, 100.0))),
                            unlimited: false,
                            overage_permitted: None,
                            overage_count: None,
                        });
                    }
                }
            }
        }
    }

    CopilotUsageSnapshot {
        plan,
        login,
        reset_at,
        windows,
    }
}

pub fn parse_models_response(body: &Value) -> Vec<String> {
    let items = body
        .get("data")
        .or_else(|| body.get("models"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut out = Vec::new();
    for item in items {
        let Some(id) = item
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let cap_type = item
            .get("capabilities")
            .and_then(|c| c.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("chat");
        if cap_type.eq_ignore_ascii_case("embeddings") {
            continue;
        }
        if !out
            .iter()
            .any(|existing: &String| existing.eq_ignore_ascii_case(id))
        {
            out.push(id.to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn normalizes_github_hosts_and_rejects_bad_urls() {
        assert_eq!(normalize_github_host(None).unwrap(), "github.com");
        assert_eq!(
            normalize_github_host(Some("https://Company.GHE.com/")).unwrap(),
            "company.ghe.com"
        );
        assert_eq!(
            copilot_token_url("github.com"),
            "https://api.github.com/copilot_internal/v2/token"
        );
        assert_eq!(
            copilot_token_url("company.ghe.com"),
            "https://api.company.ghe.com/copilot_internal/v2/token"
        );
        assert_eq!(
            copilot_token_url("git.corp.internal"),
            "https://git.corp.internal/api/v3/copilot_internal/v2/token"
        );
        assert_eq!(
            normalize_copilot_model("copilot/claude-sonnet-4-6"),
            "claude-sonnet-4.6"
        );
        assert_eq!(
            normalize_copilot_model("claude-sonnet-4-5-20250929"),
            "claude-sonnet-4.5"
        );
        assert_eq!(
            normalize_copilot_model("claude-opus-4-6[1m]"),
            "claude-opus-4.6-1m"
        );
        assert!(normalize_github_host(Some("http://company.ghe.com")).is_err());
        assert!(normalize_github_host(Some("company.ghe.com/path")).is_err());
        assert!(normalize_github_host(Some("company.ghe.com:8443")).is_err());
    }

    #[test]
    fn parses_fractional_premium_quota_and_unlimited_chat() {
        let snap = parse_usage_response(&json!({
            "login": "octocat",
            "copilot_plan": "individual_pro",
            "quota_reset_date_utc": "2026-12-31T00:00:00Z",
            "quota_snapshots": {
                "premium_interactions": {
                    "entitlement": 300,
                    "quota_remaining": 247.6,
                    "unlimited": false,
                    "overage_permitted": false
                },
                "chat": {
                    "entitlement": 0,
                    "unlimited": true
                }
            }
        }));
        assert_eq!(snap.login.as_deref(), Some("octocat"));
        assert_eq!(snap.plan.as_deref(), Some("individual_pro"));
        assert_eq!(snap.windows.len(), 2);
        assert_eq!(snap.windows[0].id, "premium_interactions");
        assert_eq!(snap.windows[0].used, Some(52.4));
        assert_eq!(snap.windows[0].limit, Some(300.0));
        assert_eq!(snap.windows[0].used_percent, Some(17.47));
        assert!(snap.windows[1].unlimited);
    }
}
