//! WorkBuddy / CodeBuddy 协议常量、双区模型目录、请求头与推理参数兼容规则。

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub const ROUTE_PREFIXES: &[&str] = &["workbuddy/", "codebuddy/"];
pub const DOMESTIC_ENDPOINT: &str = "https://copilot.tencent.com";
pub const GLOBAL_ENDPOINT: &str = "https://www.workbuddy.ai";
pub const CHAT_PATH: &str = "/v2/chat/completions";
pub const PLUGIN_UA: &str = "Mozilla/5.0 (compatible; Genie-IDE/1.0)";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum WorkbuddyBackend {
    #[default]
    Domestic,
    Global,
}

impl WorkbuddyBackend {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "global" | "intl" | "international" | "workbuddy.ai" | "codebuddy.ai" => Self::Global,
            _ => Self::Domestic,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Domestic => "domestic",
            Self::Global => "global",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Domestic => "国内版",
            Self::Global => "国际版",
        }
    }

    pub fn default_endpoint(self) -> &'static str {
        match self {
            Self::Domestic => DOMESTIC_ENDPOINT,
            Self::Global => GLOBAL_ENDPOINT,
        }
    }
}

#[derive(Debug, Clone)]
pub struct WorkbuddyIdentity {
    pub backend: WorkbuddyBackend,
    pub endpoint: String,
    pub uid: Option<String>,
    pub enterprise_id: Option<String>,
    pub domain: Option<String>,
    pub machine_id: String,
}

#[derive(Debug, Clone, Copy)]
pub struct WorkbuddyModelSpec {
    pub id: &'static str,
    pub vendor: &'static str,
    pub vendor_label: &'static str,
    pub note: &'static str,
}

pub const DOMESTIC_MODELS: &[WorkbuddyModelSpec] = &[
    WorkbuddyModelSpec {
        id: "deepseek-v4-pro",
        vendor: "deepseek",
        vendor_label: "DeepSeek",
        note: "WorkBuddy 国内版 · 深度推理旗舰",
    },
    WorkbuddyModelSpec {
        id: "deepseek-v4.1-flash",
        vendor: "deepseek",
        vendor_label: "DeepSeek",
        note: "WorkBuddy 国内版 · 高速推理",
    },
    WorkbuddyModelSpec {
        id: "deepseek-v4-flash",
        vendor: "deepseek",
        vendor_label: "DeepSeek",
        note: "WorkBuddy 国内版 · 1M 上下文高速",
    },
    WorkbuddyModelSpec {
        id: "glm-5.3",
        vendor: "zhipu",
        vendor_label: "Z.ai",
        note: "WorkBuddy 国内版 · 智谱旗舰",
    },
    WorkbuddyModelSpec {
        id: "glm-5.3-flash",
        vendor: "zhipu",
        vendor_label: "Z.ai",
        note: "WorkBuddy 国内版 · 轻量高速",
    },
    WorkbuddyModelSpec {
        id: "glm-5.2",
        vendor: "zhipu",
        vendor_label: "Z.ai",
        note: "WorkBuddy 国内版 · 1M 长上下文",
    },
    WorkbuddyModelSpec {
        id: "glm-5v-turbo",
        vendor: "zhipu",
        vendor_label: "Z.ai",
        note: "WorkBuddy 国内版 · 原生多模态",
    },
    WorkbuddyModelSpec {
        id: "glm-5.1",
        vendor: "zhipu",
        vendor_label: "Z.ai",
        note: "WorkBuddy 国内版 · 日常均衡",
    },
    WorkbuddyModelSpec {
        id: "kimi-k3-1",
        vendor: "moonshot",
        vendor_label: "Moonshot",
        note: "WorkBuddy 国内版 · Kimi K3.1",
    },
    WorkbuddyModelSpec {
        id: "kimi-k2.7",
        vendor: "moonshot",
        vendor_label: "Moonshot",
        note: "WorkBuddy 国内版 · Kimi K2.7",
    },
    WorkbuddyModelSpec {
        id: "hy4-preview",
        vendor: "other",
        vendor_label: "Tencent",
        note: "WorkBuddy 国内版 · 混元 4 预览",
    },
    WorkbuddyModelSpec {
        id: "hy4-preview-f",
        vendor: "other",
        vendor_label: "Tencent",
        note: "WorkBuddy 国内版 · 混元 4 高速预览",
    },
    WorkbuddyModelSpec {
        id: "kimi-k3",
        vendor: "moonshot",
        vendor_label: "Moonshot",
        note: "WorkBuddy 国内版 · Kimi K3",
    },
    WorkbuddyModelSpec {
        id: "hy3",
        vendor: "other",
        vendor_label: "Tencent",
        note: "WorkBuddy 国内版 · 混元思考模型",
    },
    WorkbuddyModelSpec {
        id: "minimax-m3",
        vendor: "minimax",
        vendor_label: "MiniMax",
        note: "WorkBuddy 国内版 · MiniMax M3",
    },
    WorkbuddyModelSpec {
        id: "auto",
        vendor: "other",
        vendor_label: "WorkBuddy",
        note: "WorkBuddy 国内版 · 自动匹配模型",
    },
];

pub const GLOBAL_MODELS: &[WorkbuddyModelSpec] = &[
    WorkbuddyModelSpec {
        id: "claude-4.0",
        vendor: "anthropic",
        vendor_label: "Anthropic",
        note: "WorkBuddy 国际版 · Claude 4.0 Sonnet",
    },
    WorkbuddyModelSpec {
        id: "claude-3.7",
        vendor: "anthropic",
        vendor_label: "Anthropic",
        note: "WorkBuddy 国际版 · Claude 3.7 Sonnet",
    },
    WorkbuddyModelSpec {
        id: "gpt-6-astra",
        vendor: "openai",
        vendor_label: "OpenAI",
        note: "WorkBuddy 国际版 · GPT-6 Astra",
    },
    WorkbuddyModelSpec {
        id: "gpt-5.6-sol",
        vendor: "openai",
        vendor_label: "OpenAI",
        note: "WorkBuddy 国际版 · GPT-5.6 Sol",
    },
    WorkbuddyModelSpec {
        id: "gpt-5",
        vendor: "openai",
        vendor_label: "OpenAI",
        note: "WorkBuddy 国际版 · GPT-5",
    },
    WorkbuddyModelSpec {
        id: "gpt-5-mini",
        vendor: "openai",
        vendor_label: "OpenAI",
        note: "WorkBuddy 国际版 · GPT-5 Mini",
    },
    WorkbuddyModelSpec {
        id: "gemini-3.5-flash",
        vendor: "google",
        vendor_label: "Google",
        note: "WorkBuddy 国际版 · Gemini 3.5 Flash",
    },
    WorkbuddyModelSpec {
        id: "gemini-2.5-pro",
        vendor: "google",
        vendor_label: "Google",
        note: "WorkBuddy 国际版 · Gemini 2.5 Pro",
    },
    WorkbuddyModelSpec {
        id: "gemini-2.5-flash",
        vendor: "google",
        vendor_label: "Google",
        note: "WorkBuddy 国际版 · Gemini 2.5 Flash",
    },
    WorkbuddyModelSpec {
        id: "deepseek-v4.1-flash",
        vendor: "deepseek",
        vendor_label: "DeepSeek",
        note: "WorkBuddy 国际版 · DeepSeek V4.1 Flash",
    },
    WorkbuddyModelSpec {
        id: "glm-5.3",
        vendor: "zhipu",
        vendor_label: "Z.ai",
        note: "WorkBuddy 国际版 · GLM-5.3",
    },
    WorkbuddyModelSpec {
        id: "kimi-k3",
        vendor: "moonshot",
        vendor_label: "Moonshot",
        note: "WorkBuddy 国际版 · Kimi K3",
    },
    WorkbuddyModelSpec {
        id: "hy4-preview-f",
        vendor: "other",
        vendor_label: "Tencent",
        note: "WorkBuddy 国际版 · Hunyuan 4",
    },
    WorkbuddyModelSpec {
        id: "auto-chat",
        vendor: "other",
        vendor_label: "WorkBuddy",
        note: "WorkBuddy 国际版 · 自动选择",
    },
];

pub fn catalog_for_backend(backend: WorkbuddyBackend) -> Vec<String> {
    let list = match backend {
        WorkbuddyBackend::Domestic => DOMESTIC_MODELS,
        WorkbuddyBackend::Global => GLOBAL_MODELS,
    };
    list.iter().map(|m| m.id.to_string()).collect()
}

pub fn all_static_model_ids() -> Vec<String> {
    let mut out = Vec::new();
    for m in DOMESTIC_MODELS.iter().chain(GLOBAL_MODELS.iter()) {
        if !out.iter().any(|x: &String| x.eq_ignore_ascii_case(m.id)) {
            out.push(m.id.to_string());
        }
    }
    out
}

pub fn find_static_spec(model_id: &str) -> Option<&'static WorkbuddyModelSpec> {
    let clean = strip_route_prefix(model_id);
    DOMESTIC_MODELS
        .iter()
        .chain(GLOBAL_MODELS.iter())
        .find(|m| m.id.eq_ignore_ascii_case(clean))
}

pub fn strip_route_prefix(raw: &str) -> &str {
    let trimmed = raw.trim();
    for p in ROUTE_PREFIXES {
        if trimmed.len() >= p.len() && trimmed[..p.len()].eq_ignore_ascii_case(p) {
            return &trimmed[p.len()..];
        }
    }
    trimmed
}

pub fn owns_model(base_model: &str, dynamic_ids: &[String]) -> bool {
    let clean = strip_route_prefix(base_model);
    if clean.is_empty() {
        return false;
    }
    find_static_spec(clean).is_some() || dynamic_ids.iter().any(|m| m.eq_ignore_ascii_case(clean))
}

/// 判断是否为 WorkBuddy 官方个人密钥（`/profile/keys` 创建的 `ck_` / `pt_` 前缀钥匙）。
pub fn is_personal_api_key(raw: &str) -> bool {
    let t = raw.trim();
    t.starts_with("ck_") || t.starts_with("pt_")
}

/// 个人密钥对应的固定匿名用户标识：`anonymous_` + 末尾 8 位字符。
pub fn anonymous_uid_for_key(key: &str) -> String {
    let k = key.trim();
    let count = k.chars().count();
    let tail: String = k.chars().skip(count.saturating_sub(8)).collect();
    format!("anonymous_{tail}")
}

/// 解析 `/console/enterprises/personal/models`（国内版）或 `/v3/config`（国际版 / 个人密钥）返回的 CLI 可用模型列表。
pub fn parse_catalog_response(doc: &Value) -> Option<Vec<String>> {
    if doc.get("code").and_then(Value::as_i64).unwrap_or(0) != 0 {
        return None;
    }
    let data = doc.get("data").filter(|v| v.is_object()).unwrap_or(doc);
    let agents = data.get("agents")?.as_array()?;
    let models = data.get("models")?.as_array()?;
    let cli_ids = agents
        .iter()
        .find(|a| a.get("name").and_then(Value::as_str) == Some("cli"))
        .and_then(|a| a.get("models"))
        .and_then(Value::as_array)?;

    let mut valid_set = Vec::new();
    let mut custom_ids = Vec::new();
    for item in models {
        if item.get("disabled") == Some(&Value::Bool(true)) {
            continue;
        }
        let Some(id) = item
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if id.starts_with("custom:") {
            custom_ids.push(id.to_string());
            continue;
        }
        let inp = item
            .get("maxInputTokens")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let out = item
            .get("maxOutputTokens")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if inp > 0 && out > 0 {
            valid_set.push(id.to_string());
        }
    }

    let mut out = Vec::new();
    for id_val in cli_ids {
        if let Some(id) = id_val.as_str() {
            if valid_set.iter().any(|v| v == id) && !out.iter().any(|x| x == id) {
                out.push(id.to_string());
            }
        }
    }
    for cid in custom_ids {
        if !out.iter().any(|x| x == &cid) {
            out.push(cid);
        }
    }
    (!out.is_empty()).then_some(out)
}

const EFFORT_ORDER: &[&str] = &["off", "minimal", "low", "medium", "high", "xhigh", "max"];

fn supported_efforts(backend: WorkbuddyBackend, model: &str) -> &'static [&'static str] {
    let m = model.trim().to_ascii_lowercase();
    match backend {
        WorkbuddyBackend::Domestic => match m.as_str() {
            "deepseek-v4-flash" | "deepseek-v4.1-flash" | "glm-5.3" | "glm-5.3-flash" => {
                &["low", "high", "max"]
            }
            "deepseek-v4-pro" => &["low", "high", "xhigh"],
            "hy4-preview" | "hy4-preview-x" => &["high"],
            "hy3" | "hy3-x" => &["low", "high"],
            "glm-5.2" => &["high", "xhigh"],
            "glm-5.1" | "glm-5v-turbo" | "kimi-k3-1" | "kimi-k2.7" | "kimi-k2.6" | "minimax-m3" => {
                &["medium"]
            }
            _ => &[],
        },
        WorkbuddyBackend::Global => match m.as_str() {
            "gpt-6-astra" | "gpt-5.6-sol" | "gpt-5.6-terra" | "gpt-5.6-luna" => {
                &["low", "medium", "high", "xhigh", "max"]
            }
            "gpt-5.5" | "gpt-5.4" => &["low", "medium", "high", "xhigh"],
            "glm-5.3" => &["low", "high", "max"],
            "glm-5.2" => &["high", "xhigh"],
            "hy3" => &["low", "high"],
            "deepseek-v4.1-flash" | "hy4-preview-f" | "primary-model" => &["high"],
            "gpt-5.3-codex" | "gemini-3.5-flash" | "kimi-k3" | "kimi-k2.6" | "fast-model"
            | "balanced-model" => &["medium"],
            _ => &[],
        },
    }
}

fn clamp_effort(requested: &str, allowed: &[&'static str]) -> Option<&'static str> {
    if allowed.is_empty() {
        return None;
    }
    let req_rank = EFFORT_ORDER
        .iter()
        .position(|e| e.eq_ignore_ascii_case(requested.trim()))?;
    let mut best_le: Option<(usize, &'static str)> = None;
    let mut min_allowed: Option<(usize, &'static str)> = None;
    for &cand in allowed {
        if let Some(r) = EFFORT_ORDER.iter().position(|e| *e == cand) {
            if r <= req_rank && best_le.is_none_or(|(br, _)| r > br) {
                best_le = Some((r, cand));
            }
            if min_allowed.is_none_or(|(mr, _)| r < mr) {
                min_allowed = Some((r, cand));
            }
        }
    }
    best_le.or(min_allowed).map(|(_, s)| s)
}

/// 按 WorkBuddy / CodeBuddy 网关要求规范化 `/v2/chat/completions` 请求体：
/// 1. `developer` → `system` 角色转换（防止 11128 错误）；
/// 2. DeepSeek 模型开启 `thinking`、收敛合法的 `reasoning_effort` 档位并补齐历史 `reasoning_content`；
/// 3. 注入 `prompt_cache_key`，国际版首条非 system 时补默认 system 消息。
pub fn normalize_workbuddy_body(
    body: &mut Value,
    identity: &WorkbuddyIdentity,
    conversation_id: &str,
) {
    if let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) {
        for m in messages.iter_mut() {
            if m.get("role").and_then(Value::as_str) == Some("developer") {
                m["role"] = json!("system");
            }
        }
        let first_is_sys = messages
            .first()
            .and_then(|m| m.get("role"))
            .and_then(Value::as_str)
            == Some("system");
        if !first_is_sys {
            messages.insert(
                0,
                json!({ "role": "system", "content": "You are a helpful assistant." }),
            );
        }
    }

    let model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let allowed = supported_efforts(identity.backend, &model);
    if model.to_ascii_lowercase().starts_with("deepseek") {
        let thinking_disabled = body
            .pointer("/thinking/type")
            .and_then(Value::as_str)
            .is_some_and(|t| t.eq_ignore_ascii_case("disabled"));
        if thinking_disabled {
            if let Some(obj) = body.as_object_mut() {
                obj.remove("reasoning_effort");
                obj.remove("reasoningEffort");
            }
        } else {
            if body.get("thinking").is_none() {
                body["thinking"] = json!({ "type": "enabled" });
            }
            let current_eff = body
                .get("reasoning_effort")
                .and_then(Value::as_str)
                .unwrap_or("high")
                .to_string();
            let final_eff = clamp_effort(&current_eff, allowed).unwrap_or("high");
            body["reasoning_effort"] = json!(final_eff);
        }

        if let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) {
            for m in messages.iter_mut() {
                if m.get("role").and_then(Value::as_str) == Some("assistant") {
                    if let Some(obj) = m.as_object_mut() {
                        if !obj.contains_key("reasoning_content") {
                            let r = obj
                                .get("reasoning")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            obj.insert("reasoning_content".into(), Value::String(r));
                        }
                    }
                }
            }
        }
    } else if let Some(req_eff) = body
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .map(str::to_string)
    {
        if let Some(clamped) = clamp_effort(&req_eff, allowed) {
            body["reasoning_effort"] = json!(clamped);
        } else if allowed.is_empty() {
            if let Some(obj) = body.as_object_mut() {
                obj.remove("reasoning_effort");
            }
        }
    }

    let uid = identity.uid.as_deref().unwrap_or("");
    let cache_suffix = format!(
        "{:x}",
        Sha256::digest(format!("{uid}|{conversation_id}").as_bytes())
    );
    let uid_head: String = uid.chars().take(8).collect();
    let cache_key = format!(
        "wb2a-{}-{}",
        if uid_head.is_empty() { "-" } else { &uid_head },
        &cache_suffix[..16]
    );
    if body
        .get("prompt_cache_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_none()
    {
        body["prompt_cache_key"] = json!(cache_key);
    }
    body["stream"] = json!(true);
    if body.get("stream_options").is_none() {
        body["stream_options"] = json!({ "include_usage": true });
    }
}

pub fn build_chat_headers(
    identity: &WorkbuddyIdentity,
    access_token: &str,
    conversation_id: &str,
) -> Vec<(String, String)> {
    let (version, product, origin, lang) = match identity.backend {
        WorkbuddyBackend::Global => ("5.9.3", "workbuddy-ai", "https://www.workbuddy.ai", "en-US"),
        WorkbuddyBackend::Domestic => ("5.9.3", "WorkBuddy", "https://www.codebuddy.cn", "zh-CN"),
    };
    let ua = format!("WorkBuddy/{version} {product}/{version} CLI/2.165.0");
    let conv = if conversation_id.trim().is_empty() {
        uuid::Uuid::new_v4().simple().to_string()
    } else {
        conversation_id.trim().to_string()
    };
    let req_hash = format!("{:x}", Sha256::digest(format!("session|{conv}").as_bytes()));
    let request_id = req_hash[..32].to_string();
    let message_id = uuid::Uuid::new_v4().simple().to_string();
    let token_clean = access_token.trim();
    let key_mode = is_personal_api_key(token_clean)
        || identity
            .uid
            .as_deref()
            .is_some_and(|u| u.starts_with("anonymous_"));

    let mut headers = vec![
        ("User-Agent".into(), ua),
        ("Content-Type".into(), "application/json".into()),
        (
            "Accept".into(),
            "application/json, text/event-stream".into(),
        ),
        ("Accept-Language".into(), lang.into()),
        ("Origin".into(), origin.into()),
        ("Referer".into(), format!("{origin}/")),
        ("X-CodeBuddy-Request".into(), "1".into()),
        ("X-IDE-Type".into(), "WorkBuddy".into()),
        ("X-IDE-Name".into(), "WorkBuddy".into()),
        ("X-IDE-Version".into(), version.into()),
        ("X-Agent-Intent".into(), "craft".into()),
        ("X-Agent-Purpose".into(), "conversation".into()),
        ("X-Agent-Type".into(), "main".into()),
        ("X-Agent-Runtime".into(), "local-agent".into()),
        ("X-Requested-With".into(), "XMLHttpRequest".into()),
        ("X-Product".into(), "SaaS".into()),
        ("Authorization".into(), format!("Bearer {token_clean}")),
        ("X-Conversation-ID".into(), conv),
        ("X-Conversation-Request-ID".into(), request_id.clone()),
        ("X-Conversation-Message-ID".into(), message_id.clone()),
        ("X-Request-ID".into(), message_id.clone()),
        ("X-Root-Request-ID".into(), request_id.clone()),
        ("X-Trace-ID".into(), request_id.clone()),
        ("X-B3-TraceId".into(), request_id),
        ("X-B3-SpanId".into(), message_id[..16].to_string()),
        ("X-B3-Sampled".into(), "1".into()),
    ];

    if key_mode {
        headers.push(("X-API-Key".into(), token_clean.to_string()));
        let uid = identity
            .uid
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| anonymous_uid_for_key(token_clean));
        headers.push(("X-User-Id".into(), uid));
        return headers;
    }

    if let Some(uid) = identity.uid.as_deref().filter(|s| !s.is_empty()) {
        headers.push(("X-User-Id".into(), uid.to_string()));
    } else {
        headers.push(("X-No-User-Id".into(), "1".into()));
    }

    if let Some(ent) = identity.enterprise_id.as_deref().filter(|s| !s.is_empty()) {
        headers.push(("X-Enterprise-Id".into(), ent.to_string()));
        headers.push(("X-Tenant-Id".into(), ent.to_string()));
    } else {
        headers.push(("X-No-Enterprise-Id".into(), "1".into()));
    }

    if let Some(dom) = identity.domain.as_deref().filter(|s| !s.is_empty()) {
        headers.push(("X-Domain".into(), dom.to_string()));
    } else {
        headers.push(("X-No-Department-Info".into(), "1".into()));
    }

    headers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_deepseek_and_developer_role_for_workbuddy() {
        let id = WorkbuddyIdentity {
            backend: WorkbuddyBackend::Domestic,
            endpoint: DOMESTIC_ENDPOINT.into(),
            uid: Some("u_123456789".into()),
            enterprise_id: None,
            domain: Some("copilot.tencent.com".into()),
            machine_id: "m1".into(),
        };
        let mut body = json!({
            "model": "deepseek-v4-pro",
            "reasoning_effort": "max",
            "messages": [
                { "role": "developer", "content": "sys" },
                { "role": "user", "content": "hi" },
                { "role": "assistant", "content": "", "tool_calls": [{ "id": "c1" }] }
            ]
        });
        normalize_workbuddy_body(&mut body, &id, "conv-1");
        assert_eq!(body["messages"][0]["role"], "system");
        // deepseek-v4-pro 国内版最高支持 xhigh，`max` 自动收敛到 `xhigh` 避免上游 400
        assert_eq!(body["reasoning_effort"], "xhigh");
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["messages"][2]["reasoning_content"], "");
        assert!(body["prompt_cache_key"]
            .as_str()
            .unwrap()
            .starts_with("wb2a-u_123456-"));
    }

    #[test]
    fn parses_cli_catalog_response() {
        let doc = json!({
            "code": 0,
            "data": {
                "agents": [{ "name": "cli", "models": ["glm-5.3", "deepseek-v4-pro", "disabled-m"] }],
                "models": [
                    { "id": "deepseek-v4-pro", "maxInputTokens": 200000, "maxOutputTokens": 32000 },
                    { "id": "glm-5.3", "maxInputTokens": 200000, "maxOutputTokens": 64000 },
                    { "id": "disabled-m", "disabled": true, "maxInputTokens": 1000, "maxOutputTokens": 1000 }
                ]
            }
        });
        let parsed = parse_catalog_response(&doc).unwrap();
        assert_eq!(parsed, vec!["glm-5.3", "deepseek-v4-pro"]);
    }

    #[test]
    fn personal_api_key_sets_x_api_key_and_anonymous_uid_without_domain() {
        assert!(is_personal_api_key("ck_1234567890abcdef"));
        assert!(is_personal_api_key("pt_abcdef98765432"));
        let uid = anonymous_uid_for_key("ck_1234567890abcdef");
        assert_eq!(uid, "anonymous_90abcdef");

        let id = WorkbuddyIdentity {
            backend: WorkbuddyBackend::Domestic,
            endpoint: DOMESTIC_ENDPOINT.into(),
            uid: Some(uid),
            enterprise_id: Some("ignored".into()),
            domain: Some("copilot.tencent.com".into()),
            machine_id: "m1".into(),
        };
        let headers = build_chat_headers(&id, "ck_1234567890abcdef", "c1");
        assert!(headers
            .iter()
            .any(|(k, v)| k == "X-API-Key" && v == "ck_1234567890abcdef"));
        assert!(headers
            .iter()
            .any(|(k, v)| k == "X-User-Id" && v == "anonymous_90abcdef"));
        assert!(!headers.iter().any(|(k, _)| k == "X-Domain"));
        assert!(!headers.iter().any(|(k, _)| k == "X-Enterprise-Id"));
    }
}
