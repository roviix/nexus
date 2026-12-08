//! 供应商的出站：按它的方言发请求，把回来的东西收成增量。
//!
//! 两条路：
//!
//! - **原样转发**：客户端和供应商讲同一种方言（Claude Code → Anthropic 格式的供应商、
//!   OpenCode → OpenAI Chat 的供应商）。请求体原封不动只换模型名，回来的 SSE 一帧不改地写回去。
//!   中间表示装不下的东西——`cache_control`、带签名的 thinking 块、`anthropic-beta` 头——
//!   只有这样才不丢；丢了就是缓存不命中、多轮思考 400。
//! - **翻译**：方言不一样（Claude Code → 只讲 Chat 的国产中转）。入站层已经收成
//!   [`ChatRequest`]，这里按供应商的方言写回去，流式增量收成 [`Delta`]。

use crate::error::{UpstreamError, UpstreamKind};
use crate::inbound::Dialect;
use crate::normalized::{
    is_valid_anthropic_signature, ChatRequest, Completion, Delta, FinishReason, ImageInput,
    InputBasis, Message, RawInbound, Role, Sampling, ToolCall, ToolChoice, ToolDef, ToolResult,
    Usage,
};
use crate::sse::SseDecoder;
use nexus_claude::fingerprint::{self, ToolMap};
use nexus_claude::transport;
use nexus_store::key_providers::{self, ApiFormat, AuthField, Endpoint};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Claude 订阅号（OAuth / setup-token）出站时要按官方 CLI 补指纹。
#[derive(Debug, Clone)]
pub struct ClaudeOauthTune {
    pub account_ref: String,
    pub native: bool,
    pub requested_betas: Vec<String>,
    pub wants_1m: bool,
}

/// 这一次打哪家、用哪个模型。`api_key` 是秘密，不进 Debug。
pub struct Target {
    pub name: String,
    pub base_url: String,
    pub api_key: String,
    pub format: ApiFormat,
    pub auth: AuthField,
    /// 发给上游的模型名（已去掉 `provider/` 前缀和 `[1m]`）。
    pub upstream_model: String,
    /// 协议头。OAuth 号要带 `anthropic-beta: oauth-2025-04-20`，和客户端自己的 beta 合并。
    pub extra_headers: Vec<(String, String)>,
    /// 只有 Claude 订阅通道填。供应商通道保持 `None`，请求体不动。
    pub claude_oauth: Option<ClaudeOauthTune>,
}

impl std::fmt::Debug for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Target")
            .field("name", &self.name)
            .field("base_url", &self.base_url)
            .field("format", &self.format)
            .field("upstream_model", &self.upstream_model)
            .field("claude_oauth", &self.claude_oauth)
            .finish()
    }
}

/// 供应商方言对应的入站方言。两边一致才原样转发。
pub fn dialect_of(format: ApiFormat) -> Dialect {
    match format {
        ApiFormat::Anthropic => Dialect::AnthropicMessages,
        ApiFormat::OpenaiChat => Dialect::OpenAiChat,
        ApiFormat::OpenaiResponses => Dialect::OpenAiResponses,
        ApiFormat::Gemini => Dialect::GoogleGemini,
    }
}

fn has_passthrough_payload(body: &Value) -> bool {
    body.get("messages").is_some() || body.get("input").is_some() || body.get("contents").is_some()
}

/// 这次会不会原样转发（给账本和界面说清楚走的是哪条路）。
pub fn is_passthrough(target: &Target, request: &ChatRequest) -> bool {
    request.raw_inbound.as_ref().is_some_and(|raw| {
        raw.dialect == dialect_of(target.format) && has_passthrough_payload(&raw.body)
    })
}

pub async fn execute(
    target: &Target,
    request: &ChatRequest,
    on_delta: &mut (dyn FnMut(Delta) + Send),
) -> Result<Completion, UpstreamError> {
    match &request.raw_inbound {
        Some(raw)
            if raw.dialect == dialect_of(target.format) && has_passthrough_payload(&raw.body) =>
        {
            passthrough(target, raw, on_delta).await
        }
        _ => translate(target, request, on_delta).await,
    }
}

/// 清洗发往 Anthropic / Claude 上游请求体里的历史 `thinking` 块签名。
///
/// 会话中途从 ChatGPT / Grok / ZCode / Qoder / Antigravity 切到 Claude 或 Anthropic 供应商时，
/// 历史 assistant 消息里的 `thinking` 块带的是 SHA-256 占位符或谷歌包装签名，原样发给 Anthropic
/// 必报 `400 Invalid signature in thinking block`。
///
/// 规则：
/// - 签名有效（`is_valid_anthropic_signature`）的 `thinking` 块原样保留；
/// - 签名缺失、为空、占位符或非 Anthropic 签名的 `thinking` 块：
///   - 若该条 assistant 消息还有其他非空块（`text`、`tool_use`、有效 `thinking`、`redacted_thinking`），直接省去无效 `thinking` 块；
///   - 若无效 `thinking` 是该轮唯一内容，则降级成普通文本 `{"type": "text", "text": "<thinking>\n...\n</thinking>"}`。
pub fn sanitize_anthropic_thinking_blocks(body: &mut Value) {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    for msg in messages {
        if msg.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(blocks) = msg.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        let is_bad_thinking = |b: &Value| -> bool {
            if b.get("type").and_then(Value::as_str) != Some("thinking") {
                return false;
            }
            let text = b.get("thinking").and_then(Value::as_str).unwrap_or("");
            let sig = b.get("signature").and_then(Value::as_str).unwrap_or("");
            !is_valid_anthropic_signature(text, sig)
        };
        if !blocks.iter().any(&is_bad_thinking) {
            continue;
        }
        let has_other_substantive = blocks.iter().any(|b| {
            if is_bad_thinking(b) {
                return false;
            }
            match b.get("type").and_then(Value::as_str) {
                Some("text") => b
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|t| !t.trim().is_empty()),
                Some("thinking") => true,
                Some("redacted_thinking") => b
                    .get("data")
                    .and_then(Value::as_str)
                    .is_some_and(|d| !d.trim().is_empty()),
                Some(_) => true,
                None => false,
            }
        });
        if has_other_substantive {
            blocks.retain(|b| !is_bad_thinking(b));
        } else {
            let joined = blocks
                .iter()
                .filter(|b| is_bad_thinking(b))
                .filter_map(|b| b.get("thinking").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n");
            let fallback_text = if joined.is_empty() {
                " ".to_string()
            } else {
                format!("<thinking>\n{joined}\n</thinking>")
            };
            *blocks = vec![json!({ "type": "text", "text": fallback_text })];
        }
    }
}

fn extract_url_host(base_url: &str) -> String {
    let trimmed = base_url.trim();
    let after_scheme = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(trimmed);
    let host_port = after_scheme.split('/').next().unwrap_or(after_scheme);
    host_port
        .split(':')
        .next()
        .unwrap_or(host_port)
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

fn is_official_anthropic_host(base_url: &str) -> bool {
    let host = extract_url_host(base_url);
    host == "api.anthropic.com" || host.ends_with(".anthropic.com") || host.ends_with(".claude.ai")
}

fn is_claude_family_model(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    let leaf = lower.rsplit('/').next().unwrap_or(&lower);
    leaf.starts_with("claude") || leaf.contains("claude-")
}

fn expects_claude_thinking_signature(target: &Target) -> bool {
    target.claude_oauth.is_some()
        || is_official_anthropic_host(&target.base_url)
        || is_claude_family_model(&target.upstream_model)
}

/// 清洗非 Claude 国产兼容端点（DeepSeek `/anthropic`、Kimi `/coding`、MiniMax、智谱、百炼、方舟等）
/// 的 `thinking` / `redacted_thinking` 块：
/// - 保留无签名或非 Anthropic 签名的 `thinking` 正文，剥除空/异构 `signature`；
/// - 剥除 Anthropic 专有的加密 `redacted_thinking`；
/// - 当本轮启用了 `thinking` 时，为历史含 `tool_use` 但缺 `thinking` 的 `assistant` 消息补空思考块，
///   防止 DeepSeek `/anthropic` 与 Kimi `/coding` 报 `Missing thinking block` 400。
fn sanitize_non_claude_anthropic_thinking_blocks(body: &mut Value) {
    let thinking_enabled = body
        .pointer("/thinking/type")
        .and_then(Value::as_str)
        .is_some_and(|t| t.eq_ignore_ascii_case("enabled") || t.eq_ignore_ascii_case("adaptive"));
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    for msg in messages {
        if msg.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(blocks) = msg.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        blocks.retain(|b| b.get("type").and_then(Value::as_str) != Some("redacted_thinking"));
        for b in blocks.iter_mut() {
            if b.get("type").and_then(Value::as_str) == Some("thinking") {
                if let Some(obj) = b.as_object_mut() {
                    let text = obj
                        .get("thinking")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let sig = obj
                        .get("signature")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    if sig.is_empty() || !is_valid_anthropic_signature(&text, &sig) {
                        obj.remove("signature");
                    }
                    if text.is_empty() {
                        obj.insert("thinking".into(), json!(" "));
                    }
                }
            }
        }
        let has_tool_use = blocks
            .iter()
            .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"));
        let has_thinking = blocks
            .iter()
            .any(|b| b.get("type").and_then(Value::as_str) == Some("thinking"));
        if thinking_enabled && has_tool_use && !has_thinking {
            blocks.insert(0, json!({ "type": "thinking", "thinking": " " }));
        }
        if blocks.is_empty() {
            blocks.push(json!({ "type": "text", "text": " " }));
        }
    }
}

/// 统一规整 Anthropic 格式请求体：按目标端点清洗思考签名、去空文本块、处理强制工具调用与首条角色约束。
fn normalize_anthropic_request_body(body: &mut Value, target: &Target) {
    let forces_tool = body
        .pointer("/tool_choice/type")
        .and_then(Value::as_str)
        .is_some_and(|t| t == "any" || t == "tool");
    let thinking_on_initial = body
        .pointer("/thinking/type")
        .and_then(Value::as_str)
        .is_some_and(|t| t.eq_ignore_ascii_case("enabled") || t.eq_ignore_ascii_case("adaptive"));
    if forces_tool && thinking_on_initial {
        if let Some(obj) = body.as_object_mut() {
            obj.remove("thinking");
        }
    }
    if expects_claude_thinking_signature(target) {
        sanitize_anthropic_thinking_blocks(body);
        nexus_claude::cch::normalize_cache_control_ttl_order(body);
    } else {
        sanitize_non_claude_anthropic_thinking_blocks(body);
    }
    if let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) {
        for msg in messages.iter_mut() {
            if let Some(blocks) = msg.get_mut("content").and_then(Value::as_array_mut) {
                if blocks.len() > 1 {
                    blocks.retain(|b| {
                        !(b.get("type").and_then(Value::as_str) == Some("text")
                            && b.get("text")
                                .and_then(Value::as_str)
                                .is_some_and(str::is_empty))
                    });
                }
                if blocks.is_empty() {
                    blocks.push(json!({ "type": "text", "text": " " }));
                }
            }
        }
        if messages
            .first()
            .and_then(|m| m.get("role"))
            .and_then(Value::as_str)
            == Some("assistant")
        {
            messages.insert(0, json!({ "role": "user", "content": "Continue." }));
        }
    }
    let thinking_on = body
        .pointer("/thinking/type")
        .and_then(Value::as_str)
        .is_some_and(|t| t.eq_ignore_ascii_case("enabled") || t.eq_ignore_ascii_case("adaptive"));
    normalize_kimi_sampling(body, &target.upstream_model, thinking_on);
}

/// 判断目标地址是否是 OpenAI 官方 `api.openai.com`。
///
/// 非官方主机（腾讯 CodeBuddy / WorkBuddy、DeepSeek、智谱、月之暗面、阿里云百炼及各类中转）
/// 普遍把 `role: "developer"` 拒成 400（如 CodeBuddy 11128），并在多轮推理工具调用时要求历史
/// `assistant` 消息显式带 `reasoning_content`。
fn is_official_openai_host(base_url: &str) -> bool {
    let host = extract_url_host(base_url);
    host == "api.openai.com" || host.ends_with(".openai.com")
}

/// 将非 OpenAI 官方主机不支持的 `role: "developer"` 原位改写为 `"system"`，保持消息顺序与工具组不变。
pub fn adapt_openai_developer_roles(body: &mut Value) {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    for msg in messages {
        if msg.get("role").and_then(Value::as_str) == Some("developer") {
            msg["role"] = json!("system");
        }
    }
}

fn is_kimi_locked_sampling_model(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    let leaf = lower.rsplit('/').next().unwrap_or(&lower);
    leaf.starts_with("kimi-k2.5")
        || leaf.starts_with("kimi-k2.6")
        || leaf.starts_with("kimi-k2.7")
        || leaf.starts_with("kimi-k3")
        || leaf == "kimi-for-coding"
        || leaf == "k3"
        || leaf.starts_with("k3-")
        || leaf.starts_with("k3.")
        || leaf.starts_with("k3d")
        || leaf.starts_with("k2d")
}

/// Kimi K2.5 / K3 / Coding 系列模型锁定采样参数（思考态仅允许 temperature=1.0、非思考态 0.6，top_p=0.95），
/// 客户端发 temperature=0 等常见值会直接触发上游 400；剔除不兼容值交由服务端按模式默认生效。
pub fn normalize_kimi_sampling(body: &mut Value, model: &str, thinking_active: bool) {
    if !is_kimi_locked_sampling_model(model) {
        return;
    }
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    let expected_temp = if thinking_active { 1.0 } else { 0.6 };
    if obj
        .get("temperature")
        .and_then(Value::as_f64)
        .is_some_and(|t| (t - expected_temp).abs() > 1e-4)
    {
        obj.remove("temperature");
    }
    if obj
        .get("top_p")
        .and_then(Value::as_f64)
        .is_some_and(|p| (p - 0.95).abs() > 1e-4)
    {
        obj.remove("top_p");
    }
}

fn is_strict_reasoning_content_model(model: &str, body: &Value) -> bool {
    let thinking_disabled = body
        .pointer("/thinking/type")
        .and_then(Value::as_str)
        .is_some_and(|t| t.eq_ignore_ascii_case("disabled"))
        || body
            .get("reasoning_effort")
            .and_then(Value::as_str)
            .is_some_and(|e| e.eq_ignore_ascii_case("none") || e.eq_ignore_ascii_case("disabled"));
    if thinking_disabled {
        return false;
    }
    let lower = model.trim().to_ascii_lowercase();
    let leaf = lower.rsplit('/').next().unwrap_or(&lower);
    leaf.starts_with("deepseek-reasoner")
        || leaf.starts_with("deepseek-r1")
        || leaf.starts_with("deepseek-v4")
        || leaf.starts_with("kimi-k2")
        || leaf.starts_with("kimi-k3")
        || leaf == "kimi-for-coding"
        || leaf == "k3"
        || leaf.starts_with("k3-")
        || leaf.starts_with("k3.")
        || leaf.starts_with("k3d")
        || leaf.starts_with("k2d")
        || leaf.starts_with("glm-5")
        || leaf.starts_with("glm-4.7")
        || leaf.starts_with("qwq")
        || leaf.starts_with("step-3")
}

/// DeepSeek Reasoner / DeepSeek V4 / Kimi 思考模型在多轮工具调用时，要求历史 `assistant` 消息
/// 必须带 `reasoning_content` 字段（即便客户端未回传旧思考文本也要补空串 `""`），否则上游直接 400。
pub fn ensure_openai_assistant_reasoning_content(body: &mut Value, model: &str) {
    let strict_model = is_strict_reasoning_content_model(model, body);
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    let any_has_reasoning = messages.iter().any(|m| {
        m.get("reasoning_content").is_some()
            || m.get("reasoning")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
    });
    if !strict_model && !any_has_reasoning {
        return;
    }
    for msg in messages {
        if msg.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(obj) = msg.as_object_mut() else {
            continue;
        };
        if !obj.contains_key("reasoning_content") {
            let fallback = obj
                .get("reasoning")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            obj.insert("reasoning_content".into(), Value::String(fallback));
        }
    }
}

async fn passthrough(
    target: &Target,
    raw: &RawInbound,
    on_delta: &mut (dyn FnMut(Delta) + Send),
) -> Result<Completion, UpstreamError> {
    let started = Instant::now();
    let mut body = (*raw.body).clone();
    if let Some(obj) = body.as_object_mut() {
        if obj
            .get("tools")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
        {
            obj.remove("tools");
            obj.remove("tool_choice");
        }
        if target.format == ApiFormat::Gemini {
            // Gemini 模型与流开关写在 URL 上，顶层留着 `model` / `stream` 会被官方接口判为未知字段 400。
            obj.remove("model");
            obj.remove("stream");
        } else {
            obj.insert("model".into(), json!(target.upstream_model));
            // 流式的 Chat 默认不报用量；补上这一项账本才有数。客户端自己写了就尊重它。
            if raw.dialect == Dialect::OpenAiChat
                && raw.stream
                && !obj.contains_key("stream_options")
            {
                obj.insert("stream_options".into(), json!({ "include_usage": true }));
            }
        }
    }
    if target.format == ApiFormat::OpenaiChat && !is_official_openai_host(&target.base_url) {
        adapt_openai_developer_roles(&mut body);
        ensure_openai_assistant_reasoning_content(&mut body, &target.upstream_model);
        let thinking_disabled = body
            .pointer("/thinking/type")
            .and_then(Value::as_str)
            .is_some_and(|t| t.eq_ignore_ascii_case("disabled"))
            || body.get("enable_thinking") == Some(&Value::Bool(false));
        normalize_kimi_sampling(&mut body, &target.upstream_model, !thinking_disabled);
    }
    if target.format == ApiFormat::Anthropic {
        normalize_anthropic_request_body(&mut body, target);
    }
    let tuned = apply_claude_oauth(&mut body, target);
    let tools = tuned.tools;
    let url = if target.format == ApiFormat::Gemini {
        key_providers::gemini_model_endpoint(&target.base_url, &target.upstream_model, raw.stream)
    } else {
        key_providers::endpoint(&target.base_url, target.format, Endpoint::Chat)
    };
    let resp = send(target, &url, &body, &raw.headers, &tuned.extra_headers).await?;
    let mut acc = Acc::new(started);
    let mut noop = |_d: Delta| {};

    if !raw.stream {
        let text = read_body(target, resp).await?;
        // 没要流、有的中转照样回 SSE：那就按流收，最后由序列化层拼成客户端要的整段。
        if !text.trim_start().starts_with('{') {
            let mut dec = SseDecoder::default();
            let mut events = dec.push(text.as_bytes());
            events.extend(dec.finish());
            for ev in events {
                apply_event(target.format, &ev.event, &ev.data, &mut acc, &mut noop);
            }
            if let Some((kind, status, message)) = acc.error.take() {
                return Err(UpstreamError::new(kind, status, message));
            }
            if !acc.emitted() {
                return Err(UpstreamError::new(
                    UpstreamKind::Upstream,
                    502,
                    format!(
                        "供应商「{}」回的东西认不出来：{}",
                        target.name,
                        snippet(&text)
                    ),
                ));
            }
            return Ok(finish_with_tools(acc, target, &tools));
        }
        let v: Value = serde_json::from_str(&text).map_err(|_| {
            UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!("供应商「{}」回的不是 JSON：{}", target.name, snippet(&text)),
            )
        })?;
        apply_piece(target.format, "", &v, &mut acc, &mut noop);
        if let Some((kind, status, message)) = acc.error.take() {
            return Err(UpstreamError::new(kind, status, message));
        }
        let mut done = finish_with_tools(acc, target, &tools);
        let mut v = v;
        fingerprint::restore_tools_in_value(&mut v, &tools);
        done.raw_response = Some(v);
        return Ok(done);
    }

    let mut dec = SseDecoder::default();
    let mut resp = resp;
    let mut forwarded = false;
    // 转发开始之后供应商才报的错已经原封写给客户端了，收尾只把它标成错误。
    let mut failed_midway = false;
    // 读到的开头几百字节：一个事件都没有时拿它说清楚对方回了什么。
    let mut head = Vec::new();
    loop {
        let chunk = resp.chunk(target).await?;
        if let Some(bytes) = &chunk {
            if head.len() < 512 {
                head.extend_from_slice(&bytes[..bytes.len().min(512 - head.len())]);
            }
        }
        let events = match &chunk {
            Some(bytes) => dec.push(bytes),
            None => dec.finish(),
        };
        for ev in events {
            if ev.data.trim() != "[DONE]" {
                if let Ok(v) = serde_json::from_str::<Value>(&ev.data) {
                    apply_piece(target.format, &ev.event, &v, &mut acc, &mut noop);
                }
            }
            if let Some((kind, status, message)) = acc.error.take() {
                // 一个字都还没转给客户端：交给上层，它还能换一家重来。
                if !forwarded {
                    return Err(UpstreamError::new(kind, status, message));
                }
                failed_midway = true;
            }
            forwarded = true;
            on_delta(Delta::Raw {
                event: ev.event,
                data: fingerprint::restore_tools_in_sse(&ev.data, &tools),
            });
        }
        if chunk.is_none() {
            break;
        }
    }
    // 200 却一个事件都没有（空正文、一段不是流的东西）：不是应答。还没往客户端写过字，
    // 交给上层换一家，而不是当成一段空回答收下。
    if !forwarded {
        return Err(not_a_reply(target, &head));
    }
    let mut done = finish_with_tools(acc, target, &tools);
    if failed_midway {
        done.finish_reason = FinishReason::Error;
    }
    Ok(done)
}

/// 2xx 的正文里认不出一个事件、也不是 JSON：按 502 交给上层，它会换一家重来。
fn not_a_reply(target: &Target, head: &[u8]) -> UpstreamError {
    let text = String::from_utf8_lossy(head);
    let message = if text.trim().is_empty() {
        format!("供应商「{}」回了 200，但正文是空的", target.name)
    } else {
        format!(
            "供应商「{}」回的不是接口应答：{}",
            target.name,
            snippet(&text)
        )
    };
    UpstreamError::new(UpstreamKind::Upstream, 502, message)
}

/// 网页的标题：登录页、Cloudflare 质询页、中转站自己的错误页，标题最能说明是哪一种。
fn page_title(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let start = lower.find("<title")?;
    let open_end = start + lower[start..].find('>')? + 1;
    let close = open_end + lower[open_end..].find("</title")?;
    let title = html
        .get(open_end..close)?
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    (!title.is_empty()).then(|| title.chars().take(120).collect())
}

async fn translate(
    target: &Target,
    request: &ChatRequest,
    on_delta: &mut (dyn FnMut(Delta) + Send),
) -> Result<Completion, UpstreamError> {
    translate_with_body_hook(target, request, |_| {}, on_delta).await
}

pub async fn translate_with_body_hook(
    target: &Target,
    request: &ChatRequest,
    body_hook: impl FnOnce(&mut Value),
    on_delta: &mut (dyn FnMut(Delta) + Send),
) -> Result<Completion, UpstreamError> {
    let started = Instant::now();
    let url = if target.format == ApiFormat::Gemini {
        key_providers::gemini_model_endpoint(&target.base_url, &target.upstream_model, true)
    } else {
        key_providers::endpoint(&target.base_url, target.format, Endpoint::Chat)
    };
    let resolved_media;
    let effective_request = if target.format == ApiFormat::Gemini && request.has_remote_media() {
        resolved_media = request.resolve_remote_media().await;
        &resolved_media
    } else {
        request
    };
    let mut body = encode(target, effective_request);
    body_hook(&mut body);
    let tuned = apply_claude_oauth(&mut body, target);
    let tools = tuned.tools;
    let resp = send(target, &url, &body, &[], &tuned.extra_headers).await?;
    let mut acc = Acc::new(started);
    if !request.tools.is_empty() && !matches!(request.tool_choice, ToolChoice::None) {
        acc.dsml_filter = Some(crate::dsml::DsmlStreamFilter::new(request.tools.clone()));
    }
    if target.format == ApiFormat::Anthropic
        && request
            .raw_inbound
            .as_ref()
            .is_some_and(|r| r.stream && r.dialect == Dialect::OpenAiChat)
    {
        acc.chat_tool_names = Some(tools.clone());
    }
    let mut dec = SseDecoder::default();
    let mut resp = resp;
    // 要的是流，有的中转却一口气回整段 JSON。看第一个非空白字节认形状。
    let mut shape: Option<bool> = None;
    let mut whole = Vec::new();
    let mut events = 0usize;
    let mut apply_sse = |ev: crate::sse::SseEvent, acc: &mut Acc| -> Result<(), UpstreamError> {
        apply_event(target.format, &ev.event, &ev.data, acc, on_delta);
        // 工具槽可能已被客户端过滤。让 relay 按实际写出的帧决定这次错误能否换号。
        if acc.chat_tool_names.is_some() && !acc.tools.is_empty() {
            if let Some((kind, status, message)) = acc.error.take() {
                return Err(UpstreamError::new(kind, status, message));
            }
        }
        Ok(())
    };
    let mut head = Vec::new();
    loop {
        let chunk = resp.chunk(target).await?;
        let Some(bytes) = chunk else { break };
        if head.len() < 512 {
            head.extend_from_slice(&bytes[..bytes.len().min(512 - head.len())]);
        }
        if shape.is_none() {
            if let Some(b) = bytes.iter().find(|b| !b.is_ascii_whitespace()) {
                shape = Some(*b != b'{');
            }
        }
        match shape {
            Some(true) => {
                for ev in dec.push(&bytes) {
                    events += 1;
                    apply_sse(ev, &mut acc)?;
                }
            }
            _ => whole.extend_from_slice(&bytes),
        }
    }
    if shape == Some(true) {
        for ev in dec.finish() {
            events += 1;
            apply_sse(ev, &mut acc)?;
        }
    } else if let Ok(v) = serde_json::from_slice::<Value>(&whole) {
        events += 1;
        apply_piece(target.format, "", &v, &mut acc, on_delta);
    }
    acc.flush_dsml(on_delta);
    // 一个事件都没认出来（空正文、半截网页、乱码）：不是应答，别当成一段空回答收下。
    if events == 0 {
        return Err(not_a_reply(target, &head));
    }
    if let Some((kind, status, message)) = acc.error.take() {
        if !acc.emitted() {
            return Err(UpstreamError::new(kind, status, message));
        }
        acc.finish = FinishReason::Error;
    }
    Ok(finish_with_tools(acc, target, &tools))
}

struct OauthOut {
    tools: ToolMap,
    extra_headers: Vec<(String, String)>,
}

fn apply_claude_oauth(body: &mut Value, target: &Target) -> OauthOut {
    let Some(tune) = &target.claude_oauth else {
        return OauthOut {
            tools: ToolMap::default(),
            extra_headers: target.extra_headers.clone(),
        };
    };
    let prep = fingerprint::prepare(
        body,
        &tune.account_ref,
        tune.native,
        &tune.requested_betas,
        tune.wants_1m,
    );
    let mut extra_headers = target.extra_headers.clone();
    if !prep.betas.is_empty() {
        extra_headers.retain(|(k, _)| !k.eq_ignore_ascii_case("anthropic-beta"));
        extra_headers.push(("anthropic-beta".into(), prep.betas));
    }
    if let Some(session) = body
        .pointer("/metadata/user_id")
        .and_then(Value::as_str)
        .and_then(fingerprint::session_from_user_id)
    {
        // 和写进 metadata.user_id 的是同一个 session，真实 CLI 这两处一致。
        upsert_header(
            &mut extra_headers,
            "x-claude-code-session-id",
            &session,
            true,
        );
    }
    if !tune.native {
        upsert_header(
            &mut extra_headers,
            "x-claude-code-request-class",
            "main",
            false,
        );
        upsert_header(
            &mut extra_headers,
            "x-claude-code-prompt-id",
            &uuid::Uuid::new_v4().to_string(),
            false,
        );
        if let Some(plover) = fingerprint::sandy_plover_header(body) {
            upsert_header(
                &mut extra_headers,
                "x-claude-code-sandy-plover",
                &plover,
                false,
            );
        }
    }
    if !header_present(&extra_headers, "x-client-request-id") {
        extra_headers.push((
            "x-client-request-id".into(),
            uuid::Uuid::new_v4().to_string(),
        ));
    }
    OauthOut {
        tools: prep.tools,
        extra_headers,
    }
}

fn header_present(headers: &[(String, String)], name: &str) -> bool {
    headers.iter().any(|(k, _)| k.eq_ignore_ascii_case(name))
}

fn upsert_header(headers: &mut Vec<(String, String)>, name: &str, value: &str, replace: bool) {
    if let Some(slot) = headers
        .iter_mut()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
    {
        if replace {
            slot.1 = value.to_string();
        }
    } else {
        headers.push((name.to_string(), value.to_string()));
    }
}

/// `count_tokens` 只认提示本身。`max_tokens`、`metadata`、`temperature` 带上去会 400
/// （`Extra inputs are not permitted`），而且它们也不占输入 token。
const COUNT_FIELDS: &[&str] = &[
    "model",
    "messages",
    "system",
    "tools",
    "tool_choice",
    "thinking",
    "output_config",
];

struct CountPrep {
    url: String,
    body: Value,
    forwarded: Vec<(String, String)>,
    extra_headers: Vec<(String, String)>,
}

fn prepare_count(target: &Target, request: &ChatRequest) -> CountPrep {
    let passthrough = request
        .raw_inbound
        .as_ref()
        .is_some_and(|raw| raw.dialect == dialect_of(target.format));
    let mut body = if passthrough {
        let raw = request.raw_inbound.as_ref().expect("passthrough");
        let mut body = (*raw.body).clone();
        if let Some(obj) = body.as_object_mut() {
            obj.insert("model".into(), json!(target.upstream_model));
        }
        if target.format == ApiFormat::Anthropic {
            normalize_anthropic_request_body(&mut body, target);
        }
        body
    } else {
        encode(target, request)
    };
    let tuned = apply_claude_oauth(&mut body, target);
    retain_count_fields(&mut body);
    let mut extra_headers = tuned.extra_headers;
    let mut forwarded = if passthrough {
        request
            .raw_inbound
            .as_ref()
            .map(|raw| raw.headers.clone())
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    // Claude Code 的 count_tokens 不带 X-Stainless-Timeout / prompt-id / sandy-plover，
    // 请求类别标为 auxiliary。真实 CLI 自己带了就留着。
    if target
        .claude_oauth
        .as_ref()
        .is_some_and(|tune| !tune.native)
    {
        let drop_aux = |k: &str| {
            k.eq_ignore_ascii_case("x-stainless-timeout")
                || k.eq_ignore_ascii_case("x-claude-code-prompt-id")
                || k.eq_ignore_ascii_case("x-claude-code-sandy-plover")
        };
        extra_headers.retain(|(k, _)| !drop_aux(k));
        forwarded.retain(|(k, _)| !drop_aux(k));
        upsert_header(
            &mut extra_headers,
            "x-claude-code-request-class",
            "auxiliary",
            true,
        );
    }
    let base = target.base_url.trim_end_matches('/');
    CountPrep {
        url: format!("{base}/v1/messages/count_tokens"),
        body,
        forwarded,
        extra_headers,
    }
}

fn retain_count_fields(body: &mut Value) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    obj.retain(|k, _| COUNT_FIELDS.iter().any(|name| k == *name));
    if let Some(thinking) = obj.get_mut("thinking").and_then(Value::as_object_mut) {
        if thinking.get("display").and_then(Value::as_str) == Some("updates") {
            thinking.remove("display");
        }
    }
}

pub async fn count_input_tokens(
    target: &Target,
    request: &ChatRequest,
) -> Result<u64, UpstreamError> {
    let prep = prepare_count(target, request);
    let resp = send(
        target,
        &prep.url,
        &prep.body,
        &prep.forwarded,
        &prep.extra_headers,
    )
    .await?;
    let text = read_body(target, resp).await?;
    let value: Value = serde_json::from_str(&text).map_err(|_| {
        UpstreamError::new(
            UpstreamKind::Upstream,
            502,
            format!(
                "供应商「{}」的 count_tokens 不是 JSON：{}",
                target.name,
                snippet(&text)
            ),
        )
    })?;
    value
        .get("input_tokens")
        .and_then(Value::as_u64)
        .ok_or_else(|| {
            UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!(
                    "供应商「{}」的 count_tokens 没有 input_tokens：{}",
                    target.name,
                    snippet(&text)
                ),
            )
        })
}

fn finish_with_tools(mut acc: Acc, target: &Target, tools: &ToolMap) -> Completion {
    let mut done = acc.finish(target);
    for t in &mut done.tool_calls {
        t.name = tools.restore(&t.name);
    }
    if let Some(v) = done.raw_response.as_mut() {
        fingerprint::restore_tools_in_value(v, tools);
    }
    done
}

fn apply_event(
    format: ApiFormat,
    event: &str,
    data: &str,
    acc: &mut Acc,
    on_delta: &mut dyn FnMut(Delta),
) {
    let data = data.trim();
    if data.is_empty() || data == "[DONE]" {
        return;
    }
    if let Ok(v) = serde_json::from_str::<Value>(data) {
        apply_piece(format, event, &v, acc, on_delta);
    }
}

async fn send(
    target: &Target,
    url: &str,
    body: &Value,
    forwarded: &[(String, String)],
    extra_headers: &[(String, String)],
) -> Result<UpResp, UpstreamError> {
    let mut headers = merge_headers(forwarded, extra_headers);
    if target.format == ApiFormat::Anthropic
        && !headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("anthropic-version"))
    {
        headers.push(("anthropic-version".into(), "2023-06-01".into()));
    }
    if target.format == ApiFormat::Anthropic && nexus_claude::cch::has_1h_cache_ttl(body) {
        const EXT_CACHE_BETA: &str = "extended-cache-ttl-2025-04-11";
        let already = headers.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case("anthropic-beta")
                && v.split(',')
                    .any(|tok| tok.trim().eq_ignore_ascii_case(EXT_CACHE_BETA))
        });
        if !already {
            if let Some((_, val)) = headers
                .iter_mut()
                .find(|(k, _)| k.eq_ignore_ascii_case("anthropic-beta"))
            {
                if val.trim().is_empty() {
                    *val = EXT_CACHE_BETA.to_string();
                } else {
                    val.push(',');
                    val.push_str(EXT_CACHE_BETA);
                }
            } else {
                headers.push(("anthropic-beta".into(), EXT_CACHE_BETA.into()));
            }
        }
    }
    // 打到 Anthropic 自己才换 Node/OpenSSL 握手。中转域名留在共享客户端上。
    if transport::is_anthropic_api(&target.base_url) {
        if !headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("accept"))
        {
            headers.push(("accept".into(), "application/json".into()));
        }
        if !headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("accept-encoding"))
        {
            headers.push(("accept-encoding".into(), "gzip, deflate, br, zstd".into()));
        }
        return send_claude(target, url, body, &headers).await;
    }
    send_shared(target, url, body, &headers).await
}

async fn send_shared(
    target: &Target,
    url: &str,
    body: &Value,
    headers: &[(String, String)],
) -> Result<UpResp, UpstreamError> {
    let mut req = client().post(url).json(body);
    for (k, v) in headers {
        req = req.header(k.as_str(), v.as_str());
    }
    req = apply_auth_reqwest(req, target);
    let resp = req
        .send()
        .await
        .map_err(|e| net_err(target, e.is_timeout(), &e))?;
    finish_send(target, UpResp::Shared(Box::new(resp))).await
}

async fn send_claude(
    target: &Target,
    url: &str,
    body: &Value,
    headers: &[(String, String)],
) -> Result<UpResp, UpstreamError> {
    let mut headers = headers.to_vec();
    match (target.format, target.auth) {
        (ApiFormat::Anthropic, AuthField::ApiKey) => {
            headers.push(("x-api-key".into(), target.api_key.clone()));
        }
        (ApiFormat::Gemini, AuthField::ApiKey) => {
            headers.push(("x-goog-api-key".into(), target.api_key.clone()));
        }
        (ApiFormat::Anthropic | ApiFormat::Gemini, AuthField::AuthToken)
        | (ApiFormat::OpenaiChat | ApiFormat::OpenaiResponses, _) => {
            headers.push(("authorization".into(), format!("Bearer {}", target.api_key)));
        }
    }
    if !headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("content-type"))
    {
        headers.push(("content-type".into(), "application/json".into()));
    }
    let mut bytes = serde_json::to_vec(body).map_err(|e| {
        UpstreamError::new(UpstreamKind::Upstream, 502, format!("请求体编码失败：{e}"))
    })?;
    if target.claude_oauth.is_some() && !url.contains("/count_tokens") {
        if let Ok(signed) = nexus_claude::cch::sign_anthropic_messages_body(&bytes) {
            bytes = signed;
        }
    }
    let wire_url = if target.claude_oauth.is_some() && !url.contains('?') {
        format!("{url}?beta=true")
    } else {
        url.to_string()
    };
    let resp = transport::request(
        transport::Profile::Inference,
        "POST",
        &wire_url,
        &headers,
        Some(&bytes),
    )
    .await
    .map_err(|e| net_err(target, e.timeout, &e))?;
    finish_send(target, UpResp::Claude(Box::new(resp))).await
}

fn apply_auth_reqwest(req: reqwest::RequestBuilder, target: &Target) -> reqwest::RequestBuilder {
    match (target.format, target.auth) {
        (ApiFormat::Anthropic, AuthField::ApiKey) => req.header("x-api-key", &target.api_key),
        (ApiFormat::Gemini, AuthField::ApiKey) => req.header("x-goog-api-key", &target.api_key),
        (ApiFormat::Anthropic | ApiFormat::Gemini, AuthField::AuthToken) => {
            req.bearer_auth(&target.api_key)
        }
        (ApiFormat::OpenaiChat | ApiFormat::OpenaiResponses, _) => req.bearer_auth(&target.api_key),
    }
}

const ANTHROPIC_RATELIMIT_PREFIX: &str = "anthropic-ratelimit-";

/// 按白名单提取 Anthropic 429 限流元数据响应头（ASCII 大小写不敏感匹配 `anthropic-ratelimit-*`），
/// 剔除空值及 `set-cookie`、`x-request-id`、`retry-after` 等无关/敏感头。
fn extract_anthropic_ratelimit_headers<I, K, V>(headers: I) -> Vec<(String, String)>
where
    I: IntoIterator<Item = (K, V)>,
    K: AsRef<str>,
    V: AsRef<str>,
{
    headers
        .into_iter()
        .filter_map(|(name, value)| {
            let name = name.as_ref().trim();
            if name.len() <= ANTHROPIC_RATELIMIT_PREFIX.len()
                || !name
                    .as_bytes()
                    .get(..ANTHROPIC_RATELIMIT_PREFIX.len())
                    .is_some_and(|prefix| {
                        prefix.eq_ignore_ascii_case(ANTHROPIC_RATELIMIT_PREFIX.as_bytes())
                    })
            {
                return None;
            }
            let value = value.as_ref().trim();
            if value.is_empty() {
                return None;
            }
            Some((name.to_ascii_lowercase(), value.to_string()))
        })
        .collect()
}

async fn finish_send(target: &Target, resp: UpResp) -> Result<UpResp, UpstreamError> {
    let status = resp.status();
    if !(200..300).contains(&status) {
        // 头得在读正文之前取：读正文会把响应吃掉。
        let reset = reset_at_ms(|name| resp.header(name));
        let passthrough_headers = if status == 429 && target.format == ApiFormat::Anthropic {
            extract_anthropic_ratelimit_headers(resp.headers())
        } else {
            Vec::new()
        };
        let text = resp.error_text().await;
        let mut err = http_err(&target.name, status, &text);
        if let Some(at) = reset {
            // 恢复时刻是上游在响应头里亲口给的（`retry-after(-ms)` 或 `anthropic-ratelimit-*-reset`），
            // 不是这边的经验冷却：按显式 Retry-After 记，`early_http_status` 才会在流开始前回真
            // 429。否则几小时后的窗口恢复会被 120 秒规则改回 200 + 流内错误，已经取到的
            // `anthropic-ratelimit-*` 也一起丢掉，客户端仍然看不到恢复时刻（issue #8727）。
            err = err.with_retry_after_at_ms(Some(at));
        }
        if !passthrough_headers.is_empty() {
            err = err.with_passthrough_headers(passthrough_headers);
        }
        return Err(err);
    }
    // 2xx 却是一张网页（中转站的登录页、Cloudflare 质询、它自己的错误页）：不是接口的应答。
    // 按 502 交给上层，它会换一家；错误里带上网页标题，账本里看得出是哪一种。
    let html = resp
        .header("content-type")
        .is_some_and(|ct| ct.trim().to_ascii_lowercase().starts_with("text/html"));
    if html {
        let text = resp.error_text().await;
        let what = page_title(&text)
            .map(|t| format!("「{t}」"))
            .unwrap_or_default();
        return Err(UpstreamError::new(
            UpstreamKind::Upstream,
            502,
            format!(
                "供应商「{}」回的是一张网页{what}，不是接口应答：多半是中转站要求登录，或被 Cloudflare 拦下了",
                target.name
            ),
        ));
    }
    Ok(resp)
}

/// 上游说的恢复时刻（Unix 毫秒）。`retry-after(-ms)` 是相对秒数；Claude 订阅窗口用满时给的
/// `anthropic-ratelimit-unified-reset` 是 Unix 秒，API Key 的 `*-reset` 是 RFC 3339。
/// 拿到了 lane 就按它冷却、客户端按它退避，而不是一律猜 60 秒。
fn reset_at_ms(header: impl Fn(&str) -> Option<String>) -> Option<i64> {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let relative = |name: &str, unit_ms: f64| {
        header(name)
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|n| n.is_finite() && *n >= 0.0)
            .map(|n| now_ms + (n * unit_ms) as i64)
    };
    if let Some(at) = relative("retry-after-ms", 1.0).or_else(|| relative("retry-after", 1000.0)) {
        return Some(at);
    }
    let claim = header("anthropic-ratelimit-unified-representative-claim")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let candidates: &[&str] = if claim.contains("seven_day") {
        &[
            "anthropic-ratelimit-unified-7d-reset",
            "anthropic-ratelimit-unified-reset",
            "anthropic-ratelimit-requests-reset",
            "anthropic-ratelimit-tokens-reset",
        ]
    } else {
        // 默认优先读取 5h 滚动窗口重置时刻，防止 5h 限流误读 7d 重置头把好号错锁 7 天（sub2api #8896）。
        &[
            "anthropic-ratelimit-unified-5h-reset",
            "anthropic-ratelimit-unified-reset",
            "anthropic-ratelimit-requests-reset",
            "anthropic-ratelimit-tokens-reset",
        ]
    };
    for &name in candidates {
        let Some(v) = header(name) else { continue };
        let v = v.trim();
        if let Ok(secs) = v.parse::<i64>() {
            if secs > 1_000_000_000 {
                return Some(secs * 1000);
            }
        }
        if let Ok(t) =
            time::OffsetDateTime::parse(v, &time::format_description::well_known::Rfc3339)
        {
            return Some(t.unix_timestamp() * 1000);
        }
    }
    None
}

/// 流里两帧之间最多空这么久。官方的流在长思考、长工具参数时也一直有增量或 ping；
/// 再长就是连接僵死了——不掐的话这个请求永远挂着，客户端等不到结局。
const STREAM_IDLE: Duration = Duration::from_secs(300);

/// 共享客户端和 Claude 专用客户端的响应，读的方式一样。
enum UpResp {
    Shared(Box<reqwest::Response>),
    Claude(Box<transport::Response>),
}

impl UpResp {
    fn status(&self) -> u16 {
        match self {
            Self::Shared(resp) => resp.status().as_u16(),
            Self::Claude(resp) => resp.status(),
        }
    }

    fn header(&self, name: &str) -> Option<String> {
        match self {
            Self::Shared(resp) => resp
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string),
            Self::Claude(resp) => resp.header(name).map(str::to_string),
        }
    }

    fn headers(&self) -> Vec<(String, String)> {
        match self {
            Self::Shared(resp) => resp
                .headers()
                .iter()
                .filter_map(|(k, v)| {
                    v.to_str()
                        .ok()
                        .map(|val| (k.as_str().to_string(), val.to_string()))
                })
                .collect(),
            Self::Claude(resp) => resp.headers().to_vec(),
        }
    }

    async fn chunk(&mut self, target: &Target) -> Result<Option<Vec<u8>>, UpstreamError> {
        let read = async {
            match self {
                Self::Shared(resp) => resp
                    .chunk()
                    .await
                    .map(|c| c.map(|b| b.to_vec()))
                    .map_err(|e| net_err(target, e.is_timeout(), &e)),
                Self::Claude(resp) => resp
                    .chunk()
                    .await
                    .map_err(|e| net_err(target, e.timeout, &e)),
            }
        };
        match tokio::time::timeout(STREAM_IDLE, read).await {
            Ok(r) => r,
            Err(_) => Err(UpstreamError::new(
                UpstreamKind::Timeout,
                504,
                format!(
                    "供应商「{}」{} 秒没有新的数据",
                    target.name,
                    STREAM_IDLE.as_secs()
                ),
            )),
        }
    }

    async fn error_text(self) -> String {
        match self {
            Self::Shared(resp) => (*resp).text().await.unwrap_or_default(),
            Self::Claude(resp) => (*resp).text().await.unwrap_or_default(),
        }
    }

    async fn bytes(self, target: &Target) -> Result<Vec<u8>, UpstreamError> {
        match self {
            Self::Shared(resp) => (*resp)
                .bytes()
                .await
                .map(|b| b.to_vec())
                .map_err(|e| net_err(target, e.is_timeout(), &e)),
            Self::Claude(resp) => (*resp)
                .bytes()
                .await
                .map_err(|e| net_err(target, e.timeout, &e)),
        }
    }
}

fn merge_headers(
    forwarded: &[(String, String)],
    extra: &[(String, String)],
) -> Vec<(String, String)> {
    let mut out = forwarded.to_vec();
    for (key, value) in extra {
        if let Some(slot) = out.iter_mut().find(|(k, _)| k.eq_ignore_ascii_case(key)) {
            if key.eq_ignore_ascii_case("anthropic-beta") && !beta_has(&slot.1, value) {
                let current = slot.1.trim().trim_end_matches(',');
                slot.1 = if current.is_empty() {
                    value.clone()
                } else {
                    format!("{current},{value}")
                };
            }
        } else {
            out.push((key.clone(), value.clone()));
        }
    }
    out
}

fn beta_has(list: &str, token: &str) -> bool {
    list.split(',')
        .any(|part| part.trim().eq_ignore_ascii_case(token.trim()))
}

async fn read_body(target: &Target, resp: UpResp) -> Result<String, UpstreamError> {
    let bytes = resp.bytes(target).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn client() -> reqwest::Client {
    crate::outbound::http_client()
}

fn encode(target: &Target, request: &ChatRequest) -> Value {
    match target.format {
        ApiFormat::OpenaiChat => encode_chat(target, request),
        ApiFormat::Anthropic => encode_anthropic(target, request),
        ApiFormat::OpenaiResponses => encode_responses(target, request),
        ApiFormat::Gemini => encode_gemini(request),
    }
}

fn clean_gemini_schema(schema: &Value) -> Value {
    let defs = schema.as_object().and_then(|m| {
        m.get("$defs")
            .or_else(|| m.get("definitions"))
            .and_then(Value::as_object)
    });
    clean_gemini_schema_inner(schema, defs, 0)
}

fn clean_gemini_schema_inner(
    schema: &Value,
    defs: Option<&serde_json::Map<String, Value>>,
    depth: usize,
) -> Value {
    if depth > 8 {
        return json!({ "type": "object", "properties": {} });
    }
    match schema {
        Value::Object(map) => {
            if let Some(ref_str) = map.get("$ref").and_then(Value::as_str) {
                let def_name = ref_str
                    .strip_prefix("#/$defs/")
                    .or_else(|| ref_str.strip_prefix("#/definitions/"));
                if let (Some(name), Some(defs_map)) = (def_name, defs) {
                    if let Some(target_schema) = defs_map.get(name) {
                        return clean_gemini_schema_inner(target_schema, defs, depth + 1);
                    }
                }
            }
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                // Gemini functionDeclarations.parameters 不认 `$schema` / `additionalProperties` / `$defs` / `$ref`。
                if matches!(
                    k.as_str(),
                    "$schema"
                        | "additionalProperties"
                        | "strict"
                        | "$defs"
                        | "definitions"
                        | "$ref"
                ) {
                    continue;
                }
                out.insert(k.clone(), clean_gemini_schema_inner(v, defs, depth + 1));
            }
            if out.is_empty() {
                json!({ "type": "object", "properties": {} })
            } else {
                Value::Object(out)
            }
        }
        Value::Array(arr) => Value::Array(
            arr.iter()
                .map(|item| clean_gemini_schema_inner(item, defs, depth + 1))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn push_gemini_content(contents: &mut Vec<Value>, role: &str, parts: Vec<Value>) {
    if parts.is_empty() {
        return;
    }
    if let Some(last) = contents.last_mut() {
        if last.get("role").and_then(Value::as_str) == Some(role) {
            if let Some(arr) = last.get_mut("parts").and_then(Value::as_array_mut) {
                arr.extend(parts);
                return;
            }
        }
    }
    contents.push(json!({ "role": role, "parts": parts }));
}

fn encode_gemini(request: &ChatRequest) -> Value {
    let mut sys_parts = Vec::new();
    let mut contents = Vec::new();
    let mut id_to_name: HashMap<String, String> = HashMap::new();

    for m in &request.messages {
        match m.role {
            Role::System => {
                if !m.text.trim().is_empty() {
                    sys_parts.push(json!({ "text": m.text }));
                }
            }
            Role::User => {
                let mut parts = Vec::new();
                if !m.text.is_empty() {
                    parts.push(json!({ "text": m.text }));
                }
                for img in &m.images {
                    let mime = if img.is_pdf() {
                        "application/pdf"
                    } else {
                        img.effective_image_mime()
                    };
                    if let Some(url) = img.as_remote_url() {
                        parts.push(json!({
                            "fileData": {
                                "mimeType": mime,
                                "fileUri": url,
                            }
                        }));
                    } else {
                        parts.push(json!({
                            "inlineData": {
                                "mimeType": mime,
                                "data": img.data,
                            }
                        }));
                    }
                }
                push_gemini_content(&mut contents, "user", parts);
            }
            Role::Assistant => {
                let mut parts = Vec::new();
                for r in &m.reasoning {
                    if !r.text.is_empty() {
                        let mut p = serde_json::Map::new();
                        p.insert("text".into(), json!(r.text));
                        p.insert("thought".into(), json!(true));
                        if let Some(sig) = r.signature.as_deref().filter(|s| !s.is_empty()) {
                            p.insert("thoughtSignature".into(), json!(sig));
                        }
                        parts.push(Value::Object(p));
                    }
                }
                if !m.text.is_empty() {
                    parts.push(json!({ "text": m.text }));
                }
                for c in &m.tool_calls {
                    if !c.id.is_empty() {
                        id_to_name.insert(c.id.clone(), c.name.clone());
                    }
                    let args = serde_json::from_str::<Value>(&c.arguments)
                        .ok()
                        .filter(Value::is_object)
                        .unwrap_or_else(|| json!({}));
                    let mut fc = serde_json::Map::new();
                    if !c.id.is_empty() {
                        fc.insert("id".into(), json!(c.id));
                    }
                    fc.insert("name".into(), json!(c.name));
                    fc.insert("args".into(), args);
                    parts.push(json!({ "functionCall": Value::Object(fc) }));
                }
                push_gemini_content(&mut contents, "model", parts);
            }
            Role::Tool => {
                let mut parts = Vec::new();
                for r in &m.tool_results {
                    let fn_name = if !r.tool_name.is_empty() {
                        r.tool_name.clone()
                    } else {
                        id_to_name
                            .get(&r.tool_call_id)
                            .cloned()
                            .unwrap_or_else(|| "tool".to_string())
                    };
                    let mut fr = serde_json::Map::new();
                    if !r.tool_call_id.is_empty() {
                        fr.insert("id".into(), json!(r.tool_call_id));
                    }
                    fr.insert("name".into(), json!(fn_name));
                    fr.insert("response".into(), json!({ "output": r.text }));
                    parts.push(json!({ "functionResponse": Value::Object(fr) }));
                    for img in &r.images {
                        if img.as_remote_url().is_none() {
                            parts.push(json!({
                                "inlineData": {
                                    "mimeType": if img.is_pdf() { "application/pdf" } else { img.effective_image_mime() },
                                    "data": img.data,
                                }
                            }));
                        }
                    }
                }
                push_gemini_content(&mut contents, "user", parts);
            }
        }
    }
    if contents
        .first()
        .and_then(|c| c.get("role"))
        .and_then(Value::as_str)
        == Some("model")
    {
        contents.insert(
            0,
            json!({ "role": "user", "parts": [{ "text": "Continue." }] }),
        );
    }

    let mut body = json!({ "contents": contents });
    if !sys_parts.is_empty() {
        body["systemInstruction"] = json!({ "parts": sys_parts });
    }
    if !request.tools.is_empty() {
        let decls: Vec<Value> = request
            .tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "description": t.description,
                    "parameters": clean_gemini_schema(&tool_schema(t)),
                })
            })
            .collect();
        body["tools"] = json!([{ "functionDeclarations": decls }]);
        let cfg = match &request.tool_choice {
            ToolChoice::Auto => json!({ "mode": "AUTO" }),
            ToolChoice::None => json!({ "mode": "NONE" }),
            ToolChoice::Required => json!({ "mode": "ANY" }),
            ToolChoice::Tool(name) => {
                json!({ "mode": "ANY", "allowedFunctionNames": [name] })
            }
        };
        body["toolConfig"] = json!({ "functionCallingConfig": cfg });
    }

    let mut gen_cfg = serde_json::Map::new();
    if let Some(max) = request.sampling.max_output_tokens {
        gen_cfg.insert("maxOutputTokens".into(), json!(max));
    }
    if let Some(t) = request.sampling.temperature {
        gen_cfg.insert("temperature".into(), json!(t));
    }
    if let Some(p) = request.sampling.top_p {
        gen_cfg.insert("topP".into(), json!(p));
    }
    if !request.sampling.stop_sequences.is_empty() {
        gen_cfg.insert(
            "stopSequences".into(),
            json!(request.sampling.stop_sequences),
        );
    }
    if request.is_thinking_disabled() {
        gen_cfg.insert("thinkingConfig".into(), json!({ "thinkingBudget": 0 }));
    } else if let Some(budget) = request.requested_thinking_budget() {
        gen_cfg.insert(
            "thinkingConfig".into(),
            json!({ "includeThoughts": true, "thinkingBudget": budget }),
        );
    }
    if let Some(rf) = request.requested_response_format() {
        match rf.get("type").and_then(Value::as_str) {
            Some("json_object") => {
                gen_cfg.insert("responseMimeType".into(), json!("application/json"));
            }
            Some("json_schema") => {
                gen_cfg.insert("responseMimeType".into(), json!("application/json"));
                if let Some(schema) = rf.pointer("/json_schema/schema") {
                    gen_cfg.insert("responseJsonSchema".into(), schema.clone());
                }
            }
            _ => {}
        }
    }
    if !gen_cfg.is_empty() {
        body["generationConfig"] = Value::Object(gen_cfg);
    }
    body
}

fn encode_chat(target: &Target, request: &ChatRequest) -> Value {
    let mut body = json!({
        "model": target.upstream_model,
        "messages": openai_messages(request),
        "stream": true,
        "stream_options": { "include_usage": true },
    });
    sampling_chat(&mut body, &request.sampling);
    if !request.tools.is_empty() {
        body["tools"] = json!(request.tools.iter().map(openai_tool).collect::<Vec<_>>());
        body["tool_choice"] = openai_tool_choice(&request.tool_choice);
    }
    if let Some(rf) = request.requested_response_format() {
        body["response_format"] = rf;
    }
    if let Some(eff) = request.requested_reasoning_effort() {
        body["reasoning_effort"] = json!(eff);
    }
    if !is_official_openai_host(&target.base_url) && !request.is_thinking_disabled() {
        ensure_openai_assistant_reasoning_content(&mut body, &target.upstream_model);
    }
    if !is_official_openai_host(&target.base_url) {
        normalize_kimi_sampling(
            &mut body,
            &target.upstream_model,
            !request.is_thinking_disabled(),
        );
    }
    body
}

fn encode_anthropic(target: &Target, request: &ChatRequest) -> Value {
    let (system, messages) = anthropic_messages(request);
    let mut max = request.sampling.max_output_tokens.unwrap_or(8192);
    let mut body = json!({
        "model": target.upstream_model,
        "max_tokens": max,
        "messages": messages,
        "stream": true,
    });
    if !system.is_empty() {
        body["system"] = json!(system);
    }
    if let Some(t) = request.sampling.temperature {
        body["temperature"] = json!(t);
    }
    if let Some(p) = request.sampling.top_p {
        body["top_p"] = json!(p);
    }
    if !request.sampling.stop_sequences.is_empty() {
        body["stop_sequences"] = json!(request.sampling.stop_sequences);
    }
    let forces_tool = !request.tools.is_empty()
        && matches!(
            request.tool_choice,
            ToolChoice::Required | ToolChoice::Tool(_)
        );
    if !request.tools.is_empty() {
        body["tools"] = json!(request.tools.iter().map(anthropic_tool).collect::<Vec<_>>());
        body["tool_choice"] = anthropic_tool_choice(&request.tool_choice);
    }
    if request.is_thinking_disabled() {
        if !forces_tool {
            body["thinking"] = json!({ "type": "disabled" });
        }
    } else if !forces_tool {
        if let Some(budget) = request.requested_thinking_budget() {
            let budget = budget.max(1024);
            if max <= budget {
                max = budget.saturating_add(4096);
                body["max_tokens"] = json!(max);
            }
            if let Some(obj) = body.as_object_mut() {
                obj.remove("top_p");
                if obj
                    .get("temperature")
                    .and_then(Value::as_f64)
                    .is_some_and(|t| (t - 1.0).abs() > f64::EPSILON)
                {
                    obj.remove("temperature");
                }
            }
            body["thinking"] = json!({ "type": "enabled", "budget_tokens": budget });
        }
    }
    if let Some(fmt) = request.requested_anthropic_output_format() {
        match body.get_mut("output_config").and_then(Value::as_object_mut) {
            Some(cfg) => {
                cfg.insert("format".into(), fmt);
            }
            None => {
                body["output_config"] = json!({ "format": fmt });
            }
        }
    }
    normalize_anthropic_request_body(&mut body, target);
    body
}

fn encode_responses(target: &Target, request: &ChatRequest) -> Value {
    let (instructions, input) = responses_input(request);
    let mut body = json!({
        "model": target.upstream_model,
        "input": input,
        "stream": true,
        "store": false,
    });
    if !instructions.is_empty() {
        body["instructions"] = json!(instructions);
    }
    if let Some(max) = request.sampling.max_output_tokens {
        body["max_output_tokens"] = json!(max);
    }
    if let Some(t) = request.sampling.temperature {
        body["temperature"] = json!(t);
    }
    if !request.tools.is_empty() {
        body["tools"] = json!(request.tools.iter().map(responses_tool).collect::<Vec<_>>());
        body["tool_choice"] = responses_tool_choice(&request.tool_choice);
    }
    if let Some(fmt) = request.requested_responses_text_format() {
        body["text"] = json!({ "format": fmt });
    }
    if let Some(eff) = request.requested_reasoning_effort() {
        body["reasoning"] = json!({ "effort": eff, "summary": "auto" });
    }
    body
}

fn sampling_chat(body: &mut Value, s: &Sampling) {
    if let Some(max) = s.max_output_tokens {
        body["max_tokens"] = json!(max);
    }
    if let Some(t) = s.temperature {
        body["temperature"] = json!(t);
    }
    if let Some(p) = s.top_p {
        body["top_p"] = json!(p);
    }
    if !s.stop_sequences.is_empty() {
        body["stop"] = json!(s.stop_sequences);
    }
}

fn data_url(mime: &str, data: &str) -> String {
    let mime = if mime.is_empty() { "image/png" } else { mime };
    format!("data:{mime};base64,{data}")
}

fn openai_media_part(img: &ImageInput) -> Value {
    if img.is_pdf() {
        if let Some(url) = img.as_remote_url() {
            json!({
                "type": "file",
                "file": { "filename": "document.pdf", "file_url": url },
            })
        } else {
            json!({
                "type": "file",
                "file": {
                    "filename": "document.pdf",
                    "file_data": format!("data:application/pdf;base64,{}", img.data),
                },
            })
        }
    } else if let Some(url) = img.as_remote_url() {
        json!({
            "type": "image_url",
            "image_url": { "url": url },
        })
    } else {
        json!({
            "type": "image_url",
            "image_url": { "url": data_url(&img.mime_type, &img.data) },
        })
    }
}

fn anthropic_media_block(img: &ImageInput) -> Value {
    if img.is_pdf() {
        if let Some(url) = img.as_remote_url() {
            json!({
                "type": "document",
                "source": { "type": "url", "url": url },
            })
        } else {
            json!({
                "type": "document",
                "source": {
                    "type": "base64",
                    "media_type": "application/pdf",
                    "data": img.data,
                },
            })
        }
    } else if let Some(url) = img.as_remote_url() {
        json!({
            "type": "image",
            "source": { "type": "url", "url": url },
        })
    } else {
        json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": img.effective_image_mime(),
                "data": img.data,
            },
        })
    }
}

fn responses_media_part(img: &ImageInput) -> Value {
    if img.is_pdf() {
        if let Some(url) = img.as_remote_url() {
            json!({
                "type": "input_file",
                "file_url": url,
            })
        } else {
            json!({
                "type": "input_file",
                "filename": "document.pdf",
                "file_data": format!("data:application/pdf;base64,{}", img.data),
            })
        }
    } else if let Some(url) = img.as_remote_url() {
        json!({
            "type": "input_image",
            "image_url": url,
        })
    } else {
        json!({
            "type": "input_image",
            "image_url": data_url(&img.mime_type, &img.data),
        })
    }
}

fn flush_pending_openai_tool_images(out: &mut Vec<Value>, pending: &mut Vec<ImageInput>) {
    if pending.is_empty() {
        return;
    }
    let mut parts = vec![json!({
        "type": "text",
        "text": "Images returned by the tool calls above:",
    })];
    for img in pending.drain(..) {
        parts.push(openai_media_part(&img));
    }
    out.push(json!({ "role": "user", "content": parts }));
}

fn openai_messages(request: &ChatRequest) -> Vec<Value> {
    let mut out = Vec::new();
    let mut pending_tool_images: Vec<ImageInput> = Vec::new();
    for m in &request.messages {
        if m.role != Role::Tool {
            flush_pending_openai_tool_images(&mut out, &mut pending_tool_images);
        }
        match m.role {
            Role::System => out.push(json!({ "role": "system", "content": m.text })),
            Role::User => out.push(openai_user(m)),
            Role::Assistant => out.push(openai_assistant(m)),
            Role::Tool => {
                for r in &m.tool_results {
                    out.push(json!({
                        "role": "tool",
                        "tool_call_id": r.tool_call_id,
                        "content": r.text,
                    }));
                    pending_tool_images.extend(r.images.iter().cloned());
                }
            }
        }
    }
    // OpenAI Chat 的 tool 消息必须全部紧挨在发起 tool_calls 的 assistant 消息之后；
    // 并行工具结果附带的图/PDF 统一收在连续 tool 消息组结束后的 user 消息里，避免隔断后续 tool 消息导致 400。
    flush_pending_openai_tool_images(&mut out, &mut pending_tool_images);
    out
}

/// 工具结果的内容：只有文本就是字符串；带图/文档就是块数组（空文本块会被拒，不放）。
fn anthropic_tool_result_content(r: &ToolResult) -> Value {
    if r.images.is_empty() {
        return json!(r.text);
    }
    let mut blocks = Vec::new();
    if !r.text.is_empty() {
        blocks.push(json!({ "type": "text", "text": r.text }));
    }
    blocks.extend(r.images.iter().map(anthropic_media_block));
    Value::Array(blocks)
}

/// Responses 的 `function_call_output.output`：带图/文档时是 input 内容数组。
fn responses_tool_output(r: &ToolResult) -> Value {
    if r.images.is_empty() {
        return json!(r.text);
    }
    let mut parts = Vec::new();
    if !r.text.is_empty() {
        parts.push(json!({ "type": "input_text", "text": r.text }));
    }
    for img in &r.images {
        parts.push(responses_media_part(img));
    }
    Value::Array(parts)
}

fn openai_user(m: &Message) -> Value {
    if m.images.is_empty() {
        return json!({ "role": "user", "content": m.text });
    }
    let mut parts = Vec::new();
    if !m.text.is_empty() {
        parts.push(json!({ "type": "text", "text": m.text }));
    }
    for img in &m.images {
        parts.push(openai_media_part(img));
    }
    json!({ "role": "user", "content": parts })
}

fn openai_assistant(m: &Message) -> Value {
    let mut msg = json!({ "role": "assistant", "content": m.text });
    if !m.reasoning.is_empty() {
        let joined = m
            .reasoning
            .iter()
            .map(|r| r.text.as_str())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        if !joined.is_empty() {
            msg["reasoning_content"] = json!(joined);
        }
    }
    if !m.tool_calls.is_empty() {
        msg["tool_calls"] = json!(m
            .tool_calls
            .iter()
            .map(|c| json!({
                "id": c.id,
                "type": "function",
                "function": { "name": c.name, "arguments": c.arguments },
            }))
            .collect::<Vec<_>>());
    }
    msg
}

fn openai_tool(tool: &ToolDef) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": tool.name,
            "description": tool.description,
            "parameters": tool_schema(tool),
        },
    })
}

/// Codex 的语法工具（`exec` / `apply_patch`）没有 JSON 参数。发给只懂 function 的上游时
/// 给一个 `{ input: string }` 的壳，回程再由序列化层拆回 custom_tool_call。
/// 同时把缺顶层 `type: "object"` 或带顶层 `anyOf`/`oneOf`/`allOf` 的 MCP / Pydantic 工具参数收敛成标准对象结构，
/// 避免 Anthropic / OpenAI / Gemini 因顶层联合类型直接回 400。
fn tool_schema(tool: &ToolDef) -> Value {
    if tool.grammar || tool.parameters.is_null() {
        return json!({
            "type": "object",
            "properties": { "input": { "type": "string" } },
            "required": ["input"],
        });
    }
    normalize_object_schema(&tool.parameters)
}

fn normalize_object_schema(raw: &Value) -> Value {
    let Some(orig) = raw.as_object() else {
        return json!({ "type": "object", "properties": {} });
    };
    let mut map = orig.clone();
    for combinator in ["anyOf", "oneOf", "allOf"] {
        let Some(variants) = map.remove(combinator).and_then(|v| match v {
            Value::Array(a) => Some(a),
            _ => None,
        }) else {
            continue;
        };
        let mut merged_props = map
            .remove("properties")
            .and_then(|v| match v {
                Value::Object(m) => Some(m),
                _ => None,
            })
            .unwrap_or_default();
        let mut common_req: Option<Vec<String>> = None;
        for var in &variants {
            let Some(vo) = var.as_object() else { continue };
            if let Some(vp) = vo.get("properties").and_then(Value::as_object) {
                for (k, v) in vp {
                    merged_props.entry(k.clone()).or_insert_with(|| v.clone());
                }
            }
            let vreq: Vec<String> = vo
                .get("required")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            if combinator == "allOf" {
                let acc = common_req.get_or_insert_with(Vec::new);
                for r in vreq {
                    if !acc.contains(&r) {
                        acc.push(r);
                    }
                }
            } else {
                match &mut common_req {
                    None => common_req = Some(vreq),
                    Some(acc) => acc.retain(|k| vreq.contains(k)),
                }
            }
        }
        map.insert("properties".into(), Value::Object(merged_props));
        if let Some(reqs) = common_req.filter(|r| !r.is_empty()) {
            let mut existing: Vec<String> = map
                .get("required")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            for r in reqs {
                if !existing.contains(&r) {
                    existing.push(r);
                }
            }
            map.insert(
                "required".into(),
                Value::Array(existing.into_iter().map(Value::String).collect()),
            );
        }
    }
    if !map.contains_key("type") {
        map.insert("type".into(), json!("object"));
    }
    if map.get("type").and_then(Value::as_str) == Some("object") && !map.contains_key("properties")
    {
        map.insert("properties".into(), json!({}));
    }
    Value::Object(map)
}

fn openai_tool_choice(choice: &ToolChoice) -> Value {
    match choice {
        ToolChoice::Auto => json!("auto"),
        ToolChoice::None => json!("none"),
        ToolChoice::Required => json!("required"),
        ToolChoice::Tool(name) => json!({ "type": "function", "function": { "name": name } }),
    }
}

fn content_to_blocks(content: Value) -> Vec<Value> {
    match content {
        Value::Array(arr) => arr,
        Value::String(s) => {
            if s.is_empty() {
                Vec::new()
            } else {
                vec![json!({ "type": "text", "text": s })]
            }
        }
        _ => Vec::new(),
    }
}

fn push_anthropic_message(messages: &mut Vec<Value>, msg: Value) {
    let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
    let prev_role = messages
        .last()
        .and_then(|p| p.get("role"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if role == "user" && prev_role == "user" {
        let prev = messages.pop().expect("prev user");
        let mut combined = content_to_blocks(prev.get("content").cloned().unwrap_or(Value::Null));
        combined.extend(content_to_blocks(
            msg.get("content").cloned().unwrap_or(Value::Null),
        ));
        let mut tool_results = Vec::new();
        let mut rest = Vec::new();
        for b in combined {
            if b.get("type").and_then(Value::as_str) == Some("tool_result") {
                tool_results.push(b);
            } else {
                rest.push(b);
            }
        }
        tool_results.extend(rest);
        if tool_results.is_empty() {
            tool_results.push(json!({ "type": "text", "text": " " }));
        }
        messages.push(json!({ "role": "user", "content": tool_results }));
    } else if role == "assistant" && prev_role == "assistant" {
        let prev = messages.pop().expect("prev assistant");
        let mut combined = content_to_blocks(prev.get("content").cloned().unwrap_or(Value::Null));
        combined.extend(content_to_blocks(
            msg.get("content").cloned().unwrap_or(Value::Null),
        ));
        let mut thoughts = Vec::new();
        let mut texts = Vec::new();
        let mut tools = Vec::new();
        for b in combined {
            match b.get("type").and_then(Value::as_str) {
                Some("thinking" | "redacted_thinking") => thoughts.push(b),
                Some("tool_use") => tools.push(b),
                _ => texts.push(b),
            }
        }
        thoughts.extend(texts);
        thoughts.extend(tools);
        if thoughts.is_empty() {
            thoughts.push(json!({ "type": "text", "text": " " }));
        }
        messages.push(json!({ "role": "assistant", "content": thoughts }));
    } else {
        messages.push(msg);
    }
}

fn anthropic_messages(request: &ChatRequest) -> (String, Vec<Value>) {
    let mut system = String::new();
    let mut messages = Vec::new();
    for m in &request.messages {
        match m.role {
            Role::System => {
                if !system.is_empty() {
                    system.push('\n');
                }
                system.push_str(&m.text);
            }
            Role::User => push_anthropic_message(&mut messages, anthropic_user(m)),
            Role::Assistant => push_anthropic_message(&mut messages, anthropic_assistant(m)),
            Role::Tool => {
                let blocks: Vec<Value> = m
                    .tool_results
                    .iter()
                    .map(|r| {
                        json!({
                            "type": "tool_result",
                            "tool_use_id": r.tool_call_id,
                            "content": anthropic_tool_result_content(r),
                            "is_error": r.is_error,
                        })
                    })
                    .collect();
                if !blocks.is_empty() {
                    push_anthropic_message(
                        &mut messages,
                        json!({ "role": "user", "content": blocks }),
                    );
                }
            }
        }
    }
    (system, messages)
}

fn anthropic_user(m: &Message) -> Value {
    if m.images.is_empty() {
        if m.text.is_empty() {
            return json!({ "role": "user", "content": [{ "type": "text", "text": " " }] });
        }
        return json!({ "role": "user", "content": m.text });
    }
    let mut blocks = Vec::new();
    if !m.text.is_empty() {
        blocks.push(json!({ "type": "text", "text": m.text }));
    }
    for img in &m.images {
        blocks.push(anthropic_media_block(img));
    }
    if blocks.is_empty() {
        blocks.push(json!({ "type": "text", "text": " " }));
    }
    json!({ "role": "user", "content": blocks })
}

fn anthropic_assistant(m: &Message) -> Value {
    if m.tool_calls.is_empty() && m.reasoning.is_empty() {
        return json!({ "role": "assistant", "content": m.text });
    }
    let mut blocks = Vec::new();
    for r in &m.reasoning {
        if let Some(data) = r.redacted.as_deref().filter(|d| !d.is_empty()) {
            blocks.push(json!({ "type": "redacted_thinking", "data": data }));
        } else if !r.text.is_empty() || r.signature.is_some() {
            blocks.push(json!({
                "type": "thinking",
                "thinking": r.text,
                "signature": r.signature.clone().unwrap_or_default(),
            }));
        }
    }
    if !m.text.is_empty() {
        blocks.push(json!({ "type": "text", "text": m.text }));
    }
    for c in &m.tool_calls {
        let input = serde_json::from_str::<Value>(&c.arguments).unwrap_or(json!({}));
        blocks.push(json!({
            "type": "tool_use",
            "id": c.id,
            "name": c.name,
            "input": input,
        }));
    }
    json!({ "role": "assistant", "content": blocks })
}

fn anthropic_tool(tool: &ToolDef) -> Value {
    json!({
        "name": tool.name,
        "description": tool.description,
        "input_schema": tool_schema(tool),
    })
}

fn anthropic_tool_choice(choice: &ToolChoice) -> Value {
    match choice {
        ToolChoice::Auto => json!({ "type": "auto" }),
        ToolChoice::None => json!({ "type": "none" }),
        ToolChoice::Required => json!({ "type": "any" }),
        ToolChoice::Tool(name) => json!({ "type": "tool", "name": name }),
    }
}

fn responses_input(request: &ChatRequest) -> (String, Vec<Value>) {
    let mut instructions = String::new();
    let mut input = Vec::new();
    for m in &request.messages {
        match m.role {
            Role::System => {
                if !instructions.is_empty() {
                    instructions.push('\n');
                }
                instructions.push_str(&m.text);
            }
            Role::User => {
                let mut content = Vec::new();
                if !m.text.is_empty() || m.images.is_empty() {
                    content.push(json!({ "type": "input_text", "text": m.text }));
                }
                for img in &m.images {
                    content.push(responses_media_part(img));
                }
                input.push(json!({ "type": "message", "role": "user", "content": content }));
            }
            Role::Assistant => {
                if !m.text.is_empty() {
                    input.push(json!({
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": m.text }],
                    }));
                }
                for c in &m.tool_calls {
                    input.push(json!({
                        "type": "function_call",
                        "call_id": c.id,
                        "name": c.name,
                        "arguments": c.arguments,
                    }));
                }
            }
            Role::Tool => {
                for r in &m.tool_results {
                    input.push(json!({
                        "type": "function_call_output",
                        "call_id": r.tool_call_id,
                        "output": responses_tool_output(r),
                    }));
                }
            }
        }
    }
    (instructions, input)
}

fn responses_tool(tool: &ToolDef) -> Value {
    json!({
        "type": "function",
        "name": tool.name,
        "description": tool.description,
        "parameters": tool_schema(tool),
    })
}

fn responses_tool_choice(choice: &ToolChoice) -> Value {
    match choice {
        ToolChoice::Auto => json!("auto"),
        ToolChoice::None => json!("none"),
        ToolChoice::Required => json!("required"),
        ToolChoice::Tool(name) => json!({ "type": "function", "name": name }),
    }
}

struct ToolAcc {
    id: String,
    name: String,
    arguments: String,
}

struct Acc {
    text: String,
    thinking: String,
    thinking_signature: Option<String>,
    redacted_thinking: Option<String>,
    tools: Vec<ToolAcc>,
    /// 仅 Anthropic SSE → Chat 流启用，首帧与最终结果用同一份 OAuth 工具名映射。
    chat_tool_names: Option<ToolMap>,
    usage: Usage,
    usage_measured: bool,
    finish: FinishReason,
    started: Instant,
    ttft: Option<Instant>,
    /// Anthropic / Responses 当前正在写参数的工具下标（兜底）。
    tool_index: Option<usize>,
    /// Responses 并行工具调用：按 `output_index` 与 `item_id` 精确对位，防止参数串台。
    resp_tool_by_output_index: HashMap<u64, usize>,
    resp_tool_by_item_id: HashMap<String, usize>,
    /// 行内 DSML / XML 工具调用流式过滤器（开启了工具声明时启用）。
    dsml_filter: Option<crate::dsml::DsmlStreamFilter>,
    /// 流里报的错（HTTP 200 之后才出的那种）。
    error: Option<(UpstreamKind, u16, String)>,
}

impl Acc {
    fn new(started: Instant) -> Self {
        Self {
            text: String::new(),
            thinking: String::new(),
            thinking_signature: None,
            redacted_thinking: None,
            tools: Vec::new(),
            chat_tool_names: None,
            usage: Usage::default(),
            usage_measured: false,
            finish: FinishReason::Stop,
            started,
            ttft: None,
            tool_index: None,
            resp_tool_by_output_index: HashMap::new(),
            resp_tool_by_item_id: HashMap::new(),
            dsml_filter: None,
            error: None,
        }
    }

    fn emitted(&self) -> bool {
        !self.text.is_empty()
            || !self.thinking.is_empty()
            || !self.tools.is_empty()
            || self.redacted_thinking.is_some()
    }

    fn mark(&mut self) {
        if self.ttft.is_none() {
            self.ttft = Some(Instant::now());
        }
    }

    fn push_text(&mut self, s: &str, on_delta: &mut dyn FnMut(Delta)) {
        if s.is_empty() {
            return;
        }
        if let Some(ref mut filter) = self.dsml_filter {
            let (visible, calls) = filter.push(s);
            if !visible.is_empty() {
                self.mark();
                self.text.push_str(&visible);
                on_delta(Delta::Text(visible));
            }
            self.emit_dsml_calls(calls, on_delta);
            return;
        }
        self.mark();
        self.text.push_str(s);
        on_delta(Delta::Text(s.to_string()));
    }

    fn flush_dsml(&mut self, on_delta: &mut dyn FnMut(Delta)) {
        let Some(mut filter) = self.dsml_filter.take() else {
            return;
        };
        let (tail_text, calls) = filter.finish();
        if !tail_text.is_empty() {
            self.mark();
            self.text.push_str(&tail_text);
            on_delta(Delta::Text(tail_text));
        }
        self.emit_dsml_calls(calls, on_delta);
    }

    fn emit_dsml_calls(&mut self, calls: Vec<ToolCall>, on_delta: &mut dyn FnMut(Delta)) {
        if calls.is_empty() {
            return;
        }
        for call in calls {
            self.mark();
            let block_index = self.tools.len();
            self.tools.push(ToolAcc {
                id: call.id.clone(),
                name: call.name.clone(),
                arguments: call.arguments.clone(),
            });
            on_delta(Delta::ToolStart {
                block_index,
                id: call.id,
                name: call.name,
            });
            on_delta(Delta::ToolArguments {
                block_index,
                fragment: call.arguments,
            });
        }
    }

    fn push_thinking(&mut self, s: &str, on_delta: &mut dyn FnMut(Delta)) {
        if s.is_empty() {
            return;
        }
        self.mark();
        self.thinking.push_str(s);
        on_delta(Delta::Thinking(s.to_string()));
    }

    fn tool_slot(&mut self, index: usize) -> &mut ToolAcc {
        self.mark();
        while self.tools.len() <= index {
            self.tools.push(ToolAcc {
                id: String::new(),
                name: String::new(),
                arguments: String::new(),
            });
        }
        &mut self.tools[index]
    }

    fn fail(&mut self, v: &Value) {
        let message = error_message(v).unwrap_or_else(|| snippet(&v.to_string()));
        // Anthropic 的流内错误带着明确的类型，先信它。尤其是 overloaded_error：那是上游整体过载，
        // 每个号都会撞上，不能当成这个号限流去冷却、换号（会一发请求罚掉一串好号）。
        let typed = match v.pointer("/error/type").and_then(Value::as_str) {
            Some("overloaded_error") => Some((UpstreamKind::Upstream, 529)),
            Some("rate_limit_error") => Some((UpstreamKind::RateLimit, 429)),
            Some("authentication_error") => Some((UpstreamKind::Auth, 401)),
            Some("permission_error") => Some((UpstreamKind::Forbidden, 403)),
            Some("billing_error") => Some((UpstreamKind::Quota, 402)),
            Some("api_error") => Some((UpstreamKind::Upstream, 500)),
            _ => None,
        };
        let coded = extract_error_code(v).and_then(|code| match code {
            1000..=1005 | 401 => Some((UpstreamKind::Auth, 401)),
            1113 | 402 => Some((UpstreamKind::Quota, 402)),
            1302..=1310 | 429 => Some((UpstreamKind::RateLimit, 429)),
            403 => Some((classify(403, &message), 403)),
            404 => Some((UpstreamKind::ModelUnsupported, 404)),
            _ => None,
        });
        let (kind, status) = typed
            .or(coded)
            .or_else(|| {
                message
                    .to_lowercase()
                    .contains("overloaded")
                    .then_some((UpstreamKind::Upstream, 529))
            })
            .unwrap_or_else(|| {
                let kind = classify(0, &message);
                (kind, status_of(kind))
            });
        self.error = Some((kind, status, message));
    }

    fn finish(&mut self, target: &Target) -> Completion {
        let tool_calls = std::mem::take(&mut self.tools)
            .into_iter()
            .filter(|t| !t.name.is_empty() || !t.arguments.is_empty())
            .map(|t| ToolCall {
                id: t.id,
                name: t.name,
                arguments: if t.arguments.is_empty() {
                    "{}".into()
                } else {
                    t.arguments
                },
            })
            .collect::<Vec<_>>();
        let finish = if !tool_calls.is_empty() && self.finish != FinishReason::Length {
            FinishReason::ToolCalls
        } else {
            self.finish
        };
        Completion {
            text: std::mem::take(&mut self.text),
            thinking: std::mem::take(&mut self.thinking),
            tool_calls,
            finish_reason: finish,
            usage: self.usage,
            usage_measured: self.usage_measured,
            routed_model: Some(target.upstream_model.clone()),
            ttft_ms: self
                .ttft
                .map(|t| t.duration_since(self.started).as_millis() as u64),
            turn_ms: self.started.elapsed().as_millis() as u64,
            raw_response: None,
            thinking_signature: self.thinking_signature.take(),
            redacted_thinking: self.redacted_thinking.take(),
        }
    }
}

fn extract_error_code(v: &Value) -> Option<i64> {
    v.get("code")
        .or_else(|| v.pointer("/error/code"))
        .and_then(|c| {
            c.as_i64()
                .or_else(|| c.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
        })
}

/// 识别智谱或中转站在 HTTP 200 里包回来的错误 JSON（如 `{"success":false,"code":1302,"msg":"..."}`）。
fn is_wrapped_error_json(v: &Value) -> bool {
    if v.get("success") == Some(&Value::Bool(false)) {
        return true;
    }
    let has_normal_payload = v.get("choices").is_some()
        || v.get("candidates").is_some()
        || v.get("content").is_some()
        || v.get("output").is_some()
        || v.get("delta").is_some()
        || v.get("type").is_some()
        || v.get("id").is_some()
        || v.get("usage").is_some()
        || v.get("usageMetadata").is_some();
    !has_normal_payload
        && extract_error_code(v).is_some_and(|code| code != 0 && code != 200)
        && (v.get("msg").is_some() || v.get("message").is_some())
}

fn apply_piece(
    format: ApiFormat,
    event: &str,
    v: &Value,
    acc: &mut Acc,
    on_delta: &mut dyn FnMut(Delta),
) {
    if is_wrapped_error_json(v) {
        acc.fail(v);
        return;
    }
    match format {
        ApiFormat::OpenaiChat => apply_chat(v, acc, on_delta),
        ApiFormat::Anthropic => apply_anthropic(event, v, acc, on_delta),
        ApiFormat::OpenaiResponses => apply_responses(event, v, acc, on_delta),
        ApiFormat::Gemini => apply_gemini(v, acc, on_delta),
    }
}

fn apply_gemini(v: &Value, acc: &mut Acc, on_delta: &mut dyn FnMut(Delta)) {
    if v.get("error").is_some_and(|e| !e.is_null()) {
        acc.fail(v);
        return;
    }
    if let Some(u) = v
        .get("usageMetadata")
        .or_else(|| v.get("usage_metadata"))
        .and_then(Value::as_object)
    {
        let u32_of = |a: &str, b: &str| {
            u.get(a)
                .or_else(|| u.get(b))
                .and_then(Value::as_u64)
                .map(|n| n.min(u32::MAX as u64) as u32)
        };
        if let Some(inp) = u32_of("promptTokenCount", "prompt_token_count") {
            acc.usage.input_tokens = inp;
            acc.usage.input_basis = InputBasis::IncludesCache;
            acc.usage_measured = true;
        }
        if let Some(out) = u32_of("candidatesTokenCount", "candidates_token_count") {
            acc.usage.output_tokens = out;
            acc.usage_measured = true;
        }
        if let Some(cached) = u32_of("cachedContentTokenCount", "cached_content_token_count") {
            acc.usage.cache_read_tokens = cached;
        }
        if let Some(thoughts) = u32_of("thoughtsTokenCount", "thoughts_token_count") {
            acc.usage.reasoning_tokens = thoughts;
        }
    }

    let Some(cand) = v.pointer("/candidates/0") else {
        return;
    };
    if let Some(reason) = cand
        .get("finishReason")
        .or_else(|| cand.get("finish_reason"))
        .and_then(Value::as_str)
    {
        acc.finish = match reason {
            "MAX_TOKENS" => FinishReason::Length,
            "SAFETY" | "PROHIBITED_CONTENT" | "BLOCKLIST" | "RECITATION" => {
                FinishReason::ContentFilter
            }
            _ => FinishReason::Stop,
        };
    }
    let Some(parts) = cand.pointer("/content/parts").and_then(Value::as_array) else {
        return;
    };
    for part in parts {
        let Some(po) = part.as_object() else { continue };
        if po.get("thought").and_then(Value::as_bool) == Some(true) {
            if let Some(t) = po.get("text").and_then(Value::as_str) {
                acc.push_thinking(t, on_delta);
            }
            if let Some(sig) = po
                .get("thoughtSignature")
                .or_else(|| po.get("thought_signature"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                acc.thinking_signature = Some(sig.to_string());
                on_delta(Delta::ThinkingSignature(sig.to_string()));
            }
            continue;
        }
        if let Some(fc) = po
            .get("functionCall")
            .or_else(|| po.get("function_call"))
            .and_then(Value::as_object)
        {
            let name = fc
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if !name.is_empty() {
                let idx = acc.tools.len();
                let id = fc
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| crate::inbound::random_id("call"));
                let args = fc
                    .get("args")
                    .map(Value::to_string)
                    .unwrap_or_else(|| "{}".to_string());
                let slot = acc.tool_slot(idx);
                slot.id = id;
                slot.name = name;
                slot.arguments = args;
            }
            continue;
        }
        if let Some(t) = po.get("text").and_then(Value::as_str) {
            acc.push_text(t, on_delta);
        }
    }
}

fn apply_chat(v: &Value, acc: &mut Acc, on_delta: &mut dyn FnMut(Delta)) {
    if v.get("error").is_some_and(|e| !e.is_null()) {
        acc.fail(v);
        return;
    }
    if let Some(u) = v.get("usage").filter(|u| !u.is_null()) {
        take_openai_usage(u, acc);
    }
    let Some(choice) = v.pointer("/choices/0") else {
        return;
    };
    if let Some(reason) = choice
        .get("finish_reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|r| !r.is_empty())
    {
        acc.finish = map_finish(reason);
    }
    let delta = choice.get("delta").or_else(|| choice.get("message"));
    let Some(delta) = delta else { return };
    // DeepSeek 叫 reasoning_content，OpenRouter 叫 reasoning，GitHub Copilot Claude 叫 reasoning_text。
    for key in ["reasoning_content", "reasoning", "reasoning_text"] {
        if let Some(s) = delta.get(key).and_then(Value::as_str) {
            acc.push_thinking(s, on_delta);
        }
    }
    if let Some(s) = delta.get("content").and_then(Value::as_str) {
        acc.push_text(s, on_delta);
    }
    if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
        for (pos, call) in calls.iter().enumerate() {
            let index = call
                .get("index")
                .and_then(Value::as_u64)
                .map(|i| i as usize)
                .unwrap_or(pos);
            let slot = acc.tool_slot(index);
            if let Some(id) = call.get("id").and_then(Value::as_str) {
                if !id.is_empty() {
                    slot.id = id.to_string();
                }
            }
            if let Some(name) = call.pointer("/function/name").and_then(Value::as_str) {
                if !name.is_empty() {
                    slot.name = name.to_string();
                }
            }
            if let Some(args) = call.pointer("/function/arguments").and_then(Value::as_str) {
                slot.arguments.push_str(args);
            }
        }
    }
}

fn apply_anthropic(event: &str, v: &Value, acc: &mut Acc, on_delta: &mut dyn FnMut(Delta)) {
    let kind = if event.is_empty() {
        v.get("type").and_then(Value::as_str).unwrap_or("")
    } else {
        event
    };
    match kind {
        "error" => acc.fail(v),
        "content_block_start" => {
            let block = v.get("content_block");
            match block.and_then(|b| b.get("type")).and_then(Value::as_str) {
                Some("tool_use") => {
                    let index = v
                        .get("index")
                        .and_then(Value::as_u64)
                        .unwrap_or(acc.tools.len() as u64) as usize;
                    let name = block.and_then(|b| b.get("name")).and_then(Value::as_str);
                    let chat_name = acc
                        .chat_tool_names
                        .as_ref()
                        .and_then(|map| name.map(|n| map.restore(n)));
                    let slot = acc.tool_slot(index);
                    if let Some(id) = block.and_then(|b| b.get("id")).and_then(Value::as_str) {
                        slot.id = id.to_string();
                    }
                    if let Some(name) = name {
                        slot.name = name.to_string();
                    }
                    if let Some(name) = chat_name {
                        if slot.id.is_empty() {
                            slot.id = crate::inbound::random_id("call");
                        }
                        on_delta(Delta::ToolStart {
                            block_index: index,
                            id: slot.id.clone(),
                            name,
                        });
                    }
                    acc.tool_index = Some(index);
                }
                Some("redacted_thinking") => {
                    if let Some(data) = block
                        .and_then(|b| b.get("data"))
                        .and_then(Value::as_str)
                        .filter(|d| !d.is_empty())
                    {
                        acc.mark();
                        acc.redacted_thinking = Some(data.to_string());
                        on_delta(Delta::RedactedThinking(data.to_string()));
                    }
                }
                _ => {}
            }
        }
        "content_block_delta" => {
            let delta = v.get("delta");
            let ty = delta
                .and_then(|d| d.get("type"))
                .and_then(Value::as_str)
                .unwrap_or("");
            match ty {
                "text_delta" => {
                    if let Some(s) = delta.and_then(|d| d.get("text")).and_then(Value::as_str) {
                        acc.push_text(s, on_delta);
                    }
                }
                "thinking_delta" => {
                    if let Some(s) = delta
                        .and_then(|d| d.get("thinking"))
                        .and_then(Value::as_str)
                    {
                        acc.push_thinking(s, on_delta);
                    }
                }
                "signature_delta" => {
                    if let Some(sig) = delta
                        .and_then(|d| d.get("signature"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        acc.thinking_signature = Some(sig.to_string());
                        on_delta(Delta::ThinkingSignature(sig.to_string()));
                    }
                }
                "input_json_delta" => {
                    if let Some(s) = delta
                        .and_then(|d| d.get("partial_json"))
                        .and_then(Value::as_str)
                    {
                        let index = v
                            .get("index")
                            .and_then(Value::as_u64)
                            .map(|i| i as usize)
                            .or(acc.tool_index)
                            .unwrap_or(0);
                        let chat = acc.chat_tool_names.is_some();
                        let slot = acc.tool_slot(index);
                        slot.arguments.push_str(s);
                        if chat && !s.is_empty() {
                            on_delta(Delta::ToolArguments {
                                block_index: index,
                                fragment: s.to_string(),
                            });
                        }
                    }
                }
                _ => {}
            }
        }
        "content_block_stop" if acc.chat_tool_names.is_some() => {
            let index = v
                .get("index")
                .and_then(Value::as_u64)
                .map(|i| i as usize)
                .or(acc.tool_index);
            if let Some(index) = index {
                if let Some(slot) = acc
                    .tools
                    .get_mut(index)
                    .filter(|s| !s.name.is_empty() && s.arguments.is_empty())
                {
                    slot.arguments.push_str("{}");
                    on_delta(Delta::ToolArguments {
                        block_index: index,
                        fragment: "{}".into(),
                    });
                }
            }
        }
        "message_delta" => {
            if let Some(reason) = v.pointer("/delta/stop_reason").and_then(Value::as_str) {
                acc.finish = match reason {
                    "max_tokens" => FinishReason::Length,
                    "tool_use" => FinishReason::ToolCalls,
                    _ => FinishReason::Stop,
                };
            }
            if let Some(u) = v.get("usage") {
                take_anthropic_usage(u, acc);
            }
        }
        "message_start" => {
            if let Some(u) = v.pointer("/message/usage") {
                take_anthropic_usage(u, acc);
            }
        }
        _ => {
            // 非流式的整段 message。
            if let Some(blocks) = v.pointer("/content").and_then(Value::as_array) {
                for block in blocks {
                    match block.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            if let Some(s) = block.get("text").and_then(Value::as_str) {
                                acc.push_text(s, on_delta);
                            }
                        }
                        Some("thinking") => {
                            if let Some(s) = block.get("thinking").and_then(Value::as_str) {
                                acc.push_thinking(s, on_delta);
                            }
                            if let Some(sig) = block
                                .get("signature")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                            {
                                acc.thinking_signature = Some(sig.to_string());
                                on_delta(Delta::ThinkingSignature(sig.to_string()));
                            }
                        }
                        Some("redacted_thinking") => {
                            if let Some(data) = block
                                .get("data")
                                .and_then(Value::as_str)
                                .filter(|d| !d.is_empty())
                            {
                                acc.mark();
                                acc.redacted_thinking = Some(data.to_string());
                                on_delta(Delta::RedactedThinking(data.to_string()));
                            }
                        }
                        Some("tool_use") => {
                            let index = acc.tools.len();
                            let slot = acc.tool_slot(index);
                            slot.id = block
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            slot.name = block
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            if let Some(input) = block.get("input") {
                                slot.arguments = input.to_string();
                            }
                        }
                        _ => {}
                    }
                }
                if let Some(reason) = v.get("stop_reason").and_then(Value::as_str) {
                    acc.finish = match reason {
                        "max_tokens" => FinishReason::Length,
                        "tool_use" => FinishReason::ToolCalls,
                        _ => FinishReason::Stop,
                    };
                }
            }
            if let Some(u) = v.get("usage") {
                take_anthropic_usage(u, acc);
            }
        }
    }
}

fn resolve_responses_tool_slot(v: &Value, acc: &mut Acc) -> usize {
    if let Some(item_id) = v
        .get("item_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        if let Some(&idx) = acc.resp_tool_by_item_id.get(item_id) {
            return idx;
        }
    }
    if let Some(out_idx) = v.get("output_index").and_then(Value::as_u64) {
        if let Some(&idx) = acc.resp_tool_by_output_index.get(&out_idx) {
            return idx;
        }
    }
    if v.get("item_id").is_none() && v.get("output_index").is_none() {
        if let Some(idx) = acc.tool_index {
            return idx;
        }
    }
    let idx = acc.tools.len();
    if let Some(out_idx) = v.get("output_index").and_then(Value::as_u64) {
        acc.resp_tool_by_output_index.insert(out_idx, idx);
    }
    if let Some(item_id) = v
        .get("item_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        acc.resp_tool_by_item_id.insert(item_id.to_string(), idx);
    }
    acc.tool_slot(idx);
    idx
}

fn apply_responses(event: &str, v: &Value, acc: &mut Acc, on_delta: &mut dyn FnMut(Delta)) {
    let kind = if event.is_empty() {
        v.get("type").and_then(Value::as_str).unwrap_or("")
    } else {
        event
    };
    match kind {
        "error" | "response.failed" => {
            let inner = v.pointer("/response/error").unwrap_or(v);
            acc.fail(inner);
        }
        "response.output_text.delta" => {
            if let Some(s) = v.get("delta").and_then(Value::as_str) {
                acc.push_text(s, on_delta);
            }
        }
        "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
            if let Some(s) = v.get("delta").and_then(Value::as_str) {
                acc.push_thinking(s, on_delta);
            }
        }
        "response.output_item.added" => {
            let item = v.get("item");
            if item.and_then(|i| i.get("type")).and_then(Value::as_str) == Some("function_call") {
                let index = acc.tools.len();
                if let Some(out_idx) = v.get("output_index").and_then(Value::as_u64) {
                    acc.resp_tool_by_output_index.insert(out_idx, index);
                }
                if let Some(item_id) = item
                    .and_then(|i| i.get("id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    acc.resp_tool_by_item_id.insert(item_id.to_string(), index);
                }
                let slot = acc.tool_slot(index);
                slot.id = item
                    .and_then(|i| i.get("call_id").or_else(|| i.get("id")))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                slot.name = item
                    .and_then(|i| i.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                acc.tool_index = Some(index);
            }
        }
        "response.function_call_arguments.delta" => {
            if let Some(s) = v.get("delta").and_then(Value::as_str) {
                let index = resolve_responses_tool_slot(v, acc);
                acc.tool_slot(index).arguments.push_str(s);
            }
        }
        "response.function_call_arguments.done" => {
            if let Some(s) = v.get("arguments").and_then(Value::as_str) {
                let index = resolve_responses_tool_slot(v, acc);
                let slot = acc.tool_slot(index);
                if slot.arguments.is_empty() {
                    slot.arguments = s.to_string();
                }
            }
        }
        "response.completed" | "response.incomplete" => {
            let response = v.get("response").unwrap_or(v);
            finish_responses(kind, response, acc, on_delta);
        }
        _ => {
            // 非流式：整个 response 对象。
            if v.get("object").and_then(Value::as_str) == Some("response") {
                let status = v.get("status").and_then(Value::as_str).unwrap_or("");
                let kind = if status == "incomplete" {
                    "response.incomplete"
                } else {
                    "response.completed"
                };
                finish_responses(kind, v, acc, on_delta);
            }
        }
    }
}

fn finish_responses(kind: &str, response: &Value, acc: &mut Acc, on_delta: &mut dyn FnMut(Delta)) {
    if let Some(u) = response.get("usage") {
        take_responses_usage(u, acc);
    }
    if kind == "response.incomplete" {
        acc.finish = FinishReason::Length;
    }
    // 流里已经收过增量就不再从终态里重拼一遍。
    if acc.emitted() {
        return;
    }
    let Some(items) = response.get("output").and_then(Value::as_array) else {
        return;
    };
    for item in items {
        match item.get("type").and_then(Value::as_str) {
            Some("message") => {
                if let Some(parts) = item.get("content").and_then(Value::as_array) {
                    for part in parts {
                        if let Some(s) = part.get("text").and_then(Value::as_str) {
                            acc.push_text(s, on_delta);
                        }
                    }
                }
            }
            Some("function_call") => {
                let index = acc.tools.len();
                let slot = acc.tool_slot(index);
                slot.id = item
                    .get("call_id")
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                slot.name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                slot.arguments = item
                    .get("arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
            }
            _ => {}
        }
    }
}

fn take_openai_usage(u: &Value, acc: &mut Acc) {
    acc.usage_measured = true;
    acc.usage.input_basis = InputBasis::IncludesCache;
    acc.usage.input_tokens = num(u.get("prompt_tokens"));
    acc.usage.output_tokens = num(u.get("completion_tokens"));
    acc.usage.cache_read_tokens = num(u.pointer("/prompt_tokens_details/cached_tokens"));
    acc.usage.reasoning_tokens = num(u.pointer("/completion_tokens_details/reasoning_tokens"));
}

fn take_anthropic_usage(u: &Value, acc: &mut Acc) {
    acc.usage_measured = true;
    acc.usage.input_basis = InputBasis::ExcludesCache;
    if let Some(n) = u.get("input_tokens").and_then(Value::as_u64) {
        acc.usage.input_tokens = n as u32;
    }
    if let Some(n) = u.get("output_tokens").and_then(Value::as_u64) {
        acc.usage.output_tokens = n as u32;
    }
    if let Some(n) = u.get("cache_read_input_tokens").and_then(Value::as_u64) {
        acc.usage.cache_read_tokens = n as u32;
    }
    if let Some(n) = u.get("cache_creation_input_tokens").and_then(Value::as_u64) {
        acc.usage.cache_write_tokens = n as u32;
    }
}

fn take_responses_usage(u: &Value, acc: &mut Acc) {
    acc.usage_measured = true;
    acc.usage.input_basis = InputBasis::IncludesCache;
    acc.usage.input_tokens = num(u.get("input_tokens"));
    acc.usage.output_tokens = num(u.get("output_tokens"));
    acc.usage.cache_read_tokens = num(u.pointer("/input_tokens_details/cached_tokens"));
    acc.usage.reasoning_tokens = num(u.pointer("/output_tokens_details/reasoning_tokens"));
}

fn num(v: Option<&Value>) -> u32 {
    v.and_then(Value::as_u64).unwrap_or(0) as u32
}

fn map_finish(reason: &str) -> FinishReason {
    match reason {
        "length" => FinishReason::Length,
        "tool_calls" | "function_call" => FinishReason::ToolCalls,
        "content_filter" => FinishReason::ContentFilter,
        _ => FinishReason::Stop,
    }
}

fn snippet(body: &str) -> String {
    body.chars().filter(|c| !c.is_control()).take(240).collect()
}

/// 各家报错的写法：`{error:{message}}`、`{error:"..."}`、`{message}`、`{msg}`、Anthropic 的
/// `{type:"error",error:{type,message}}`。
fn error_message(v: &Value) -> Option<String> {
    let pick = |v: &Value| -> Option<String> {
        v.get("message")
            .or_else(|| v.get("msg"))
            .or_else(|| v.get("detail"))
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    match v.get("error") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(e @ Value::Object(_)) => pick(e),
        _ => pick(v),
    }
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty())
}

/// 同一个状态码各家意思不一样：国产中转常拿 403 说「余额不足」、拿 400 说「模型不存在」。
/// 分错类的代价是具体的——余额不足按「没权限」处理就不会换一家，模型不存在按「请求有错」
/// 处理也不会换一家。
fn classify(status: u16, message: &str) -> UpstreamKind {
    let lower = message.to_lowercase();
    let quota = [
        "insufficient",
        "quota",
        "balance",
        "credit",
        "billing",
        "extra usage",
        "exceeded your current",
        "余额",
        "额度",
        "欠费",
        "充值",
        "积分",
    ]
    .iter()
    .any(|w| lower.contains(w));
    let model = ["model", "模型"].iter().any(|w| lower.contains(w))
        && [
            "not found",
            "not exist",
            "does not exist",
            "unsupported",
            "not supported",
            "invalid model",
            "no such",
            "不存在",
            "不支持",
            "无权",
            "未开通",
        ]
        .iter()
        .any(|w| lower.contains(w));
    match status {
        401 => UpstreamKind::Auth,
        402 => UpstreamKind::Quota,
        403 if quota => UpstreamKind::Quota,
        403 => UpstreamKind::Forbidden,
        404 => UpstreamKind::ModelUnsupported,
        408 | 504 => UpstreamKind::Timeout,
        413 => UpstreamKind::BadRequest,
        429 if quota => UpstreamKind::Quota,
        429 => UpstreamKind::RateLimit,
        400 | 422 if model => UpstreamKind::ModelUnsupported,
        400 | 422 => UpstreamKind::BadRequest,
        500..=599 => UpstreamKind::Upstream,
        // 流里报的错没有状态码：按文字认。
        0 if quota => UpstreamKind::Quota,
        // 过载不在这里：它是上游整体的状态，不怪号（见 `Acc::fail`）。
        0 if [
            "rate",
            "too many requests",
            "限流",
            "频率",
            "速率",
            "并发",
            "访问过快",
        ]
        .iter()
        .any(|w| lower.contains(w)) =>
        {
            UpstreamKind::RateLimit
        }
        0 if [
            "unauthorized",
            "invalid api key",
            "invalid token",
            "token expired",
            "token非法",
            "密钥无效",
            "鉴权失败",
        ]
        .iter()
        .any(|w| lower.contains(w)) =>
        {
            UpstreamKind::Auth
        }
        0 if model => UpstreamKind::ModelUnsupported,
        _ => UpstreamKind::Upstream,
    }
}

fn status_of(kind: UpstreamKind) -> u16 {
    match kind {
        UpstreamKind::Auth => 401,
        UpstreamKind::Forbidden => 403,
        UpstreamKind::Quota => 402,
        UpstreamKind::RateLimit | UpstreamKind::Provider => 429,
        UpstreamKind::BadRequest => 400,
        UpstreamKind::ModelUnsupported => 404,
        UpstreamKind::Canceled => 499,
        UpstreamKind::Timeout => 504,
        UpstreamKind::Upstream => 502,
    }
}

fn net_err(target: &Target, timeout: bool, e: &dyn std::fmt::Display) -> UpstreamError {
    if timeout {
        return UpstreamError::new(
            UpstreamKind::Timeout,
            504,
            format!("供应商「{}」超时没响应", target.name),
        );
    }
    UpstreamError::new(
        UpstreamKind::Upstream,
        502,
        format!("连不上供应商「{}」：{e}", target.name),
    )
}

fn http_err(name: &str, status: u16, body: &str) -> UpstreamError {
    let detail = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| error_message(&v))
        .unwrap_or_else(|| snippet(body));
    let kind = classify(status, &detail);
    let message = if detail.is_empty() {
        format!("供应商「{name}」回了 {status}")
    } else {
        format!("供应商「{name}」回了 {status}：{detail}")
    };
    UpstreamError::new(kind, status, message)
}

fn measure_b64_image(b64: &str) -> Option<(u32, u32)> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD
        .decode(b64.trim())
        .ok()
        .and_then(|b| crate::images::measure(&b))
}

fn split_data_url(raw: &str) -> (String, String) {
    let s = raw.trim();
    if let Some((head, b64)) = s.split_once(";base64,") {
        let mime = head.strip_prefix("data:").unwrap_or("image/png").trim();
        return (
            if mime.is_empty() {
                "image/png".into()
            } else {
                mime.into()
            },
            b64.trim().into(),
        );
    }
    ("image/png".into(), s.into())
}

/// 通过 API Key 供应商生成图片（支持 OpenAI `/images/generations` 与 Google Gemini `:generateContent`）。
pub async fn generate_image(
    target: &Target,
    request: &crate::images::ImageRequest,
) -> Result<crate::images::GeneratedImage, UpstreamError> {
    match target.format {
        ApiFormat::Anthropic => Err(UpstreamError::new(
            UpstreamKind::ModelUnsupported,
            400,
            format!(
                "供应商「{}」是 Anthropic 格式，不支持直接出图；请改用 OpenAI 或 Gemini 格式的供应商",
                target.name
            ),
        )),
        ApiFormat::Gemini => {
            let url = key_providers::gemini_model_endpoint(
                &target.base_url,
                &target.upstream_model,
                false,
            );
            let mut parts = Vec::new();
            if !request.prompt.trim().is_empty() {
                parts.push(json!({ "text": request.prompt }));
            }
            for r in &request.references {
                let (mime, data) = split_data_url(r);
                if !data.is_empty() {
                    parts.push(json!({
                        "inlineData": { "mimeType": mime, "data": data }
                    }));
                }
            }
            let body = json!({
                "contents": [{ "role": "user", "parts": parts }],
                "generationConfig": {
                    "responseModalities": ["TEXT", "IMAGE"]
                }
            });
            let resp = send(target, &url, &body, &[], &target.extra_headers).await?;
            let text = read_body(target, resp).await?;
            let v: Value = serde_json::from_str(&text).map_err(|_| {
                UpstreamError::new(
                    UpstreamKind::Upstream,
                    502,
                    format!("供应商「{}」出图回的不是 JSON：{}", target.name, snippet(&text)),
                )
            })?;
            if v.get("error").is_some_and(|e| !e.is_null()) || is_wrapped_error_json(&v) {
                let mut acc = Acc::new(Instant::now());
                acc.fail(&v);
                if let Some((kind, status, msg)) = acc.error {
                    return Err(UpstreamError::new(kind, status, msg));
                }
            }
            let cand_parts = v
                .pointer("/candidates/0/content/parts")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    UpstreamError::new(
                        UpstreamKind::Upstream,
                        502,
                        format!("供应商「{}」没有返回图片数据：{}", target.name, snippet(&text)),
                    )
                })?;
            let mut b64 = String::new();
            let mut mime = String::from("image/png");
            let mut revised = String::new();
            for p in cand_parts {
                if let Some(inline) = p
                    .get("inlineData")
                    .or_else(|| p.get("inline_data"))
                    .and_then(Value::as_object)
                {
                    if let Some(d) = inline.get("data").and_then(Value::as_str) {
                        if !d.trim().is_empty() {
                            b64 = d.trim().to_string();
                            if let Some(m) = inline
                                .get("mimeType")
                                .or_else(|| inline.get("mime_type"))
                                .and_then(Value::as_str)
                                .filter(|s| !s.trim().is_empty())
                            {
                                mime = m.trim().to_string();
                            }
                        }
                    }
                } else if let Some(t) = p.get("text").and_then(Value::as_str) {
                    if !t.trim().is_empty() {
                        if !revised.is_empty() {
                            revised.push('\n');
                        }
                        revised.push_str(t.trim());
                    }
                }
            }
            if b64.is_empty() {
                return Err(UpstreamError::new(
                    UpstreamKind::Upstream,
                    502,
                    format!("供应商「{}」未在响应中附带图片：{}", target.name, snippet(&text)),
                ));
            }
            let size = measure_b64_image(&b64);
            Ok(crate::images::GeneratedImage {
                b64,
                mime,
                size,
                revised_prompt: (!revised.is_empty()).then_some(revised),
            })
        }
        ApiFormat::OpenaiChat | ApiFormat::OpenaiResponses => {
            let models_ep = key_providers::endpoint(&target.base_url, target.format, Endpoint::Models);
            let base = models_ep.strip_suffix("/models").unwrap_or(&models_ep);
            let url = format!("{base}/images/generations");
            let lower_model = target.upstream_model.to_ascii_lowercase();
            let mut body = serde_json::Map::new();
            body.insert("model".into(), json!(target.upstream_model));
            body.insert("prompt".into(), json!(request.prompt));
            body.insert("n".into(), json!(1));
            if lower_model.starts_with("dall-e") {
                body.insert("response_format".into(), json!("b64_json"));
            }
            if let Some(sz) = &request.size {
                body.insert("size".into(), json!(sz));
            }
            if let Some(q) = &request.quality {
                body.insert("quality".into(), json!(q));
            }
            if let Some(bg) = &request.background {
                body.insert("background".into(), json!(bg));
            }
            if let Some(fmt) = &request.output_format {
                body.insert("output_format".into(), json!(fmt));
            }
            let body_val = Value::Object(body);
            let resp = send(target, &url, &body_val, &[], &target.extra_headers).await?;
            let text = read_body(target, resp).await?;
            let v: Value = serde_json::from_str(&text).map_err(|_| {
                UpstreamError::new(
                    UpstreamKind::Upstream,
                    502,
                    format!("供应商「{}」出图回的不是 JSON：{}", target.name, snippet(&text)),
                )
            })?;
            if v.get("error").is_some_and(|e| !e.is_null()) || is_wrapped_error_json(&v) {
                let mut acc = Acc::new(Instant::now());
                acc.fail(&v);
                if let Some((kind, status, msg)) = acc.error {
                    return Err(UpstreamError::new(kind, status, msg));
                }
            }
            let item = v
                .pointer("/data/0")
                .or_else(|| v.pointer("/images/0"))
                .ok_or_else(|| {
                    UpstreamError::new(
                        UpstreamKind::Upstream,
                        502,
                        format!("供应商「{}」出图响应里没有 data[0]：{}", target.name, snippet(&text)),
                    )
                })?;
            let revised_prompt = item
                .get("revised_prompt")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let fmt_mime = match request.output_format.as_deref() {
                Some("jpeg" | "jpg") => "image/jpeg",
                Some("webp") => "image/webp",
                _ => "image/png",
            };
            if let Some(b64_raw) = item
                .get("b64_json")
                .or_else(|| item.get("base64"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                let (detected_mime, b64) = if b64_raw.starts_with("data:") {
                    split_data_url(b64_raw)
                } else {
                    (fmt_mime.to_string(), b64_raw.trim().to_string())
                };
                let size = measure_b64_image(&b64);
                return Ok(crate::images::GeneratedImage {
                    b64,
                    mime: detected_mime,
                    size,
                    revised_prompt,
                });
            }
            if let Some(remote_url) = item
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let fetched = ImageInput {
                    data: remote_url.to_string(),
                    mime_type: fmt_mime.to_string(),
                }
                .fetch_remote_as_base64()
                .await
                .ok_or_else(|| {
                    UpstreamError::new(
                        UpstreamKind::Upstream,
                        502,
                        format!("供应商「{}」返回的图片链接无法拉取", target.name),
                    )
                })?;
                let size = measure_b64_image(&fetched.data);
                let fetched_mime = fetched.effective_image_mime().to_string();
                return Ok(crate::images::GeneratedImage {
                    b64: fetched.data,
                    mime: fetched_mime,
                    size,
                    revised_prompt,
                });
            }
            Err(UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!("供应商「{}」未返回 b64_json 或 url：{}", target.name, snippet(&text)),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::normalized::Message;

    fn req() -> ChatRequest {
        ChatRequest {
            model: "deepseek-v4-pro".into(),
            messages: vec![
                Message::text(Role::System, "be brief"),
                Message::text(Role::User, "ping"),
            ],
            tools: vec![ToolDef {
                name: "echo".into(),
                description: "echo".into(),
                parameters: json!({ "type": "object", "properties": {} }),
                ..ToolDef::default()
            }],
            tool_choice: ToolChoice::Auto,
            sampling: Sampling {
                max_output_tokens: Some(32),
                ..Sampling::default()
            },
            ..ChatRequest::default()
        }
    }

    fn target(format: ApiFormat, base: &str) -> Target {
        Target {
            name: "Wasu".into(),
            base_url: base.into(),
            api_key: "sk".into(),
            format,
            auth: AuthField::AuthToken,
            upstream_model: "deepseek-v4-pro".into(),
            extra_headers: Vec::new(),
            claude_oauth: None,
        }
    }

    #[test]
    fn a_web_page_or_an_empty_200_is_a_502_the_relay_can_fail_over_from() {
        assert_eq!(
            page_title("<!DOCTYPE html><html><head><TITLE>\n Just a moment...\n</TITLE></head>")
                .as_deref(),
            Some("Just a moment...")
        );
        assert_eq!(page_title("<html><body>no title</body></html>"), None);
        assert_eq!(page_title("<title></title>"), None);

        let t = target(ApiFormat::OpenaiChat, "https://relay.example");
        let empty = not_a_reply(&t, b"  \n");
        assert_eq!((empty.kind, empty.status), (UpstreamKind::Upstream, 502));
        assert!(empty.message.contains("正文是空的"));
        let junk = not_a_reply(&t, b"<html><body>login</body></html>");
        assert_eq!(junk.status, 502);
        assert!(junk.message.contains("不是接口应答"));
        assert!(junk.message.contains("login"));
    }

    #[test]
    fn chat_body_keeps_system_and_uses_the_upstream_name() {
        let t = target(ApiFormat::OpenaiChat, "https://token.wasu.cn");
        let body = encode(&t, &req());
        assert_eq!(body["model"], "deepseek-v4-pro");
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][1]["content"], "ping");
        assert_eq!(body["tools"][0]["function"]["name"], "echo");
        assert_eq!(body["stream_options"]["include_usage"], true);
    }

    /// 截图 / 读图工具的结果里带图：三种格式都得把图交给模型，不能只剩一句文字。
    #[test]
    fn images_in_tool_results_reach_the_model_in_every_format() {
        let img = ImageInput {
            data: "AAAA".into(),
            mime_type: "image/png".into(),
        };
        let r = ChatRequest {
            model: "m".into(),
            messages: vec![
                Message::text(Role::User, "look"),
                Message {
                    tool_calls: vec![ToolCall {
                        id: "c1".into(),
                        name: "screenshot".into(),
                        arguments: "{}".into(),
                    }],
                    ..Message::text(Role::Assistant, "")
                },
                Message {
                    tool_results: vec![ToolResult {
                        tool_call_id: "c1".into(),
                        tool_name: "screenshot".into(),
                        text: "captured".into(),
                        is_error: false,
                        images: vec![img],
                    }],
                    ..Message::text(Role::Tool, "")
                },
            ],
            ..ChatRequest::default()
        };

        let a = encode(&target(ApiFormat::Anthropic, "https://a.example"), &r);
        let content = &a["messages"][2]["content"][0]["content"];
        assert_eq!(content[0]["text"], "captured");
        assert_eq!(content[1]["type"], "image");
        assert_eq!(content[1]["source"]["data"], "AAAA");

        let o = encode(&target(ApiFormat::OpenaiChat, "https://o.example"), &r);
        let msgs = o["messages"].as_array().unwrap();
        assert_eq!(msgs[2]["role"], "tool");
        assert_eq!(msgs[2]["content"], "captured");
        assert_eq!(msgs[3]["role"], "user", "图跟在 tool 消息后面");
        assert_eq!(
            msgs[3]["content"][1]["image_url"]["url"],
            "data:image/png;base64,AAAA"
        );

        let s = encode(&target(ApiFormat::OpenaiResponses, "https://s.example"), &r);
        let out = s["input"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["type"] == "function_call_output")
            .unwrap();
        assert_eq!(out["output"][0]["type"], "input_text");
        assert_eq!(out["output"][1]["type"], "input_image");
    }

    #[test]
    fn anthropic_body_lifts_system_out_of_messages() {
        let t = target(ApiFormat::Anthropic, "https://api.deepseek.com/anthropic");
        let body = encode(&t, &req());
        assert_eq!(body["system"], "be brief");
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(body["max_tokens"], 32);
    }

    #[test]
    fn grammar_tools_get_a_string_input_shell() {
        let mut r = req();
        r.tools = vec![ToolDef {
            name: "apply_patch".into(),
            grammar: true,
            ..ToolDef::default()
        }];
        let t = target(ApiFormat::OpenaiChat, "https://x.example");
        let body = encode(&t, &r);
        assert_eq!(
            body["tools"][0]["function"]["parameters"]["properties"]["input"]["type"],
            "string"
        );
    }

    #[test]
    fn chat_sse_accumulates_text_reasoning_tools_and_usage() {
        let mut acc = Acc::new(Instant::now());
        let mut texts = Vec::new();
        let mut on = |d: Delta| {
            if let Delta::Text(t) = d {
                texts.push(t);
            }
        };
        let mut dec = SseDecoder::default();
        let events = dec.push(
            concat!(
                "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"think\",\"content\":\"po\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"echo\",\"arguments\":\"{\\\"a\\\"\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\":1}\"}}]},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2}}\n\n",
                "data: [DONE]\n\n",
            )
            .as_bytes(),
        );
        for ev in events {
            apply_event(
                ApiFormat::OpenaiChat,
                &ev.event,
                &ev.data,
                &mut acc,
                &mut on,
            );
        }
        assert_eq!(texts, vec!["po".to_string()]);
        let t = target(ApiFormat::OpenaiChat, "https://x.example");
        let done = acc.finish(&t);
        assert_eq!(done.thinking, "think");
        assert_eq!(done.tool_calls[0].name, "echo");
        assert_eq!(done.tool_calls[0].arguments, "{\"a\":1}");
        assert_eq!(done.finish_reason, FinishReason::ToolCalls);
        assert_eq!(done.usage.input_tokens, 3);
        assert!(done.usage_measured);
    }

    #[test]
    fn an_error_inside_a_200_stream_is_noticed() {
        let mut acc = Acc::new(Instant::now());
        apply_event(
            ApiFormat::Anthropic,
            "error",
            r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
            &mut acc,
            &mut |_| {},
        );
        let (kind, status, message) = acc.error.clone().unwrap();
        // 过载是上游整体的状态：不怪号（不冷却、不换号），状态码保持 529 让客户端退避。
        assert_eq!(kind, UpstreamKind::Upstream);
        assert!(!kind.blames_account());
        assert_eq!(status, 529);
        assert_eq!(message, "Overloaded");

        let mut acc = Acc::new(Instant::now());
        apply_event(
            ApiFormat::Anthropic,
            "error",
            r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow"}}"#,
            &mut acc,
            &mut |_| {},
        );
        assert_eq!(acc.error.clone().unwrap().0, UpstreamKind::RateLimit);
    }

    #[test]
    fn rate_limit_reset_is_read_from_every_header_shape() {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let one = |name: &'static str, value: &'static str| {
            move |h: &str| (h == name).then(|| value.to_string())
        };
        let at = reset_at_ms(one("retry-after", "30")).unwrap();
        assert!((at - now_ms - 30_000).abs() < 2_000, "{at}");
        let at = reset_at_ms(one("anthropic-ratelimit-unified-reset", "1900000000")).unwrap();
        assert_eq!(at, 1_900_000_000_000);
        let at = reset_at_ms(one(
            "anthropic-ratelimit-requests-reset",
            "2030-01-01T00:00:00Z",
        ))
        .unwrap();
        assert_eq!(at, 1_893_456_000_000);
        assert!(reset_at_ms(|_| None).is_none());
        assert!(reset_at_ms(one("retry-after", "soon")).is_none());
        // 5h 窗口限流同时带 5h-reset 与 7d unified-reset 时，必须按 5h 恢复时刻冷却（sub2api #8896）。
        let at_5h = reset_at_ms(|h| match h {
            "anthropic-ratelimit-unified-representative-claim" => Some("five_hour".into()),
            "anthropic-ratelimit-unified-5h-reset" => Some("1900003600".into()),
            "anthropic-ratelimit-unified-reset" => Some("1900604800".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(at_5h, 1_900_003_600_000);
    }

    #[test]
    fn domestic_relays_saying_no_balance_with_403_count_as_quota() {
        let e = http_err(
            "Wasu",
            403,
            r#"{"error":{"message":"积分余额不足，请充值或联系管理员处理","type":"new_api_error"}}"#,
        );
        assert_eq!(e.kind, UpstreamKind::Quota);
        assert!(e.message.contains("Wasu"));
        assert!(e.message.contains("积分余额不足"));
        assert_eq!(http_err("x", 403, "nope").kind, UpstreamKind::Forbidden);
        assert_eq!(
            http_err(
                "x",
                400,
                r#"{"error":{"message":"model gpt-9 does not exist"}}"#
            )
            .kind,
            UpstreamKind::ModelUnsupported
        );
        assert_eq!(
            http_err("x", 400, r#"{"error":{"message":"max_tokens too large"}}"#).kind,
            UpstreamKind::BadRequest
        );
        assert_eq!(http_err("x", 503, "busy").kind, UpstreamKind::Upstream);
    }

    #[test]
    fn claude_oauth_tune_rewrites_tools_and_injects_identity() {
        let mut body = json!({
            "model": "claude-sonnet-4-6",
            "system": "be brief",
            "messages": [{ "role": "user", "content": "hello world" }],
            "tools": [{ "name": "bash" }]
        });
        let t = Target {
            name: "Claude".into(),
            base_url: "https://api.anthropic.com".into(),
            api_key: "sk".into(),
            format: ApiFormat::Anthropic,
            auth: AuthField::AuthToken,
            upstream_model: "claude-sonnet-4-6".into(),
            extra_headers: Vec::new(),
            claude_oauth: Some(ClaudeOauthTune {
                account_ref: "acct".into(),
                native: false,
                requested_betas: Vec::new(),
                wants_1m: false,
            }),
        };
        let map = apply_claude_oauth(&mut body, &t);
        assert_eq!(body["tools"][0]["name"], "Bash");
        assert_eq!(map.tools.restore("Bash"), "bash");
        assert!(map
            .extra_headers
            .iter()
            .any(|(k, v)| k == "anthropic-beta" && v.contains("oauth-2025-04-20")));
        assert!(body["system"][0]["text"]
            .as_str()
            .unwrap()
            .contains("cc_entrypoint=cli; cch=00000;"));
        let uid = body["metadata"]["user_id"].as_str().unwrap();
        let parsed_uid: Value = serde_json::from_str(uid).unwrap();
        let session = map
            .extra_headers
            .iter()
            .find(|(k, _)| k == "x-claude-code-session-id")
            .map(|(_, v)| v.as_str())
            .unwrap();
        assert_eq!(parsed_uid["session_id"].as_str(), Some(session));
        assert!(map
            .extra_headers
            .iter()
            .any(|(k, v)| k == "x-claude-code-request-class" && v == "main"));
        assert!(map
            .extra_headers
            .iter()
            .any(|(k, v)| k == "x-claude-code-prompt-id" && v.len() == 36));
        let signed =
            nexus_claude::cch::sign_anthropic_messages_body(&serde_json::to_vec(&body).unwrap())
                .unwrap();
        let signed_str = String::from_utf8(signed).unwrap();
        assert!(!signed_str.contains("cch=00000;"), "{signed_str}");
        assert!(signed_str.contains("cch="), "{signed_str}");
        let request_id = map
            .extra_headers
            .iter()
            .find(|(k, _)| k == "x-client-request-id")
            .map(|(_, v)| v.as_str())
            .unwrap();
        assert_eq!(request_id.len(), 36);
    }

    #[test]
    fn count_tokens_body_keeps_the_prompt_and_drops_sampling() {
        use std::sync::Arc;

        use crate::inbound::Dialect;
        use crate::normalized::RawInbound;

        let request = ChatRequest {
            model: "claude-sonnet-4-6".into(),
            raw_inbound: Some(RawInbound {
                dialect: Dialect::AnthropicMessages,
                body: Arc::new(json!({
                    "model": "claude-sonnet-4-6",
                    "max_tokens": 128000,
                    "temperature": 1,
                    "stream": false,
                    "metadata": { "user_id": "client" },
                    "system": "be brief",
                    "messages": [{ "role": "user", "content": "hello" }],
                    "thinking": { "type": "adaptive", "display": "updates" }
                })),
                stream: false,
                headers: vec![("user-agent".into(), "opencode/1.0".into())],
            }),
            ..ChatRequest::default()
        };
        let mut t = target(ApiFormat::Anthropic, "https://api.anthropic.com");
        t.upstream_model = "claude-sonnet-4-6".into();
        t.extra_headers = vec![
            ("x-stainless-timeout".into(), "600".into()),
            ("anthropic-version".into(), "2023-06-01".into()),
        ];
        t.claude_oauth = Some(ClaudeOauthTune {
            account_ref: "acct".into(),
            native: false,
            requested_betas: Vec::new(),
            wants_1m: false,
        });
        let prep = prepare_count(&t, &request);
        assert_eq!(
            prep.url,
            "https://api.anthropic.com/v1/messages/count_tokens"
        );
        assert!(prep.body.get("max_tokens").is_none());
        assert!(prep.body.get("temperature").is_none());
        assert!(prep.body.get("stream").is_none());
        assert!(prep.body.get("metadata").is_none());
        assert!(prep.body["system"].is_array());
        assert!(prep.body["system"][0]["text"]
            .as_str()
            .unwrap()
            .contains("cc_entrypoint=cli"));
        assert_eq!(prep.body["messages"][2]["content"], "hello");
        assert!(prep.body["thinking"].get("display").is_none());
        assert_eq!(prep.body["thinking"]["type"], "adaptive");
        assert!(prep
            .extra_headers
            .iter()
            .any(|(k, v)| k == "anthropic-beta" && v.contains("oauth-2025-04-20")));
        assert!(prep
            .extra_headers
            .iter()
            .all(|(k, _)| !k.eq_ignore_ascii_case("x-stainless-timeout")));
        assert!(prep
            .forwarded
            .iter()
            .all(|(k, _)| !k.eq_ignore_ascii_case("x-stainless-timeout")));
        assert!(prep
            .extra_headers
            .iter()
            .any(|(k, _)| k == "x-claude-code-session-id"));
    }

    #[test]
    fn anthropic_max_tokens_survives_a_tool_call_in_the_output() {
        let mut acc = Acc::new(Instant::now());
        apply_anthropic(
            "",
            &json!({
                "type": "message", "stop_reason": "max_tokens",
                "content": [{ "type": "tool_use", "id": "c1", "name": "read", "input": {} }]
            }),
            &mut acc,
            &mut |_| {},
        );
        let done = acc.finish(&target(ApiFormat::Anthropic, "https://a.example"));
        assert_eq!(done.tool_calls[0].id, "c1");
        assert_eq!(done.finish_reason, FinishReason::Length);
    }

    #[test]
    fn a_non_stream_responses_object_is_read_whole() {
        let mut acc = Acc::new(Instant::now());
        apply_piece(
            ApiFormat::OpenaiResponses,
            "",
            &json!({
                "object": "response",
                "status": "completed",
                "output": [{ "type": "message", "content": [{ "type": "output_text", "text": "hi" }] }],
                "usage": { "input_tokens": 5, "output_tokens": 1 }
            }),
            &mut acc,
            &mut |_| {},
        );
        let t = target(ApiFormat::OpenaiResponses, "https://x.example/v1");
        let done = acc.finish(&t);
        assert_eq!(done.text, "hi");
        assert_eq!(done.usage.input_tokens, 5);
        assert_eq!(done.usage.input_basis, InputBasis::IncludesCache);
    }

    #[test]
    fn sanitize_anthropic_thinking_omits_or_converts_poisoned_signatures_and_keeps_valid_ones() {
        use base64::Engine;
        let valid_sig = base64::engine::general_purpose::STANDARD
            .encode([&[0x12, 0x28][..], &[0xab; 40][..]].concat());
        let google_sig = base64::engine::general_purpose::STANDARD
            .encode([&[0x08, 0x04, 0x12, 0x28][..], &[0xcd; 40][..]].concat());
        let hex_sig = "e".repeat(64);

        let mut body = json!({
            "messages": [
                {
                    "role": "assistant",
                    "content": [
                        { "type": "thinking", "thinking": "step 1", "signature": hex_sig },
                        { "type": "tool_use", "id": "t1", "name": "read", "input": {} }
                    ]
                },
                {
                    "role": "assistant",
                    "content": [
                        { "type": "thinking", "thinking": "only thought", "signature": google_sig }
                    ]
                },
                {
                    "role": "assistant",
                    "content": [
                        { "type": "thinking", "thinking": "real claude", "signature": valid_sig }
                    ]
                }
            ]
        });
        sanitize_anthropic_thinking_blocks(&mut body);
        let m0 = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(m0.len(), 1);
        assert_eq!(m0[0]["type"], "tool_use");

        let m1 = body["messages"][1]["content"].as_array().unwrap();
        assert_eq!(m1.len(), 1);
        assert_eq!(m1[0]["type"], "text");
        assert_eq!(m1[0]["text"], "<thinking>\nonly thought\n</thinking>");

        let m2 = body["messages"][2]["content"].as_array().unwrap();
        assert_eq!(m2[0]["type"], "thinking");
        assert_eq!(m2[0]["signature"], valid_sig);
    }

    #[test]
    fn anthropic_merges_parallel_tool_turns_and_omits_empty_text_with_media() {
        let mut user_img = Message::text(Role::User, "");
        user_img.images.push(ImageInput {
            data: "UERGPQ==".into(),
            mime_type: "application/pdf".into(),
        });
        user_img.images.push(ImageInput {
            data: "https://cdn.example/pic.png".into(),
            mime_type: String::new(),
        });

        let mut asst = Message::text(Role::Assistant, "");
        asst.reasoning.push(crate::normalized::Reasoning {
            text: "parallel calls".into(),
            signature: None,
            redacted: None,
        });
        asst.tool_calls.push(ToolCall {
            id: "c1".into(),
            name: "a".into(),
            arguments: "{}".into(),
        });
        asst.tool_calls.push(ToolCall {
            id: "c2".into(),
            name: "b".into(),
            arguments: "{}".into(),
        });

        let tool1 = Message {
            tool_results: vec![ToolResult {
                tool_call_id: "c1".into(),
                tool_name: "a".into(),
                text: "r1".into(),
                is_error: false,
                images: Vec::new(),
            }],
            ..Message::text(Role::Tool, "")
        };
        let tool2 = Message {
            tool_results: vec![ToolResult {
                tool_call_id: "c2".into(),
                tool_name: "b".into(),
                text: "r2".into(),
                is_error: false,
                images: Vec::new(),
            }],
            ..Message::text(Role::Tool, "")
        };
        let follow = Message::text(Role::User, "continue");

        let r = ChatRequest {
            model: "m".into(),
            messages: vec![user_img, asst, tool1, tool2, follow],
            ..ChatRequest::default()
        };

        let anth = encode(&target(ApiFormat::Anthropic, "https://a.example"), &r);
        let msgs = anth["messages"].as_array().unwrap();
        assert_eq!(
            msgs.len(),
            3,
            "两条 Role::Tool + 紧跟的 Role::User 并成一条 user"
        );
        let u0 = msgs[0]["content"].as_array().unwrap();
        assert_eq!(u0.len(), 2, "不塞空 text 块");
        assert_eq!(u0[0]["type"], "document");
        assert_eq!(u0[0]["source"]["media_type"], "application/pdf");
        assert_eq!(u0[1]["type"], "image");
        assert_eq!(u0[1]["source"]["type"], "url");
        assert_eq!(u0[1]["source"]["url"], "https://cdn.example/pic.png");

        let merged = msgs[2]["content"].as_array().unwrap();
        assert_eq!(merged.len(), 3);
        assert_eq!(merged[0]["type"], "tool_result");
        assert_eq!(merged[1]["type"], "tool_result");
        assert_eq!(merged[2]["type"], "text");
        assert_eq!(merged[2]["text"], "continue");

        let chat = encode(&target(ApiFormat::OpenaiChat, "https://o.example"), &r);
        assert_eq!(
            chat["messages"][1]["reasoning_content"], "parallel calls",
            "DeepSeek / Kimi 工具续轮必须带回 reasoning_content"
        );
        assert_eq!(chat["messages"][0]["content"][0]["type"], "file");
        assert_eq!(chat["messages"][0]["content"][1]["type"], "image_url");

        let resp = encode(&target(ApiFormat::OpenaiResponses, "https://r.example"), &r);
        assert_eq!(resp["input"][0]["content"][0]["type"], "input_file");
        assert_eq!(resp["input"][0]["content"][1]["type"], "input_image");
    }

    #[test]
    fn parallel_responses_tool_deltas_do_not_scramble_arguments() {
        let mut acc = Acc::new(Instant::now());
        for ev in [
            json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": { "id": "fc_a", "call_id": "call_a", "type": "function_call", "name": "read" }
            }),
            json!({
                "type": "response.output_item.added",
                "output_index": 1,
                "item": { "id": "fc_b", "call_id": "call_b", "type": "function_call", "name": "write" }
            }),
            json!({
                "type": "response.function_call_arguments.delta",
                "item_id": "fc_a",
                "output_index": 0,
                "delta": "{\"p\":\"a\"}"
            }),
            json!({
                "type": "response.function_call_arguments.delta",
                "item_id": "fc_b",
                "output_index": 1,
                "delta": "{\"p\":\"b\"}"
            }),
        ] {
            apply_piece(ApiFormat::OpenaiResponses, "", &ev, &mut acc, &mut |_| {});
        }
        let done = acc.finish(&target(ApiFormat::OpenaiResponses, "https://r.example"));
        assert_eq!(done.tool_calls.len(), 2);
        assert_eq!(done.tool_calls[0].id, "call_a");
        assert_eq!(done.tool_calls[0].arguments, "{\"p\":\"a\"}");
        assert_eq!(done.tool_calls[1].id, "call_b");
        assert_eq!(done.tool_calls[1].arguments, "{\"p\":\"b\"}");
    }

    #[test]
    fn extract_anthropic_ratelimit_headers_whitelists_non_empty_ratelimit_headers() {
        let extracted = extract_anthropic_ratelimit_headers([
            ("Anthropic-Ratelimit-Unified-Status", "rejected"),
            ("anthropic-ratelimit-unified-5h-utilization", " 1.0 "),
            ("ANTHROPIC-RATELIMIT-UNIFIED-5H-RESET", "1893456000"),
            ("anthropic-ratelimit-empty", "   "),
            ("anthropic-ratelimit-", "bogus"),
            ("retry-after", "45"),
            ("set-cookie", "session=secret"),
            ("x-request-id", "req_secret"),
            ("content-type", "application/json"),
        ]);
        assert_eq!(
            extracted,
            vec![
                (
                    "anthropic-ratelimit-unified-status".to_string(),
                    "rejected".to_string()
                ),
                (
                    "anthropic-ratelimit-unified-5h-utilization".to_string(),
                    "1.0".to_string()
                ),
                (
                    "anthropic-ratelimit-unified-5h-reset".to_string(),
                    "1893456000".to_string()
                ),
            ]
        );
    }

    #[tokio::test]
    async fn finish_send_only_attaches_anthropic_ratelimit_headers_on_anthropic_429() {
        use axum::http::StatusCode;
        use axum::response::IntoResponse;
        use axum::routing::post;
        use axum::Router;

        let app = Router::new()
            .route(
                "/v1/messages",
                post(|| async {
                    let mut res = (
                        StatusCode::TOO_MANY_REQUESTS,
                        [("content-type", "application/json")],
                        r#"{"type":"error","error":{"type":"rate_limit_error","message":"limit"}}"#,
                    )
                        .into_response();
                    let h = res.headers_mut();
                    h.insert("retry-after", "30".parse().unwrap());
                    h.insert(
                        "anthropic-ratelimit-unified-status",
                        "rejected".parse().unwrap(),
                    );
                    h.insert(
                        "anthropic-ratelimit-unified-5h-utilization",
                        "1.0".parse().unwrap(),
                    );
                    h.insert(
                        "anthropic-ratelimit-unified-5h-reset",
                        "1893456000".parse().unwrap(),
                    );
                    h.insert("set-cookie", "sid=secret".parse().unwrap());
                    h.insert("x-request-id", "req_123".parse().unwrap());
                    res
                }),
            )
            .route(
                "/v1/chat/completions",
                post(|| async {
                    let mut res = (
                        StatusCode::TOO_MANY_REQUESTS,
                        [("content-type", "application/json")],
                        r#"{"error":{"message":"limit"}}"#,
                    )
                        .into_response();
                    res.headers_mut().insert(
                        "anthropic-ratelimit-unified-status",
                        "rejected".parse().unwrap(),
                    );
                    res
                }),
            )
            .route(
                "/non429/v1/messages",
                post(|| async {
                    let mut res = (
                        StatusCode::SERVICE_UNAVAILABLE,
                        [("content-type", "application/json")],
                        r#"{"type":"error","error":{"type":"overloaded_error","message":"busy"}}"#,
                    )
                        .into_response();
                    res.headers_mut().insert(
                        "anthropic-ratelimit-unified-status",
                        "rejected".parse().unwrap(),
                    );
                    res
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let base = format!("http://{addr}");

        // 1. Anthropic 429：仅提取 anthropic-ratelimit-*
        let anth_target = target(ApiFormat::Anthropic, &base);
        let err = send(
            &anth_target,
            &format!("{base}/v1/messages"),
            &json!({"model":"m","messages":[]}),
            &[],
            &[],
        )
        .await
        .err()
        .expect("429 应返回错误");
        assert_eq!(err.status, 429);
        assert!(
            err.retry_after_explicit,
            "上游亲口给的 retry-after 得按显式记，否则长窗口会被 `early_http_status` 吞进流里"
        );
        assert_eq!(
            err.passthrough_headers,
            vec![
                (
                    "anthropic-ratelimit-unified-status".to_string(),
                    "rejected".to_string()
                ),
                (
                    "anthropic-ratelimit-unified-5h-utilization".to_string(),
                    "1.0".to_string()
                ),
                (
                    "anthropic-ratelimit-unified-5h-reset".to_string(),
                    "1893456000".to_string()
                ),
            ]
        );

        // 2. OpenAI Chat 429：非 Anthropic 格式不提取
        let oai_target = target(ApiFormat::OpenaiChat, &base);
        let err_oai = send(
            &oai_target,
            &format!("{base}/v1/chat/completions"),
            &json!({"model":"m","messages":[]}),
            &[],
            &[],
        )
        .await
        .err()
        .expect("429 应返回错误");
        assert!(err_oai.passthrough_headers.is_empty());

        // 3. Anthropic 503：非 429 不提取
        let err_503 = send(
            &anth_target,
            &format!("{base}/non429/v1/messages"),
            &json!({"model":"m","messages":[]}),
            &[],
            &[],
        )
        .await
        .err()
        .expect("503 应返回错误");
        assert_eq!(err_503.status, 503);
        assert!(err_503.passthrough_headers.is_empty());
    }

    #[test]
    fn tool_schema_normalizes_union_combinators_and_gemini_defs_refs() {
        let union_tool = ToolDef {
            name: "search".into(),
            description: "search docs".into(),
            parameters: json!({
                "anyOf": [
                    {
                        "type": "object",
                        "properties": { "query": { "type": "string" }, "limit": { "type": "integer" } },
                        "required": ["query", "limit"]
                    },
                    {
                        "type": "object",
                        "properties": { "query": { "type": "string" }, "tag": { "type": "string" } },
                        "required": ["query"]
                    }
                ]
            }),
            grammar: false,
            namespace: None,
        };
        let norm = tool_schema(&union_tool);
        assert_eq!(norm["type"], "object");
        assert!(norm.get("anyOf").is_none());
        assert!(norm["properties"]["query"].is_object());
        assert!(norm["properties"]["limit"].is_object());
        assert!(norm["properties"]["tag"].is_object());
        assert_eq!(norm["required"], json!(["query"]));

        let pydantic_schema = json!({
            "$defs": {
                "Filter": {
                    "type": "object",
                    "properties": { "lang": { "type": "string" } },
                    "additionalProperties": false
                }
            },
            "type": "object",
            "properties": {
                "filter": { "$ref": "#/$defs/Filter" }
            },
            "additionalProperties": false
        });
        let gem = clean_gemini_schema(&pydantic_schema);
        assert!(gem.get("$defs").is_none());
        assert!(gem.get("additionalProperties").is_none());
        assert_eq!(gem["properties"]["filter"]["type"], "object");
        assert_eq!(
            gem["properties"]["filter"]["properties"]["lang"]["type"],
            "string"
        );
    }

    #[test]
    fn zhipu_http_200_wrapped_error_triggers_rate_limit_and_auth_failover() {
        let mut acc = Acc::new(Instant::now());
        apply_piece(
            ApiFormat::OpenaiChat,
            "",
            &json!({
                "success": false,
                "code": 1302,
                "msg": "您的账户已达到速率限制，请您控制请求频率"
            }),
            &mut acc,
            &mut |_| {},
        );
        let (kind, status, msg) = acc.error.expect("应识别为错误");
        assert_eq!(kind, UpstreamKind::RateLimit);
        assert_eq!(status, 429);
        assert!(msg.contains("速率限制"));

        let mut acc_auth = Acc::new(Instant::now());
        apply_piece(
            ApiFormat::Anthropic,
            "",
            &json!({
                "success": false,
                "code": 1002,
                "msg": "Authorization Token非法"
            }),
            &mut acc_auth,
            &mut |_| {},
        );
        let (kind2, status2, _) = acc_auth.error.expect("应识别为鉴权错误");
        assert_eq!(kind2, UpstreamKind::Auth);
        assert_eq!(status2, 401);
    }

    #[test]
    fn domestic_openai_compat_adapts_developer_role_and_backfills_reasoning_content() {
        let mut body = json!({
            "model": "deepseek-v4-pro",
            "messages": [
                { "role": "developer", "content": "Follow repo rules." },
                { "role": "user", "content": "check Cargo.toml" },
                {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": { "name": "Read", "arguments": "{\"path\":\"Cargo.toml\"}" }
                    }]
                },
                { "role": "tool", "tool_call_id": "call_1", "content": "[workspace]" }
            ]
        });
        assert!(!is_official_openai_host("https://copilot.tencent.com/v2"));
        assert!(is_official_openai_host("https://api.openai.com/v1"));
        adapt_openai_developer_roles(&mut body);
        ensure_openai_assistant_reasoning_content(&mut body, "deepseek-v4-pro");
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(
            body["messages"][2]["reasoning_content"], "",
            "DeepSeek V4 多轮工具调用历史 assistant 缺省必须补空串 reasoning_content"
        );
    }

    #[test]
    fn acc_extracts_dsml_tool_calls_from_streaming_content_when_tools_present() {
        let mut acc = Acc::new(Instant::now());
        acc.dsml_filter = Some(crate::dsml::DsmlStreamFilter::new(vec![ToolDef {
            name: "Bash".into(),
            description: "run cmd".into(),
            parameters: json!({
                "type": "object",
                "properties": { "command": { "type": "string" } }
            }),
            grammar: false,
            namespace: None,
        }]));
        let mut deltas = Vec::new();
        apply_piece(
            ApiFormat::OpenaiChat,
            "",
            &json!({ "choices": [{ "delta": { "content": "正在检查：\n<｜DSML｜" } }] }),
            &mut acc,
            &mut |d| deltas.push(d),
        );
        apply_piece(
            ApiFormat::OpenaiChat,
            "",
            &json!({
                "choices": [{
                    "delta": {
                        "content": "function_calls><｜DSML｜invoke name=\"Bash\"><｜DSML｜parameter name=\"command\">ls</｜DSML｜parameter></｜DSML｜invoke></｜DSML｜function_calls>"
                    }
                }]
            }),
            &mut acc,
            &mut |d| deltas.push(d),
        );
        acc.flush_dsml(&mut |d| deltas.push(d));
        let done = acc.finish(&target(
            ApiFormat::OpenaiChat,
            "https://copilot.tencent.com",
        ));
        assert_eq!(done.text.trim(), "正在检查：");
        assert_eq!(done.finish_reason, FinishReason::ToolCalls);
        assert_eq!(done.tool_calls.len(), 1);
        assert_eq!(done.tool_calls[0].name, "Bash");
        assert_eq!(done.tool_calls[0].arguments, "{\"command\":\"ls\"}");
        assert!(deltas
            .iter()
            .any(|d| matches!(d, Delta::ToolStart { name, .. } if name == "Bash")));
    }

    #[test]
    fn parallel_tool_images_in_openai_chat_stay_after_all_tool_messages() {
        let img = ImageInput {
            data: "AAAA".into(),
            mime_type: "image/png".into(),
        };
        let r = ChatRequest {
            model: "gpt-4o".into(),
            messages: vec![
                Message::text(Role::User, "check"),
                Message {
                    tool_calls: vec![
                        ToolCall {
                            id: "c1".into(),
                            name: "shot".into(),
                            arguments: "{}".into(),
                        },
                        ToolCall {
                            id: "c2".into(),
                            name: "ls".into(),
                            arguments: "{}".into(),
                        },
                    ],
                    ..Message::text(Role::Assistant, "")
                },
                Message {
                    tool_results: vec![ToolResult {
                        tool_call_id: "c1".into(),
                        tool_name: "shot".into(),
                        text: "img1".into(),
                        is_error: false,
                        images: vec![img],
                    }],
                    ..Message::text(Role::Tool, "")
                },
                Message {
                    tool_results: vec![ToolResult {
                        tool_call_id: "c2".into(),
                        tool_name: "ls".into(),
                        text: "file.txt".into(),
                        is_error: false,
                        images: Vec::new(),
                    }],
                    ..Message::text(Role::Tool, "")
                },
            ],
            ..ChatRequest::default()
        };
        let chat = encode(
            &target(ApiFormat::OpenaiChat, "https://api.openai.com/v1"),
            &r,
        );
        let roles: Vec<&str> = chat["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, vec!["user", "assistant", "tool", "tool", "user"]);

        let gem = encode(
            &target(
                ApiFormat::Gemini,
                "https://generativelanguage.googleapis.com",
            ),
            &r,
        );
        let gem_roles: Vec<&str> = gem["contents"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["role"].as_str().unwrap())
            .collect();
        assert_eq!(
            gem_roles,
            vec!["user", "model", "user"],
            "Gemini 并行 functionResponse 必须合并在同一轮 user contents 里"
        );
        assert_eq!(gem["contents"][2]["parts"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn domestic_anthropic_preserves_unsigned_thinking_and_forced_tool_choice_disables_thinking() {
        let mut r = req();
        r.tool_choice = ToolChoice::Required;
        r.raw_inbound = Some(RawInbound {
            dialect: Dialect::AnthropicMessages,
            body: std::sync::Arc::new(json!({
                "thinking": { "type": "enabled", "budget_tokens": 4096 }
            })),
            stream: true,
            headers: Vec::new(),
        });
        let forced = encode(
            &target(ApiFormat::Anthropic, "https://api.deepseek.com/anthropic"),
            &r,
        );
        assert!(
            forced.get("thinking").is_none(),
            "tool_choice=any/tool 时禁止同时开启 thinking"
        );

        let mut body = json!({
            "model": "kimi-for-coding",
            "temperature": 0.2,
            "top_p": 0.8,
            "thinking": { "type": "enabled", "budget_tokens": 4096 },
            "messages": [
                { "role": "user", "content": "hi" },
                {
                    "role": "assistant",
                    "content": [
                        { "type": "tool_use", "id": "t1", "name": "read", "input": {} }
                    ]
                },
                {
                    "role": "user",
                    "content": [
                        { "type": "tool_result", "tool_use_id": "t1", "content": "ok" }
                    ]
                }
            ]
        });
        let mut kimi = target(ApiFormat::Anthropic, "https://api.kimi.com/coding");
        kimi.upstream_model = "kimi-for-coding".into();
        normalize_anthropic_request_body(&mut body, &kimi);
        assert!(
            body.get("temperature").is_none() && body.get("top_p").is_none(),
            "Kimi 锁定采样模型应剔除不兼容的 temperature / top_p"
        );
        assert_eq!(
            body["messages"][1]["content"][0]["type"], "thinking",
            "国产 Anthropic 兼容端点思考态下历史 tool_use 必须补齐 thinking 块"
        );
    }
}
