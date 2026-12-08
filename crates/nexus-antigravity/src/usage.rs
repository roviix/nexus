//! Google 反重力额度状态与用量线索。

use crate::model::{AntigravityUsage, QuotaGroup};
use serde_json::Value;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

/// 配额枯竭阈值（0.5%）：上游在剩余接近 0~1% 时就会开始返回 `QUOTA_EXHAUSTED`。
const EXHAUSTED_FRACTION: f64 = 0.005;

/// ProtoJSON 兼容的配额重置时间戳字段名（camelCase 与 snake_case 对等）。
const RESET_TIMESTAMP_KEYS: &[&str] = &[
    "quotaResetTimeStamp",
    "quota_reset_time_stamp",
    "resetTime",
    "reset_time",
];

/// ProtoJSON 兼容的退避等待时长字段名（camelCase 与 snake_case 对等）。
const RETRY_DELAY_KEYS: &[&str] = &[
    "quotaResetDelay",
    "quota_reset_delay",
    "retryDelay",
    "retry_delay",
];

pub fn quota_hint(usage: Option<&AntigravityUsage>) -> (Option<f64>, bool) {
    let Some(u) = usage else {
        return (None, false);
    };
    if u.last_status.as_deref() == Some("forbidden") {
        return (Some(100.0), true);
    }

    if !u.quota_groups.is_empty() {
        let non_argon: Vec<&QuotaGroup> = u
            .quota_groups
            .iter()
            .filter(|g| !g.display_name.to_ascii_lowercase().contains("argon"))
            .collect();
        let groups: Vec<&QuotaGroup> = if non_argon.is_empty() {
            u.quota_groups.iter().collect()
        } else {
            non_argon
        };

        let mut all_tracked_fractions = Vec::new();
        let mut tracked_group_count = 0usize;
        let mut exhausted_group_count = 0usize;

        for group in groups {
            let group_windows: Vec<f64> = group
                .buckets
                .iter()
                .filter(|b| is_tracked_window(&b.window))
                .map(|b| b.remaining_fraction)
                .collect();
            if group_windows.is_empty() {
                continue;
            }
            tracked_group_count += 1;
            if group_windows.iter().any(|&f| f <= EXHAUSTED_FRACTION) {
                exhausted_group_count += 1;
            }
            all_tracked_fractions.extend(group_windows);
        }

        if !all_tracked_fractions.is_empty() {
            let min = all_tracked_fractions.into_iter().fold(1.0_f64, f64::min);
            let used = ((1.0 - min).clamp(0.0, 1.0) * 100.0).clamp(0.0, 100.0);
            let all_exhausted =
                tracked_group_count > 0 && exhausted_group_count == tracked_group_count;
            return (Some(used), all_exhausted);
        }
    }

    let exhausted = u.remaining_requests.map(|r| r <= 0).unwrap_or(false)
        || u.percent_used.map(|p| p >= 100.0).unwrap_or(false);

    (u.percent_used, exhausted)
}

pub fn is_five_hour(window: &str) -> bool {
    let lower = window.to_ascii_lowercase();
    lower.contains("5h") || lower.contains("5-h") || lower == "5"
}

pub fn is_weekly(window: &str) -> bool {
    let lower = window.to_ascii_lowercase();
    lower.contains("week") || lower.contains("7d") || lower.contains("7-d")
}

pub fn is_tracked_window(window: &str) -> bool {
    is_five_hour(window) || is_weekly(window)
}

/// 按目标模型所属配额家族（`Argon` 准入桶 / `Claude & GPT` 3P 桶 / `Gemini` 通用桶）
/// 检查 `5h` 与 `weekly` 双窗口是否已耗尽且仍在未来重置期内；若已耗尽返回恢复毫秒时间戳。
///
/// 这样单家族耗尽（例如 Claude 周额度归零但 Gemini 充足，或 Pro 号 Argon 归零但 Flash 充足）
/// 只会让该模型秒级绕行到下一个号，不会误杀该账号健康的其他模型家族。
pub fn family_exhausted_reset_ms(
    usage: Option<&AntigravityUsage>,
    model: &str,
    now_ms: i64,
) -> Option<i64> {
    let u = usage?;
    let lower = model.to_ascii_lowercase();
    let wants_argon = lower.contains("argon");
    let wants_3p = lower.starts_with("claude") || lower.starts_with("gpt");

    let mut latest_reset: Option<i64> = None;
    let record = |slot: &mut Option<i64>, iso: Option<&str>| {
        if let Some(ts) = iso.and_then(parse_rfc3339_ms).filter(|&ts| ts > now_ms) {
            *slot = Some(slot.map_or(ts, |prev| prev.max(ts)));
        }
    };

    for group in &u.quota_groups {
        let gname = group.display_name.to_ascii_lowercase();
        let is_argon_group = gname.contains("argon");
        let is_gemini_group = gname.contains("gemini") && !is_argon_group;
        let is_3p_group = !is_argon_group && !is_gemini_group;

        // Argon 高低档均受 Argon 准入桶硬门控（argon == 0 时连 argon-high 也会 429）；
        // 同时 argon-high 还会扣减通用 Gemini 池。
        let matches = if wants_argon {
            is_argon_group || (lower.contains("-high") && is_gemini_group)
        } else if wants_3p {
            is_3p_group
        } else {
            is_gemini_group
        };
        if !matches {
            continue;
        }
        for bucket in &group.buckets {
            if is_tracked_window(&bucket.window) && bucket.remaining_fraction <= EXHAUSTED_FRACTION
            {
                record(&mut latest_reset, bucket.reset_time.as_deref());
            }
        }
    }

    if wants_argon && latest_reset.is_none() {
        for mb in &u.model_buckets {
            let mid = mb.model_id.to_ascii_lowercase();
            if mid.contains("argon")
                && !mid.ends_with("-disabled")
                && mb.remaining_fraction <= EXHAUSTED_FRACTION
            {
                record(&mut latest_reset, mb.reset_time.as_deref());
            }
        }
    }

    latest_reset
}

/// 解析 429 报错，判断是否为配额耗尽。账号卡片用它看快照。
/// 调度不要用它把整个号移出接力：429 按模型冷却，见 [`model_cooldown_ms`]。
pub fn is_quota_exhausted(status: u16, error_body: &str) -> bool {
    if is_waf_bare_429(status, error_body) {
        return false;
    }
    if status == 429 {
        return true;
    }
    error_body.contains("RESOURCE_EXHAUSTED")
        || error_body.contains("quota exceeded")
        || error_body.contains("Quota exceeded")
}

/// 识别 Cloud Code WAF 系统提示词特征拦截导致的「假性裸 429」（CPA #7768 / #7904）。
///
/// 特征：HTTP 429，无 `ErrorInfo`（无 `QUOTA_EXHAUSTED` / `RATE_LIMIT_EXCEEDED`）、
/// 无 `RetryInfo`（无 `retryDelay` / `retry_delay`）、无 `quotaResetTimeStamp` / `quota_reset_time_stamp`
/// / `quotaResetDelay` / `quota_reset_delay`，
/// 仅有一句宽泛的 `"Resource has been exhausted"`（如 `"Resource has been exhausted (e.g. check quota)."`）。
/// 绝不能把这种请求轮询重放到池内其他账号，否则会把风控标记传染给全池引发连坐 `403 TOS_VIOLATION`。
pub fn is_waf_bare_429(status: u16, error_body: &str) -> bool {
    if status != 429 {
        return false;
    }
    let has_quota_detail = error_body.contains("retryDelay")
        || error_body.contains("retry_delay")
        || error_body.contains("quotaResetTimeStamp")
        || error_body.contains("quota_reset_time_stamp")
        || error_body.contains("quotaResetDelay")
        || error_body.contains("quota_reset_delay")
        || error_body.contains("QUOTA_EXHAUSTED")
        || error_body.contains("RATE_LIMIT_EXCEEDED")
        || error_body.contains("Individual quota reached")
        || error_body.contains("Quota exceeded")
        || error_body.contains("quota exceeded");
    !has_quota_detail && error_body.contains("Resource has been exhausted")
}

/// 识别 Google 全局算力池满载（`503/529/429` + `MODEL_CAPACITY_EXHAUSTED`）。
/// 这是 Google TPU 集群侧拥塞，与具体账号无关，不应扣减账号健康度。
pub fn is_model_capacity_exhausted(status: u16, error_body: &str) -> bool {
    (status == 503 || status == 529 || status == 429 || status == 0)
        && (error_body.contains("MODEL_CAPACITY_EXHAUSTED")
            || error_body.contains("No capacity available for model"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForbiddenKind {
    /// `reason: "TOS_VIOLATION"` —— 账号推理权限被永久封禁，需立刻停用单号并触发全池熔断防连坐。
    TosViolation { appeal_url: Option<String> },
    /// `reason: "VALIDATION_REQUIRED"` —— Google 安全风控要求网页/手机验证（可恢复），仅隔离当前号。
    ValidationRequired { validation_url: Option<String> },
    /// 当前套餐档位无权访问该模型（如 Free/Pro 请求 Ultra 独占模型），应按 `ModelUnsupported` 换号。
    ModelEntitlement,
    /// GCP 项目未启用 Cloud AI Companion API 或项目级权限不足，按 `Forbidden` 换号。
    ProjectForbidden,
}

pub fn classify_403(error_body: &str) -> ForbiddenKind {
    if error_body.contains("TOS_VIOLATION") || error_body.contains("violation of Terms of Service")
    {
        return ForbiddenKind::TosViolation {
            appeal_url: extract_json_field(error_body, &["appeal_url", "appealUrl"]),
        };
    }
    if error_body.contains("VALIDATION_REQUIRED")
        || error_body.contains("Verify your account")
        || error_body.contains("validation_url")
    {
        return ForbiddenKind::ValidationRequired {
            validation_url: extract_json_field(error_body, &["validation_url", "validationUrl"]),
        };
    }
    let lower = error_body.to_ascii_lowercase();
    if lower.contains("cloud ai companion api has not been used")
        || lower.contains("service_disabled")
        || lower.contains("project_denied")
    {
        return ForbiddenKind::ProjectForbidden;
    }
    if lower.contains("model")
        || lower.contains("tier")
        || lower.contains("not available")
        || lower.contains("not supported for this account")
        || lower.contains("does not have access")
        || lower.contains("entitlement")
    {
        return ForbiddenKind::ModelEntitlement;
    }
    ForbiddenKind::ProjectForbidden
}

/// 识别提示词/安全策略拒绝型错误（无 `retryDelay`，含内容安全/拦截标记）。
/// 此类请求若按 429 换号重放，会把毒化 Prompt 依次打遍健康号池导致连坐封号（CPA #6766）。
pub fn is_prompt_rejection(error_body: &str) -> bool {
    if parse_retry_delay_ms(error_body).is_some() || parse_reset_timestamp_ms(error_body).is_some()
    {
        return false;
    }
    let upper = error_body.to_ascii_uppercase();
    upper.contains("PROHIBITED_CONTENT")
        || upper.contains("PROMPT_BLOCKED")
        || upper.contains("CONTENT_FILTER")
        || upper.contains("SAFETY")
        || upper.contains("BLOCKLIST")
        || upper.contains("SPII")
}

/// 这个错误应该让「这个号 + 这个模型」冷却多久。
///
/// 401/403 不在这里，那是整个号的授权问题。429 和配额耗尽只挡住当前模型，
/// 同一个号的其他模型还可以接；安全/策略拦截与 WAF 裸 429 不冷却号也不换号。
pub fn model_cooldown_ms(status: u16, error_body: &str) -> Option<u64> {
    if status == 401
        || status == 403
        || is_prompt_rejection(error_body)
        || is_waf_bare_429(status, error_body)
        || is_model_capacity_exhausted(status, error_body)
    {
        return None;
    }
    let quota_words = error_body.contains("RESOURCE_EXHAUSTED")
        || error_body.to_ascii_lowercase().contains("quota");
    if status != 429 && !quota_words {
        return None;
    }
    if let Some(reset_at) = parse_reset_timestamp_ms(error_body) {
        let now_ms = (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64;
        if reset_at > now_ms {
            let delta = (reset_at - now_ms) as u64;
            // 周配额最长锁 8 天，避免异常时间戳永久锁死。
            return Some(delta.clamp(1_000, 8 * 24 * 3_600_000));
        }
    }
    let wait = parse_retry_delay_ms(error_body).unwrap_or(60_000);
    Some(wait.min(8 * 24 * 3_600_000))
}

/// 与显式 Retry-After 合并时，只读取 JSON 中有清晰含义的恢复字段，取最晚的时刻。
pub fn explicit_quota_reset_at_ms(body: &str, received_ms: i64) -> Option<i64> {
    fn latest(value: &Value, received_ms: i64) -> Option<i64> {
        match value {
            Value::Object(fields) => fields
                .iter()
                .filter_map(|(key, v)| {
                    if RESET_TIMESTAMP_KEYS.contains(&key.as_str()) {
                        let at = OffsetDateTime::parse(v.as_str()?.trim(), &Rfc3339).ok()?;
                        let nanos = u128::try_from(at.unix_timestamp_nanos()).ok()?;
                        i64::try_from(nanos.div_ceil(1_000_000)).ok()
                    } else if RETRY_DELAY_KEYS.contains(&key.as_str()) {
                        received_ms.checked_add(quota_delay_ms(v)?)
                    } else {
                        latest(v, received_ms)
                    }
                })
                .max(),
            Value::Array(items) => items.iter().filter_map(|v| latest(v, received_ms)).max(),
            _ => None,
        }
    }
    latest(&serde_json::from_str(body).ok()?, received_ms)
}

fn parse_duration_ms(raw: &str) -> Option<u64> {
    // protobuf 秒数（含小数）或 quotaResetDelay 的复合时长，例如 45s、1m30s、1h3m4.5s。
    let mut rest = raw.trim();
    if rest.is_empty() {
        return None;
    }
    let mut total_ms = 0.0_f64;
    while !rest.is_empty() {
        let end = rest.find(|c: char| !c.is_ascii_digit() && c != '.')?;
        if end == 0 {
            return None;
        }
        let number = rest[..end].parse::<f64>().ok()?;
        if !number.is_finite() || number < 0.0 {
            return None;
        }
        let units = [
            ("ns", 0.000001),
            ("us", 0.001),
            ("µs", 0.001),
            ("ms", 1.0),
            ("s", 1000.0),
            ("m", 60_000.0),
            ("h", 3_600_000.0),
        ];
        let (suffix, scale) = units
            .iter()
            .find(|(suffix, _)| rest[end..].starts_with(suffix))?;
        total_ms += number * scale;
        rest = &rest[end + suffix.len()..];
    }
    (total_ms.is_finite() && total_ms < i64::MAX as f64).then(|| total_ms.ceil() as u64)
}

fn quota_delay_ms(value: &Value) -> Option<i64> {
    if let Some(raw) = value.as_str() {
        return i64::try_from(parse_duration_ms(raw)?).ok();
    }
    let seconds = match value.get("seconds") {
        Some(v) => v.as_u64().or_else(|| v.as_str()?.parse::<u64>().ok())?,
        None if value.get("nanos").is_some() => 0,
        None => return None,
    };
    let nanos = match value.get("nanos") {
        Some(n) => n.as_u64().filter(|n| *n < 1_000_000_000)?,
        None => 0,
    };
    i64::try_from(
        seconds
            .checked_mul(1000)?
            .checked_add(nanos.div_ceil(1_000_000))?,
    )
    .ok()
}

/// 从 `quotaResetTimeStamp` / `quota_reset_time_stamp` / `resetTime` / `reset_time`（RFC3339）
/// 里提取精确恢复时刻（Unix 毫秒）。优先结构化 JSON 解析，残缺 JSON 再退回文本扫描。
pub fn parse_reset_timestamp_ms(body: &str) -> Option<i64> {
    if let Ok(val) = serde_json::from_str::<Value>(body) {
        return find_reset_timestamp_in_json(&val);
    }
    for key in RESET_TIMESTAMP_KEYS {
        let needle = format!("\"{key}\"");
        let mut search = body;
        while let Some(idx) = search.find(&needle) {
            let rest = &search[idx + needle.len()..];
            if let Some(colon) = rest.find(':') {
                let after = rest[colon + 1..].trim_start();
                if let Some(stripped) = after.strip_prefix('"') {
                    if let Some(end) = stripped.find('"') {
                        if let Some(ts) = parse_rfc3339_ms(&stripped[..end]) {
                            return Some(ts);
                        }
                    }
                }
            }
            search = rest;
        }
    }
    None
}

fn find_reset_timestamp_in_json(val: &Value) -> Option<i64> {
    match val {
        Value::Object(map) => {
            for key in RESET_TIMESTAMP_KEYS {
                if let Some(ts) = map
                    .get(*key)
                    .and_then(Value::as_str)
                    .and_then(parse_rfc3339_ms)
                {
                    return Some(ts);
                }
            }
            map.values().find_map(find_reset_timestamp_in_json)
        }
        Value::Array(items) => items.iter().find_map(find_reset_timestamp_in_json),
        _ => None,
    }
}

fn parse_rfc3339_ms(iso: &str) -> Option<i64> {
    let dt = OffsetDateTime::parse(iso.trim(), &Rfc3339).ok()?;
    Some((dt.unix_timestamp_nanos() / 1_000_000) as i64)
}

fn extract_json_field(body: &str, keys: &[&str]) -> Option<String> {
    if let Ok(val) = serde_json::from_str::<Value>(body) {
        if let Some(found) = find_key_recursive(&val, keys) {
            return Some(found);
        }
    }
    for key in keys {
        let needle = format!("\"{key}\"");
        if let Some(idx) = body.find(&needle) {
            let rest = &body[idx + needle.len()..];
            let colon = rest.find(':')?;
            let after = rest[colon + 1..].trim_start();
            if let Some(stripped) = after.strip_prefix('"') {
                let end = stripped.find('"')?;
                let val = stripped[..end].trim();
                if !val.is_empty() {
                    return Some(val.to_string());
                }
            }
        }
    }
    None
}

fn find_key_recursive(val: &Value, keys: &[&str]) -> Option<String> {
    match val {
        Value::Object(map) => {
            for k in keys {
                if let Some(s) = map.get(*k).and_then(Value::as_str).map(str::trim) {
                    if !s.is_empty() {
                        return Some(s.to_string());
                    }
                }
            }
            for child in map.values() {
                if let Some(found) = find_key_recursive(child, keys) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => items
            .iter()
            .find_map(|child| find_key_recursive(child, keys)),
        _ => None,
    }
}

/// 从 `retryDelay` / `retry_delay` / `quotaResetDelay` / `quota_reset_delay`
///（`"12s"` / `"1m30s"` / `{"seconds": 75}`）或 `"seconds": 12` 里读等待时间。
/// 优先结构化 JSON 解析，残缺 JSON 再退回文本扫描，避免有效 JSON 下非法 camelCase 误扫后续数字字段。
pub fn parse_retry_delay_ms(body: &str) -> Option<u64> {
    if let Ok(val) = serde_json::from_str::<Value>(body) {
        return find_retry_delay_in_json(&val);
    }
    for key in RETRY_DELAY_KEYS {
        for tail in body.split(key).skip(1) {
            if let Some(ms) = duration_after(tail) {
                return Some(ms);
            }
        }
    }
    if let Some(idx) = body.find("\"seconds\"") {
        let rest = &body[idx + "\"seconds\"".len()..];
        let digits: String = rest
            .chars()
            .skip_while(|c| !c.is_ascii_digit())
            .take_while(|c| c.is_ascii_digit())
            .collect();
        let seconds = digits.parse::<u64>().ok()?;
        return seconds.checked_mul(1000);
    }
    None
}

fn find_retry_delay_in_json(val: &Value) -> Option<u64> {
    match val {
        Value::Object(map) => {
            for key in RETRY_DELAY_KEYS {
                if let Some(ms) = map
                    .get(*key)
                    .and_then(quota_delay_ms)
                    .and_then(|ms| u64::try_from(ms).ok())
                {
                    return Some(ms);
                }
            }
            if map.contains_key("seconds") || map.contains_key("nanos") {
                if let Some(ms) = quota_delay_ms(val).and_then(|ms| u64::try_from(ms).ok()) {
                    return Some(ms);
                }
            }
            map.values().find_map(find_retry_delay_in_json)
        }
        Value::Array(items) => items.iter().find_map(find_retry_delay_in_json),
        _ => None,
    }
}

fn duration_after(tail: &str) -> Option<u64> {
    let after_colon = tail
        .find(':')
        .map(|i| tail[i + 1..].trim_start())
        .unwrap_or_else(|| tail.trim_start());
    if let Some(stripped) = after_colon.strip_prefix('"') {
        let token = stripped.split('"').next().unwrap_or(stripped).trim();
        return parse_duration_ms(token);
    }
    let start = tail.find(|c: char| c.is_ascii_digit())?;
    let rest = &tail[start..];
    let token: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == 'µ')
        .collect();
    if let Some(ms) = parse_duration_ms(&token) {
        return Some(ms);
    }
    let number: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    let seconds = number.parse::<f64>().ok()?;
    if seconds < 0.0 {
        return None;
    }
    let unit = rest[number.len()..].trim_start();
    let ms = if unit.starts_with('h') || unit.starts_with('H') {
        seconds * 3_600_000.0
    } else if unit.starts_with('m') && !unit.starts_with("ms") {
        seconds * 60_000.0
    } else {
        seconds * 1000.0
    };
    Some(ms as u64)
}

/// 解析 401/403 报错，判断是否为凭证失效。
pub fn is_auth_expired(status: u16, error_body: &str) -> bool {
    if status == 401 {
        return true;
    }
    status == 403
        && (error_body.contains("ACCESS_TOKEN_EXPIRED")
            || error_body.contains("invalid_grant")
            || error_body.contains("UNAUTHENTICATED"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_quota_resets_round_up_submillisecond_deadlines() {
        assert_eq!(
            explicit_quota_reset_at_ms(r#"{"resetTime":"1970-01-01T00:00:12.345678Z"}"#, 0),
            Some(12_346)
        );
        assert_eq!(
            explicit_quota_reset_at_ms(r#"{"retryDelay":{"nanos":1}}"#, 10_000),
            Some(10_001)
        );
    }

    #[test]
    fn retry_delay_is_per_model_and_auth_is_not() {
        assert_eq!(
            model_cooldown_ms(429, r#"{"retryDelay":"12s"}"#),
            Some(12_000)
        );
        assert_eq!(
            model_cooldown_ms(429, r#"{"error":{"details":[{"retryDelay":"2m"}]}}"#),
            Some(120_000)
        );
        assert!(model_cooldown_ms(401, "invalid_grant").is_none());
        assert!(model_cooldown_ms(403, "ACCESS_TOKEN_EXPIRED").is_none());
        assert_eq!(model_cooldown_ms(429, "RESOURCE_EXHAUSTED"), Some(60_000));
        assert!(model_cooldown_ms(429, r#"{"reason":"PROHIBITED_CONTENT"}"#).is_none());
        assert!(
            is_waf_bare_429(
                429,
                r#"{"error":{"code":429,"message":"Resource has been exhausted (e.g. check quota).","status":"RESOURCE_EXHAUSTED"}}"#
            ),
            "无 ErrorInfo / RetryInfo 的裸 429 应识别为 WAF 拦截，禁止换号扩散"
        );
        assert!(model_cooldown_ms(
            429,
            r#"{"error":{"code":429,"message":"Resource has been exhausted (e.g. check quota).","status":"RESOURCE_EXHAUSTED"}}"#
        )
        .is_none());
        assert!(!is_waf_bare_429(
            429,
            r#"{"error":{"code":429,"message":"Resource has been exhausted","details":[{"reason":"QUOTA_EXHAUSTED"}]}}"#
        ));
    }

    #[test]
    fn quota_hint_tracks_weekly_windows_and_per_family_isolation() {
        use crate::model::{QuotaGroup, QuotaWindow};

        // 1. Free 账号单组 Gemini：5h 还有 100%，但 weekly 为 0% -> 整号已耗尽！
        let free_weekly_zero = AntigravityUsage {
            tier: Some("FREE".into()),
            quota_groups: vec![QuotaGroup {
                display_name: "Gemini".into(),
                buckets: vec![
                    QuotaWindow {
                        window: "5h".into(),
                        remaining_fraction: 1.0,
                        percent_remaining: 100,
                        reset_time: None,
                    },
                    QuotaWindow {
                        window: "weekly".into(),
                        remaining_fraction: 0.0,
                        percent_remaining: 0,
                        reset_time: Some("2099-01-01T00:00:00Z".into()),
                    },
                ],
            }],
            ..Default::default()
        };
        let (used, exhausted) = quota_hint(Some(&free_weekly_zero));
        assert_eq!(used, Some(100.0));
        assert!(exhausted, "单组账号周配额归零时必须标记整号耗尽");

        // 2. Pro 账号双组：Claude 周额度归零，但 Gemini 剩余 80% -> 整号未死，但 Claude 家族预检拦截！
        let pro_partial = AntigravityUsage {
            tier: Some("PRO".into()),
            quota_groups: vec![
                QuotaGroup {
                    display_name: "Gemini".into(),
                    buckets: vec![QuotaWindow {
                        window: "5h".into(),
                        remaining_fraction: 0.8,
                        percent_remaining: 80,
                        reset_time: None,
                    }],
                },
                QuotaGroup {
                    display_name: "Claude".into(),
                    buckets: vec![QuotaWindow {
                        window: "weekly".into(),
                        remaining_fraction: 0.0,
                        percent_remaining: 0,
                        reset_time: Some("2099-01-01T00:00:00Z".into()),
                    }],
                },
            ],
            ..Default::default()
        };
        let (used2, exhausted2) = quota_hint(Some(&pro_partial));
        assert_eq!(used2, Some(100.0));
        assert!(
            !exhausted2,
            "仅 Claude 耗尽而 Gemini 健康时，不应把整个 Pro 号从池中摘除"
        );
        assert!(family_exhausted_reset_ms(
            Some(&pro_partial),
            "claude-sonnet-4-6",
            1_700_000_000_000
        )
        .is_some());
        assert!(family_exhausted_reset_ms(
            Some(&pro_partial),
            "gemini-3.8-flash-high",
            1_700_000_000_000
        )
        .is_none());
    }

    #[test]
    fn classifies_403_variants_and_capacity_exhaustion() {
        assert_eq!(
            classify_403(
                r#"{"error":{"details":[{"reason":"TOS_VIOLATION","metadata":{"appeal_url":"https://support.google.com/legal"}}],"message":"violation of Terms of Service"}}"#
            ),
            ForbiddenKind::TosViolation {
                appeal_url: Some("https://support.google.com/legal".into())
            }
        );
        assert_eq!(
            classify_403(
                r#"{"error":{"details":[{"reason":"VALIDATION_REQUIRED","metadata":{"validation_url":"https://accounts.google.com/signin/continue"}}],"message":"Verify your account"}}"#
            ),
            ForbiddenKind::ValidationRequired {
                validation_url: Some("https://accounts.google.com/signin/continue".into())
            }
        );
        assert_eq!(
            classify_403(
                r#"{"error":{"message":"Model claude-opus-5-5-high is not available for your tier"}}"#
            ),
            ForbiddenKind::ModelEntitlement
        );
        assert_eq!(
            classify_403(r#"{"error":{"message":"Cloud AI Companion API has not been used"}}"#),
            ForbiddenKind::ProjectForbidden
        );
        assert!(is_model_capacity_exhausted(
            503,
            r#"{"error":{"details":[{"reason":"MODEL_CAPACITY_EXHAUSTED"}]}}"#
        ));
    }

    #[test]
    fn snake_case_protojson_retry_and_reset_fields_are_recognized() {
        // 1. is_waf_bare_429 对含 snake_case 重试/重置字段的 429 返回 false
        for body in [
            r#"{"error":{"code":429,"message":"Resource has been exhausted","details":[{"retry_delay":"45s"}]}}"#,
            r#"{"error":{"code":429,"message":"Resource has been exhausted","details":[{"metadata":{"quota_reset_delay":"1m30s"}}]}}"#,
            r#"{"error":{"code":429,"message":"Resource has been exhausted","details":[{"metadata":{"quota_reset_time_stamp":"2099-01-01T00:00:00Z"}}]}}"#,
        ] {
            assert!(
                !is_waf_bare_429(429, body),
                "含 snake_case 配额退避字段不应被误判为 WAF 假性裸 429: {body}"
            );
        }

        // 2. explicit_quota_reset_at_ms / parse_retry_delay_ms / parse_reset_timestamp_ms / model_cooldown_ms
        assert_eq!(
            explicit_quota_reset_at_ms(r#"{"retry_delay":"45s"}"#, 10_000),
            Some(55_000)
        );
        assert_eq!(
            explicit_quota_reset_at_ms(r#"{"quota_reset_delay":"1m30s"}"#, 10_000),
            Some(100_000)
        );
        assert_eq!(
            explicit_quota_reset_at_ms(r#"{"retry_delay":{"seconds":75}}"#, 10_000),
            Some(85_000)
        );
        assert_eq!(
            explicit_quota_reset_at_ms(
                r#"{"quota_reset_time_stamp":"1970-01-01T00:00:12.345678Z"}"#,
                0
            ),
            Some(12_346)
        );
        assert_eq!(
            explicit_quota_reset_at_ms(r#"{"reset_time":"1970-01-01T00:01:00Z"}"#, 0),
            Some(60_000)
        );

        assert_eq!(
            parse_retry_delay_ms(r#"{"retry_delay":"45s"}"#),
            Some(45_000)
        );
        assert_eq!(
            parse_retry_delay_ms(r#"{"quota_reset_delay":"1m30s"}"#),
            Some(90_000)
        );
        assert_eq!(
            parse_retry_delay_ms(r#"{"error":{"details":[{"retry_delay":{"seconds":75}}]}}"#),
            Some(75_000)
        );
        assert_eq!(
            model_cooldown_ms(
                429,
                r#"{"error":{"code":429,"message":"Resource has been exhausted","details":[{"retry_delay":"45s"}]}}"#
            ),
            Some(45_000)
        );
        assert_eq!(
            model_cooldown_ms(
                429,
                r#"{"error":{"code":429,"message":"Resource has been exhausted","details":[{"metadata":{"quota_reset_delay":"1m30s"}}]}}"#
            ),
            Some(90_000)
        );
        assert_eq!(
            model_cooldown_ms(
                429,
                r#"{"error":{"code":429,"message":"Resource has been exhausted","details":[{"retry_delay":{"seconds":75}}]}}"#
            ),
            Some(75_000)
        );

        // 3. 空/非法 camelCase 自动回退 snake_case，且有效 JSON 下非法 camelCase 不得误扫后续字段数字
        assert_eq!(
            parse_retry_delay_ms(r#"{"retryDelay":"","retry_delay":"45s","code":429}"#),
            Some(45_000)
        );
        assert_eq!(
            parse_retry_delay_ms(
                r#"{"retryDelay":"not-a-duration","retry_delay":{"seconds":75},"code":429}"#
            ),
            Some(75_000)
        );
        assert_eq!(
            parse_retry_delay_ms(r#"{"retryDelay":"not-a-duration","code":429}"#),
            None
        );
        assert_eq!(
            parse_reset_timestamp_ms(
                r#"{"quotaResetTimeStamp":"","quota_reset_time_stamp":"1970-01-01T00:01:00Z"}"#
            ),
            Some(60_000)
        );
        assert_eq!(
            parse_reset_timestamp_ms(
                r#"{"quotaResetTimeStamp":"invalid","reset_time":"1970-01-01T00:02:00Z"}"#
            ),
            Some(120_000)
        );
        assert_eq!(
            explicit_quota_reset_at_ms(
                r#"{"retryDelay":"bad","retry_delay":"1m30s","code":429}"#,
                5_000
            ),
            Some(95_000)
        );
    }

    #[test]
    fn classifies_tos_violation_contact_support_variants_with_multiple_error_info() {
        for reason in [
            "TOS_VIOLATION_CONTACT_SUPPORT",
            "WORKSPACE_TOS_VIOLATION_CONTACT_SUPPORT",
        ] {
            let body = format!(
                r#"{{
                    "error": {{
                        "code": 403,
                        "message": "Permission denied",
                        "details": [
                            {{
                                "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                                "reason": "CONSUMER_SUSPENDED",
                                "metadata": {{"service": "cloudaicompanion.googleapis.com"}}
                            }},
                            {{
                                "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                                "reason": "{reason}",
                                "metadata": {{"appeal_url": "https://support.google.com/code/contact/appeal"}}
                            }}
                        ]
                    }}
                }}"#
            );
            assert_eq!(
                classify_403(&body),
                ForbiddenKind::TosViolation {
                    appeal_url: Some("https://support.google.com/code/contact/appeal".into())
                },
                "reason={reason}"
            );
        }
    }
}
