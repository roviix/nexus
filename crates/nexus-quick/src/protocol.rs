//! Amazon Quick 模式映射、AWS event-stream 帧编解码与用量窗口解析。

use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

pub const APP_VERSION: &str = "1.2.4660";
pub const SURFACE_TYPE: &str = "QUICK_WORK_DESKTOP_WINDOWS";
pub const SOCIAL_DISCOVERY_PROD: &str = "https://quick.aws.com/sn";
pub const SOCIAL_DATA_PLANE_PROD: &str =
    "https://cell001.dp.appintegrations.us-east-1.prod.plato.ai.aws.dev";
pub const SOCIAL_SCOPE_PROD: &str = "quicksight:read_write";

pub const ROUTE_PREFIXES: &[&str] = &["quick/", "aws-quick/"];
pub const AGENT_MODES: &[&str] = &["smart", "balanced", "fast", "advanced"];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuickStoredSession {
    pub jwt: String,
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: String,
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub client_secret: String,
    #[serde(default)]
    pub issuer_url: String,
    #[serde(default)]
    pub idc_region: String,
    #[serde(default)]
    pub tenant_url: String,
    #[serde(default)]
    pub ws_host: String,
    #[serde(default)]
    pub actor_arn: String,
    #[serde(default)]
    pub aws_account_id: String,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub usable_until: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct QuickQuotaWindow {
    pub label: String,
    pub used: f64,
    pub limit: f64,
    pub unit: String,
    pub used_percent: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_at: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct QuickUsageSnapshot {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trial_expires_at: Option<String>,
    pub windows: Vec<QuickQuotaWindow>,
}

#[derive(Debug, Clone)]
pub enum QuickWsEvent {
    Output(Value),
    StreamError { code: String, message: String },
}

pub fn all_static_model_ids() -> Vec<String> {
    AGENT_MODES.iter().map(|s| (*s).to_string()).collect()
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

pub fn mode_for_model(model: &str) -> &'static str {
    let bare = strip_route_prefix(model);
    let tail = bare
        .rsplit('/')
        .next()
        .unwrap_or(bare)
        .trim()
        .to_ascii_lowercase();
    match tail.as_str() {
        "fast" => "fast",
        "balanced" => "balanced",
        "advanced" => "advanced",
        _ => "smart",
    }
}

pub fn effort_for_request(effort: Option<&str>) -> Option<&'static str> {
    let v = effort?.trim().to_ascii_lowercase();
    match v.as_str() {
        "none" | "off" | "disabled" => Some("off"),
        "minimal" | "low" => Some("low"),
        "medium" | "med" => Some("medium"),
        "high" | "enabled" => Some("high"),
        "xhigh" | "max" => Some("max"),
        _ => None,
    }
}

pub fn wrap_raw_input_event(inner: &Value) -> Vec<u8> {
    let inner_str = serde_json::to_string(inner).unwrap_or_else(|_| "{}".into());
    let b64 = base64::engine::general_purpose::STANDARD.encode(inner_str.as_bytes());
    serde_json::to_vec(&serde_json::json!({
        "eventType": "rawInputEvent",
        "payload": { "payload": b64 }
    }))
    .unwrap_or_default()
}

/// 从字节累积缓冲中解析完整的 AWS event-stream 二进制帧并就地截断已消费前缀。
pub fn drain_aws_event_stream(buf: &mut Vec<u8>) -> Vec<QuickWsEvent> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    let n = buf.len();

    while pos + 16 <= n {
        let total_len =
            u32::from_be_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]]) as usize;
        if !(16..=16 * 1024 * 1024).contains(&total_len) {
            pos += 1;
            continue;
        }
        let prelude_crc =
            u32::from_be_bytes([buf[pos + 8], buf[pos + 9], buf[pos + 10], buf[pos + 11]]);
        if prelude_crc != crc32(&buf[pos..pos + 8]) {
            pos += 1;
            continue;
        }
        if pos + total_len > n {
            break;
        }
        let msg_crc_offset = pos + total_len - 4;
        let msg_crc = u32::from_be_bytes([
            buf[msg_crc_offset],
            buf[msg_crc_offset + 1],
            buf[msg_crc_offset + 2],
            buf[msg_crc_offset + 3],
        ]);
        if msg_crc != crc32(&buf[pos..msg_crc_offset]) {
            pos += 1;
            continue;
        }
        let headers_len =
            u32::from_be_bytes([buf[pos + 4], buf[pos + 5], buf[pos + 6], buf[pos + 7]]) as usize;
        let h_start = pos + 12;
        let h_end = h_start + headers_len;
        if h_end > pos + total_len - 4 {
            pos += total_len;
            continue;
        }

        let mut headers: HashMap<String, String> = HashMap::new();
        let mut j = h_start;
        while j < h_end {
            let name_len = buf[j] as usize;
            j += 1;
            if j + name_len >= h_end {
                break;
            }
            let name = String::from_utf8_lossy(&buf[j..j + name_len]).into_owned();
            j += name_len;
            let val_type = buf[j];
            j += 1;
            match val_type {
                0 => {
                    headers.insert(name, "true".into());
                }
                1 => {
                    headers.insert(name, "false".into());
                }
                2 => {
                    j += 1;
                }
                3 => {
                    j += 2;
                }
                4 => {
                    j += 4;
                }
                5 | 8 => {
                    j += 8;
                }
                6 | 7 => {
                    if j + 2 > h_end {
                        break;
                    }
                    let l = u16::from_be_bytes([buf[j], buf[j + 1]]) as usize;
                    j += 2;
                    if j + l > h_end {
                        break;
                    }
                    if val_type == 7 {
                        headers.insert(name, String::from_utf8_lossy(&buf[j..j + l]).into_owned());
                    }
                    j += l;
                }
                9 => {
                    j += 16;
                }
                _ => break,
            }
        }

        let payload = &buf[h_end..pos + total_len - 4];
        let msg_type = headers
            .get(":message-type")
            .map(String::as_str)
            .unwrap_or("");
        if msg_type == "error" || msg_type == "exception" {
            let code = headers
                .get(":error-code")
                .or_else(|| headers.get(":exception-type"))
                .cloned()
                .unwrap_or_else(|| "error".into());
            let message = headers
                .get(":error-message")
                .cloned()
                .unwrap_or_else(|| String::from_utf8_lossy(payload).chars().take(300).collect());
            out.push(QuickWsEvent::StreamError { code, message });
        } else if headers.get(":event-type").map(String::as_str) == Some("rawOutputEvent")
            && !payload.is_empty()
        {
            if let Ok(outer) = serde_json::from_slice::<Value>(payload) {
                if let Some(b64_str) = outer.get("payload").and_then(Value::as_str) {
                    if let Ok(inner_bytes) =
                        base64::engine::general_purpose::STANDARD.decode(b64_str)
                    {
                        if let Ok(evt) = serde_json::from_slice::<Value>(&inner_bytes) {
                            out.push(QuickWsEvent::Output(evt));
                        }
                    }
                }
            }
        }

        pos += total_len;
    }

    if pos > 0 {
        buf.drain(..pos);
    }
    out
}

/// 构造一帧标准 AWS event-stream `rawOutputEvent` 二进制帧（供离线集成测试模拟上游用）。
pub fn encode_aws_event_stream_frame(inner: &Value) -> Vec<u8> {
    let inner_str = serde_json::to_string(inner).unwrap_or_else(|_| "{}".into());
    let b64 = base64::engine::general_purpose::STANDARD.encode(inner_str.as_bytes());
    let payload = serde_json::to_vec(&serde_json::json!({ "payload": b64 })).unwrap_or_default();

    let mut headers = Vec::new();
    for (k, v) in [
        (":message-type", "event"),
        (":event-type", "rawOutputEvent"),
    ] {
        headers.push(k.len() as u8);
        headers.extend_from_slice(k.as_bytes());
        headers.push(7u8); // STRING
        headers.extend_from_slice(&(v.len() as u16).to_be_bytes());
        headers.extend_from_slice(v.as_bytes());
    }

    let total_len = (12 + headers.len() + payload.len() + 4) as u32;
    let headers_len = headers.len() as u32;
    let mut frame = Vec::with_capacity(total_len as usize);
    frame.extend_from_slice(&total_len.to_be_bytes());
    frame.extend_from_slice(&headers_len.to_be_bytes());
    frame.extend_from_slice(&crc32(&frame[..8]).to_be_bytes());
    frame.extend_from_slice(&headers);
    frame.extend_from_slice(&payload);
    let msg_crc = crc32(&frame);
    frame.extend_from_slice(&msg_crc.to_be_bytes());
    frame
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = 0xedb8_8320 ^ (crc >> 1);
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

fn round2(n: f64) -> f64 {
    (n * 100.0).round() / 100.0
}

fn num_of(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().filter(|f| f.is_finite()).unwrap_or(0.0),
        Some(Value::String(s)) => s
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|f| f.is_finite())
            .unwrap_or(0.0),
        _ => 0.0,
    }
}

pub fn format_plan_name(raw_type: Option<&str>) -> Option<String> {
    let t = raw_type?.trim().to_ascii_uppercase();
    if t.is_empty() {
        return None;
    }
    let trial = t.ends_with("_FREE_TRIAL");
    let stem = t.trim_end_matches("_FREE_TRIAL");
    let words: Vec<String> = stem
        .split('_')
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut chs = w.chars();
            match chs.next() {
                Some(first) => format!(
                    "{}{}",
                    first.to_ascii_uppercase(),
                    chs.as_str().to_ascii_lowercase()
                ),
                None => String::new(),
            }
        })
        .collect();
    if words.is_empty() {
        return None;
    }
    let joined = words.join(" ");
    Some(if trial {
        format!("{joined} (试用版)")
    } else {
        joined
    })
}

pub fn parse_entitlement_usage(resp: &Value) -> QuickUsageSnapshot {
    let mut windows = Vec::new();
    let mut seen = std::collections::HashSet::new();

    if let Some(list) = resp.get("entitlements").and_then(Value::as_array) {
        for item in list {
            let total_mins = num_of(item.get("numMinsProvisioned"));
            let avail_mins = num_of(item.get("numMinsAvailable"));
            let dedup_key = format!("{}|{}", total_mins as i64, avail_mins as i64);
            if !seen.insert(dedup_key) || total_mins <= 0.0 {
                continue;
            }
            let used_mins = (total_mins - avail_mins).max(0.0);
            let unit_type = item.get("unitType").and_then(Value::as_str).unwrap_or("");
            let label = match unit_type {
                "AUTOMATION_AGENT_HOUR_UNIT" => "月度代理时长",
                "RESEARCH_AGENT_HOUR_UNIT" => "深度研究时长",
                _ => "月度额度",
            };
            windows.push(QuickQuotaWindow {
                label: label.to_string(),
                used: round2(used_mins / 60.0),
                limit: round2(total_mins / 60.0),
                unit: "小时".to_string(),
                used_percent: round2(((used_mins / total_mins) * 100.0).clamp(0.0, 100.0)),
                reset_at: None,
            });
        }
    }

    let sub = resp.get("subscriptionMetadata").unwrap_or(&Value::Null);
    let plan = format_plan_name(sub.get("subscriptionType").and_then(Value::as_str));
    let trial = sub.get("freeTrialMetadata").unwrap_or(&Value::Null);
    let trial_expires_at = if trial
        .get("status")
        .and_then(Value::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("ACTIVE"))
    {
        let ms = num_of(trial.get("expiryDate")) as i64;
        if ms > 0 {
            let secs = if ms > 100_000_000_000 { ms / 1000 } else { ms };
            time::OffsetDateTime::from_unix_timestamp(secs)
                .ok()
                .and_then(|t| {
                    t.format(&time::format_description::well_known::Rfc3339)
                        .ok()
                })
        } else {
            None
        }
    } else {
        None
    };

    QuickUsageSnapshot {
        plan,
        trial_expires_at,
        windows,
    }
}

pub fn parse_profile_usage(body: &Value, into_snap: &mut QuickUsageSnapshot) {
    if into_snap.plan.is_none() {
        into_snap.plan = format_plan_name(
            body.get("subscription")
                .and_then(|s| s.get("subscription_type"))
                .and_then(Value::as_str),
        );
    }
    if let Some(sess) = body.get("session").and_then(Value::as_object) {
        let limit = num_of(sess.get("limit"));
        let used = num_of(sess.get("used"));
        if limit > 0.0 {
            let reset_at = sess
                .get("resets_at")
                .and_then(Value::as_i64)
                .and_then(|secs| time::OffsetDateTime::from_unix_timestamp(secs).ok())
                .and_then(|t| {
                    t.format(&time::format_description::well_known::Rfc3339)
                        .ok()
                });
            into_snap.windows.insert(
                0,
                QuickQuotaWindow {
                    label: "5 小时窗口".to_string(),
                    used: round2(used),
                    limit: round2(limit),
                    unit: "分钟".to_string(),
                    used_percent: round2(((used / limit) * 100.0).clamp(0.0, 100.0)),
                    reset_at,
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn encodes_and_drains_aws_event_stream_frames() {
        let mut buf = encode_aws_event_stream_frame(&json!({
            "type": "text_delta",
            "thread_id": "t1",
            "payload": { "delta": "hello quick" }
        }));
        let events = drain_aws_event_stream(&mut buf);
        assert!(buf.is_empty());
        assert_eq!(events.len(), 1);
        match &events[0] {
            QuickWsEvent::Output(v) => {
                assert_eq!(v["type"], "text_delta");
                assert_eq!(v["payload"]["delta"], "hello quick");
            }
            _ => panic!("expected Output"),
        }
    }
}
