//! StepCode 站点矩阵、本地文件扫描、Oasis 会话头与 5h/7d 额度窗口解析。

use nexus_core::{now_iso, AppError, ErrorCode, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};

pub const ROUTE_PREFIXES: &[&str] = &["stepcode/", "stepfun/"];
pub const STEPCODE_VERSION: &str = "1.0.1";

pub const STATIC_MODELS: &[&str] = &[
    "step-5",
    "step-5-preview",
    "step-3.7-flash",
    "step-3.5-flash-2603",
    "step-3.5-flash",
    "step-router-v1",
    "step-1o-turbo-vision",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepcodeBackend {
    StepPlan,
    StepPlanOversea,
    PlatformCn,
    PlatformOversea,
}

impl StepcodeBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::StepPlan => "step_plan",
            Self::StepPlanOversea => "step_plan_oversea",
            Self::PlatformCn => "platform_cn",
            Self::PlatformOversea => "platform_oversea",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "step_plan_oversea" | "global" | "oversea" | "en" => Self::StepPlanOversea,
            "platform_cn" => Self::PlatformCn,
            "platform_oversea" => Self::PlatformOversea,
            _ => Self::StepPlan,
        }
    }

    pub fn display_label(self) -> &'static str {
        match self {
            Self::StepPlan => "国内套餐",
            Self::StepPlanOversea => "国际套餐",
            Self::PlatformCn => "国内按量",
            Self::PlatformOversea => "国际按量",
        }
    }

    pub fn is_oversea(self) -> bool {
        matches!(self, Self::StepPlanOversea | Self::PlatformOversea)
    }

    pub fn is_plan(self) -> bool {
        matches!(self, Self::StepPlan | Self::StepPlanOversea)
    }

    pub fn auth_base(self) -> &'static str {
        if self.is_oversea() {
            "https://platform.stepfun.ai"
        } else {
            "https://platform.stepfun.com"
        }
    }

    pub fn api_base(self) -> &'static str {
        match self {
            Self::StepPlan => "https://api.stepfun.com/step_plan/v1",
            Self::StepPlanOversea => "https://api.stepfun.ai/step_plan/v1",
            Self::PlatformCn => "https://api.stepfun.com/v1",
            Self::PlatformOversea => "https://api.stepfun.ai/v1",
        }
    }

    pub fn plan_usage_url(self) -> String {
        if self.is_oversea() {
            "https://api.stepfun.ai/step_plan/v1/usage".into()
        } else {
            "https://api.stepfun.com/step_plan/v1/usage".into()
        }
    }

    pub fn payg_accounts_url(self) -> String {
        if self.is_oversea() {
            "https://api.stepfun.ai/v1/accounts".into()
        } else {
            "https://api.stepfun.com/v1/accounts".into()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StepcodeQuotaWindow {
    pub id: String,
    pub label: String,
    pub used_percent: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_at_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StepcodeUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_name: Option<String>,
    #[serde(default)]
    pub windows: Vec<StepcodeQuotaWindow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_remaining: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_total: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_expires_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payg_balance: Option<f64>,
    pub checked_at: String,
}

#[derive(Debug, Clone)]
pub struct StepcodeLocalFound {
    pub api_key: String,
    pub backend: StepcodeBackend,
    pub uid: Option<String>,
    pub oasis_access: Option<String>,
    pub oasis_refresh: Option<String>,
    pub device_id: Option<String>,
    pub app_id: Option<String>,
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
        || clean.to_ascii_lowercase().starts_with("step-")
}

/// StepCode 必带请求头：
/// - `x-step-client: stepcode-desktop` 放行 StepCode 活动额度与 `step-5` 等模型；
/// - `User-Agent: StepCode/1.0.1` 避免触发上游 WAF 403。
pub fn stepcode_chat_headers() -> Vec<(String, String)> {
    vec![
        ("x-step-client".into(), "stepcode-desktop".into()),
        ("x-step-client-version".into(), STEPCODE_VERSION.into()),
        ("User-Agent".into(), format!("StepCode/{STEPCODE_VERSION}")),
    ]
}

pub fn oasis_headers(
    access_token: &str,
    refresh_token: &str,
    device_id: &str,
    app_id: &str,
) -> Vec<(&'static str, String)> {
    let oasis = format!("{}...{}", access_token.trim(), refresh_token.trim());
    vec![
        ("Content-Type", "application/json".into()),
        ("connect-protocol-version", "1".into()),
        ("Oasis-Token", oasis.clone()),
        ("cookie", format!("Oasis-Token={oasis}")),
        (
            "Oasis-appID",
            if app_id.trim().is_empty() {
                "10300".into()
            } else {
                app_id.trim().into()
            },
        ),
        ("Oasis-Platform", "web".into()),
        ("Oasis-Webid", device_id.trim().into()),
    ]
}

pub fn default_stepcode_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)?;
    Some(home.join(".stepcode"))
}

pub fn scan_local_stepcode(dir_override: Option<&Path>) -> Result<StepcodeLocalFound> {
    let dir = match dir_override {
        Some(d) => d.to_path_buf(),
        None => default_stepcode_dir()
            .ok_or_else(|| AppError::new(ErrorCode::NotLoggedIn, "无法定位本机用户目录"))?,
    };
    let auth_path = dir.join("auth.json");
    if !auth_path.is_file() {
        return Err(AppError::new(
            ErrorCode::NotLoggedIn,
            format!(
                "没找到本机 StepCode 登录文件（{}）。请先在 StepCode 客户端登录，或改用网页登录。",
                auth_path.display()
            ),
        ));
    }
    let raw = std::fs::read_to_string(&auth_path)
        .map_err(|e| AppError::new(ErrorCode::Io, format!("读取 StepCode 登录文件失败：{e}")))?;
    let v: Value = serde_json::from_str(raw.trim_start_matches('\u{FEFF}'))
        .map_err(|e| AppError::invalid(format!("StepCode 登录文件格式无效：{e}")))?;

    let step = v.get("step").unwrap_or(&v);
    let api_key = step
        .get("access")
        .or_else(|| step.get("api_key"))
        .or_else(|| step.get("apiKey"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::new(ErrorCode::NotLoggedIn, "StepCode 登录文件里缺少有效密钥"))?
        .to_string();

    let backend = step
        .get("profile")
        .and_then(Value::as_str)
        .map(StepcodeBackend::parse)
        .unwrap_or(StepcodeBackend::StepPlan);
    let uid = step
        .get("uid")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let mut oasis_access = None;
    let mut oasis_refresh = None;
    let mut device_id = None;
    let mut app_id = None;

    // 损坏的 step-login.json 不应阻断本地导入
    let login_path = dir.join("step-login.json");
    if let Ok(login_raw) = std::fs::read_to_string(&login_path) {
        if let Ok(lv) = serde_json::from_str::<Value>(login_raw.trim_start_matches('\u{FEFF}')) {
            oasis_access = lv
                .get("accessToken")
                .or_else(|| lv.get("access_token"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            oasis_refresh = lv
                .get("refreshToken")
                .or_else(|| lv.get("refresh_token"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            device_id = lv
                .get("deviceId")
                .or_else(|| lv.get("device_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            app_id = lv
                .get("appId")
                .or_else(|| lv.get("app_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
        }
    }

    Ok(StepcodeLocalFound {
        api_key,
        backend,
        uid,
        oasis_access,
        oasis_refresh,
        device_id,
        app_id,
    })
}

fn parse_num_str(v: Option<&Value>) -> Option<f64> {
    let val = v?;
    val.as_f64()
        .or_else(|| val.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
}

pub fn parse_plan_usage(v: &Value) -> (Option<String>, Vec<StepcodeQuotaWindow>) {
    let plan_family = v
        .pointer("/plan/family")
        .and_then(Value::as_str)
        .unwrap_or("");
    let plan_name = if plan_family == "none" {
        None
    } else {
        v.pointer("/plan/name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };

    let mut windows = Vec::new();
    if let Some(arr) = v.pointer("/quota/windows").and_then(Value::as_array) {
        for item in arr {
            let raw_name = item
                .get("type")
                .or_else(|| item.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let pct = item
                .get("used_percent")
                .and_then(Value::as_f64)
                .or_else(|| {
                    let total = parse_num_str(item.get("total"))?;
                    let rem = parse_num_str(item.get("remaining"))?;
                    if total > 0.0 {
                        Some(((total - rem) / total * 100.0).clamp(0.0, 100.0))
                    } else {
                        None
                    }
                });
            let Some(pct) = pct else { continue };
            let (id, label) = if raw_name.contains("five_hour")
                || raw_name.contains("5_hour")
                || raw_name.contains("5h")
            {
                ("five_hour".to_string(), "5 小时".to_string())
            } else if raw_name.contains("week") || raw_name.contains("7d") {
                ("weekly".to_string(), "7 天".to_string())
            } else {
                (raw_name.clone(), "周期窗口".to_string())
            };
            windows.push(StepcodeQuotaWindow {
                id,
                label,
                used_percent: pct.clamp(0.0, 100.0),
                reset_at_ms: item.get("resets_at_ms").and_then(Value::as_i64),
            });
        }
    }

    if let Some(buckets) = v.pointer("/quota/credit_buckets").and_then(Value::as_array) {
        let mut total_sum = 0.0;
        let mut rem_sum = 0.0;
        let mut reset_ms = None;
        for b in buckets {
            if let (Some(t), Some(r)) = (
                parse_num_str(b.get("total")),
                parse_num_str(b.get("remaining")),
            ) {
                if t > 0.0 {
                    total_sum += t;
                    rem_sum += r;
                    if reset_ms.is_none() {
                        reset_ms = b
                            .get("resets_at_ms")
                            .or_else(|| b.get("expires_at_ms"))
                            .and_then(Value::as_i64);
                    }
                }
            }
        }
        if total_sum > 0.0 {
            let pct = ((total_sum - rem_sum) / total_sum * 100.0).clamp(0.0, 100.0);
            windows.push(StepcodeQuotaWindow {
                id: "credits".into(),
                label: "当月积分".into(),
                used_percent: pct,
                reset_at_ms: reset_ms,
            });
        }
    }

    (plan_name, windows)
}

/// 解析 `ListMyCreditGrants` 活动赠送额度：返回 `(剩余可用积分, 总赠送积分, 最早到期毫秒)`。
pub fn parse_grants_total(v: &Value) -> Option<(f64, f64, Option<i64>)> {
    let grants = v.get("grants").and_then(Value::as_array)?;
    let mut rem_sum = 0.0;
    let mut tot_sum = 0.0;
    let mut earliest_exp: Option<i64> = None;

    for g in grants {
        if g.get("usable_now").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let rem = parse_num_str(g.get("credit_residual")).unwrap_or(0.0);
        if rem <= 0.0 {
            continue;
        }
        let tot = parse_num_str(g.get("credit_total")).unwrap_or(rem);
        rem_sum += rem;
        tot_sum += tot;
        if let Some(raw_exp) = parse_num_str(g.get("expire_at")).map(|n| n as i64) {
            if raw_exp > 0 {
                let exp_ms = if raw_exp <= 1_000_000_000_000 {
                    raw_exp * 1000
                } else {
                    raw_exp
                };
                earliest_exp = Some(earliest_exp.map_or(exp_ms, |cur| cur.min(exp_ms)));
            }
        }
    }

    if tot_sum > 0.0 {
        Some((rem_sum, tot_sum, earliest_exp))
    } else {
        None
    }
}

pub fn is_step_quota_error(status: u16, body: &str) -> bool {
    if !matches!(status, 402 | 403 | 429) {
        return false;
    }
    let lower = body.to_ascii_lowercase();
    lower.contains("no active step plan")
        || lower.contains("insufficient")
        || lower.contains("quota")
        || lower.contains("balance")
        || body.contains("余额")
        || body.contains("额度")
        || body.contains("不足")
}

pub fn empty_usage() -> StepcodeUsage {
    StepcodeUsage {
        plan_name: None,
        windows: Vec::new(),
        grant_remaining: None,
        grant_total: None,
        grant_expires_at_ms: None,
        payg_balance: None,
        checked_at: now_iso(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn scans_stepcode_auth_even_when_step_login_is_broken() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("auth.json"),
            r#"{"step":{"access":"sk-step-local","profile":"step_plan","uid":"uid-9"}}"#,
        )
        .unwrap();
        std::fs::write(tmp.path().join("step-login.json"), "{broken").unwrap();

        let found = scan_local_stepcode(Some(tmp.path())).unwrap();
        assert_eq!(found.api_key, "sk-step-local");
        assert_eq!(found.backend, StepcodeBackend::StepPlan);
        assert_eq!(found.uid.as_deref(), Some("uid-9"));
        assert!(found.oasis_access.is_none());
    }

    #[test]
    fn parses_step_plan_5h_7d_and_grants() {
        let usage_v = json!({
            "plan": { "family": "token", "name": "Token-Plus" },
            "quota": {
                "windows": [
                    { "type": "five_hour", "used_percent": 20, "resets_at_ms": 1767200000000_i64 },
                    { "name": "weekly", "used_percent": 40, "resets_at_ms": 1767600000000_i64 }
                ],
                "credit_buckets": [
                    { "type": "subscription", "total": "1000", "remaining": "600", "expires_at_ms": 1769875200000_i64 }
                ]
            }
        });
        let (plan, wins) = parse_plan_usage(&usage_v);
        assert_eq!(plan.as_deref(), Some("Token-Plus"));
        assert_eq!(wins.len(), 3);
        assert_eq!(wins[0].id, "five_hour");
        assert_eq!(wins[1].id, "weekly");
        assert_eq!(wins[2].id, "credits");
        assert!((wins[2].used_percent - 40.0).abs() < 0.01);

        let grants_v = json!({
            "grants": [
                { "usable_now": true, "credit_total": "200000000", "credit_residual": "150000000", "expire_at": "1796176800" }
            ]
        });
        let (rem, tot, exp) = parse_grants_total(&grants_v).unwrap();
        assert_eq!(rem, 150_000_000.0);
        assert_eq!(tot, 200_000_000.0);
        assert_eq!(exp, Some(1_796_176_800_000));
    }
}
