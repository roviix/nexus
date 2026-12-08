//! Trae（国内版 `trae.cn` / 国际版 `trae.ai`）网关出站后端。
//!
//! 走 `/api/agent/v3/llm_utils_chat` SSE 对话接口：
//! - 自动按模型归属区域门禁，让同一通道内的国内/国际号无缝互补；
//! - 支持函数列表回退（`solo_agent` → `chat_v3` → `builder_v3`）；
//! - 原生工具定义（`parameters` JSON 字符串化）+ 行内 GLM `<arg_key>` / Qwen `<function=...>` / DSML 工具调用双解析；
//! - 自动对重复回放的思考片段去重，过滤 IDE 内部提示词构造进度行。

use crate::dsml::DsmlStreamFilter;
use crate::error::{UpstreamError, UpstreamKind};
use crate::lane::{BoxFuture, Credential};
use crate::normalized::{
    estimate_tokens, ChatRequest, Completion, Delta, FinishReason, InputBasis, Message, Role,
    ToolCall, ToolChoice, Usage,
};
use crate::sse::SseDecoder;
use crate::upstream::{DeltaSink, Upstream};
use futures_util::StreamExt;
use nexus_trae::{
    build_ide_headers, catalog_for_backend, strip_route_prefix, TraeBackend, TraeService,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

const TRY_FUNCTIONS: &[&str] = &["solo_agent", "chat_v3", "builder_v3"];

pub struct TraeUpstream {
    accounts: Arc<TraeService>,
    endpoint_override: Option<String>,
}

impl TraeUpstream {
    pub fn new(accounts: Arc<TraeService>) -> Self {
        Self {
            accounts,
            endpoint_override: None,
        }
    }

    #[cfg(test)]
    pub fn with_endpoint(accounts: Arc<TraeService>, endpoint: String) -> Self {
        let mut u = Self::new(accounts);
        u.endpoint_override = Some(endpoint);
        u
    }

    async fn run(
        &self,
        credential: &Credential,
        request: &ChatRequest,
        on_delta: DeltaSink<'_>,
    ) -> Result<Completion, UpstreamError> {
        let started = Instant::now();
        let acct = self
            .accounts
            .find_by_label_or_id(&credential.label)
            .ok_or_else(|| {
                UpstreamError::new(
                    UpstreamKind::Auth,
                    401,
                    "找不到这个 Trae 账号，请重新登录或导入。",
                )
            })?;

        let raw_model = strip_route_prefix(&request.model);
        let upstream_model = if raw_model.is_empty() {
            match acct.backend {
                TraeBackend::Domestic => "deepseek-v4.1-flash".to_string(),
                TraeBackend::Global => "gpt-5.4".to_string(),
            }
        } else {
            nexus_store::key_providers::bare_model(raw_model).to_string()
        };

        let region_static = catalog_for_backend(acct.backend);
        let other_static = catalog_for_backend(match acct.backend {
            TraeBackend::Domestic => TraeBackend::Global,
            TraeBackend::Global => TraeBackend::Domestic,
        });
        let supported_here = acct
            .models
            .iter()
            .any(|m| m.eq_ignore_ascii_case(&upstream_model))
            || region_static
                .iter()
                .any(|m| m.eq_ignore_ascii_case(&upstream_model));
        if !supported_here
            && other_static
                .iter()
                .any(|m| m.eq_ignore_ascii_case(&upstream_model))
        {
            return Err(UpstreamError::new(
                UpstreamKind::ModelUnsupported,
                404,
                format!(
                    "当前 Trae {}账号不支持模型 {}，请添加对应区域账号或切换模型。",
                    acct.backend.label(),
                    upstream_model
                ),
            ));
        }

        let token = if !credential.access_token.trim().is_empty() {
            credential.access_token.clone()
        } else {
            self.accounts
                .fresh_access_token(acct.id.as_str())
                .await
                .map_err(|e| {
                    let (kind, status) = if e.code == nexus_core::ErrorCode::Unauthorized {
                        (UpstreamKind::Auth, 401)
                    } else {
                        (UpstreamKind::Upstream, 502)
                    };
                    UpstreamError::new(kind, status, e.message)
                })?
        };

        let base = self
            .endpoint_override
            .as_deref()
            .unwrap_or(&acct.endpoint)
            .trim_end_matches('/');
        let url = format!("{base}/api/agent/v3/llm_utils_chat");
        let session_id = request
            .conversation_id
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

        let mut last_err: Option<UpstreamError> = None;
        for (idx, &fn_name) in TRY_FUNCTIONS.iter().enumerate() {
            let body = build_trae_chat_body(request, &upstream_model, fn_name, &session_id);
            let headers = build_ide_headers(
                &token,
                acct.uid.as_deref().unwrap_or(""),
                &acct.device_id,
                &acct.machine_id,
            );
            let mut req_builder = crate::outbound::http_client()
                .post(&url)
                .header("Accept", "text/event-stream");
            for (k, v) in headers {
                req_builder = req_builder.header(k, v);
            }

            let resp = match req_builder.json(&body).send().await {
                Ok(r) => r,
                Err(e) => {
                    return Err(UpstreamError::new(
                        UpstreamKind::Upstream,
                        502,
                        format!("连接 Trae 服务失败：{e}"),
                    ));
                }
            };

            let status = resp.status().as_u16();
            if status == 401 {
                let msg = format!("Trae {}登录已失效，请重新登录。", acct.backend.label());
                let _ = self.accounts.mark_auth_failed(acct.id.as_str(), &msg);
                return Err(UpstreamError::new(UpstreamKind::Auth, 401, msg));
            }
            if status == 429 {
                return Err(UpstreamError::new(
                    UpstreamKind::Quota,
                    429,
                    format!("Trae {}额度或请求速率已达上限。", acct.backend.label()),
                ));
            }
            if status >= 400 {
                let text = resp.text().await.unwrap_or_default();
                let err = classify_trae_error(acct.backend, status, &text);
                if err.kind == UpstreamKind::Auth {
                    let _ = self
                        .accounts
                        .mark_auth_failed(acct.id.as_str(), &err.message);
                    return Err(err);
                }
                if err.kind == UpstreamKind::Quota {
                    return Err(err);
                }
                if idx + 1 < TRY_FUNCTIONS.len() {
                    last_err = Some(err);
                    continue;
                }
                return Err(err);
            }

            let mut emitted_on_attempt = false;
            let attempt_res = {
                let mut sink = |d: Delta| {
                    if crate::server::reaches_the_client(&d) {
                        emitted_on_attempt = true;
                    }
                    on_delta(d);
                };
                stream_trae_sse(resp, request, &acct, &upstream_model, started, &mut sink).await
            };
            match attempt_res {
                Ok(done) => return Ok(done),
                Err(err) => {
                    if err.kind == UpstreamKind::Auth {
                        let _ = self
                            .accounts
                            .mark_auth_failed(acct.id.as_str(), &err.message);
                        return Err(err);
                    }
                    if emitted_on_attempt
                        || err.kind == UpstreamKind::Quota
                        || idx + 1 >= TRY_FUNCTIONS.len()
                    {
                        return Err(err);
                    }
                    last_err = Some(err);
                }
            }
        }

        Err(last_err.unwrap_or_else(|| {
            UpstreamError::new(UpstreamKind::Upstream, 502, "Trae 未返回有效回复。")
        }))
    }
}

impl Upstream for TraeUpstream {
    fn stream<'a>(
        &'a self,
        credential: &'a Credential,
        request: &'a ChatRequest,
        on_delta: DeltaSink<'a>,
    ) -> BoxFuture<'a, Result<Completion, UpstreamError>> {
        Box::pin(self.run(credential, request, on_delta))
    }
}

fn build_trae_chat_body(req: &ChatRequest, model: &str, fn_name: &str, session_id: &str) -> Value {
    let mut messages = Vec::new();
    for msg in &req.messages {
        if msg.role == Role::Tool && !msg.tool_results.is_empty() {
            for tr in &msg.tool_results {
                let mut obj = json!({
                    "role": "tool",
                    "content": tr.text,
                });
                if !tr.tool_call_id.is_empty() {
                    obj["tool_call_id"] = json!(tr.tool_call_id);
                }
                messages.push(obj);
            }
        } else {
            messages.push(serialize_trae_message(msg));
        }
    }

    let mut body = json!({
        "messages": messages,
        "function": fn_name,
        "config_name": model,
        "model": model,
        "stream": true,
        "request_id": uuid::Uuid::new_v4().to_string(),
        "session_id": session_id,
    });
    if let Some(max_toks) = req.sampling.max_output_tokens.filter(|&n| n > 0) {
        body["max_tokens"] = json!(max_toks);
    }
    if let Some(temp) = req.sampling.temperature {
        body["temperature"] = json!(temp);
    }
    if let Some(effort) = req.requested_reasoning_effort() {
        let mapped = match effort {
            "low" | "minimal" => Some("light"),
            "medium" => Some("medium"),
            "high" => Some("high"),
            "xhigh" | "max" => Some("extra_high"),
            _ => None,
        };
        if let Some(m) = mapped {
            body["reasoning_effort"] = json!(m);
        }
    }
    if !req.tools.is_empty() && !matches!(req.tool_choice, ToolChoice::None) {
        let native_tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| {
                let params_str =
                    serde_json::to_string(&t.parameters).unwrap_or_else(|_| "{}".into());
                json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": params_str,
                    }
                })
            })
            .collect();
        body["tools"] = Value::Array(native_tools);
        match &req.tool_choice {
            ToolChoice::Auto => body["tool_choice"] = json!("auto"),
            ToolChoice::Required => body["tool_choice"] = json!("required"),
            ToolChoice::Tool(name) => {
                body["tool_choice"] = json!({
                    "type": "function",
                    "function": { "name": name }
                });
            }
            ToolChoice::None => {}
        }
    }
    body
}

fn serialize_trae_message(msg: &Message) -> Value {
    let role = match msg.role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    };

    let content_val = if !msg.images.is_empty() && msg.role == Role::User {
        let mut parts = Vec::new();
        if !msg.text.is_empty() {
            parts.push(json!({ "type": "text", "text": msg.text }));
        }
        for img in &msg.images {
            if let Some(url) = img.as_remote_url() {
                parts.push(json!({ "type": "image_url", "image_url": { "url": url } }));
            } else if !img.is_pdf() {
                let mime = img.effective_image_mime();
                parts.push(json!({
                    "type": "image_url",
                    "image_url": { "url": format!("data:{mime};base64,{}", img.data) }
                }));
            }
        }
        Value::Array(parts)
    } else {
        Value::String(msg.text.clone())
    };

    let mut obj = json!({
        "role": role,
        "content": content_val,
    });
    if !msg.tool_calls.is_empty() {
        let calls: Vec<Value> = msg
            .tool_calls
            .iter()
            .map(|tc| {
                json!({
                    "id": tc.id,
                    "type": "function",
                    "function": {
                        "name": tc.name,
                        "arguments": tc.arguments,
                    }
                })
            })
            .collect();
        obj["tool_calls"] = Value::Array(calls);
    }
    obj
}

fn classify_trae_error(backend: TraeBackend, status: u16, raw: &str) -> UpstreamError {
    let parsed: Value = serde_json::from_str(raw).unwrap_or(Value::Null);
    let code = parsed
        .get("code")
        .or_else(|| parsed.get("error").and_then(|e| e.get("code")))
        .map(|v| v.to_string().trim_matches('"').to_string())
        .unwrap_or_default();
    let msg = parsed
        .get("message")
        .or_else(|| parsed.get("msg"))
        .or_else(|| parsed.get("error").and_then(|e| e.get("message")))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| raw.chars().take(200).collect());

    if status == 401 || matches!(code.as_str(), "1001" | "20101" | "401") {
        return UpstreamError::new(
            UpstreamKind::Auth,
            401,
            format!("Trae {}登录已过期：{msg}", backend.label()),
        );
    }
    if status == 429 || matches!(code.as_str(), "4008" | "1005" | "4011") {
        return UpstreamError::new(
            UpstreamKind::Quota,
            429,
            format!("Trae {}额度受限：{msg}", backend.label()),
        );
    }
    UpstreamError::new(
        UpstreamKind::Upstream,
        if status >= 400 { status } else { 502 },
        format!("Trae {}返回错误：{msg}", backend.label()),
    )
}

#[derive(Default)]
struct ThoughtDedup {
    all: String,
    last: String,
}

impl ThoughtDedup {
    fn push(&mut self, incoming: &str) -> String {
        if incoming.is_empty() {
            return String::new();
        }
        let prev = std::mem::replace(&mut self.last, incoming.to_string());
        if incoming == prev && incoming.len() >= 8 {
            return String::new();
        }
        if self.all.len() >= 16 && incoming.len() >= 16 && self.all.ends_with(incoming) {
            return String::new();
        }
        let fresh = if self.all.len() >= 16 && incoming.starts_with(&self.all) {
            &incoming[self.all.len()..]
        } else {
            incoming
        };
        self.all.push_str(fresh);
        fresh.to_string()
    }
}

async fn stream_trae_sse(
    resp: reqwest::Response,
    request: &ChatRequest,
    acct: &nexus_trae::TraeAccount,
    upstream_model: &str,
    started: Instant,
    on_delta: DeltaSink<'_>,
) -> Result<Completion, UpstreamError> {
    let mut decoder = SseDecoder::default();
    let mut filter = DsmlStreamFilter::new(request.tools.clone());
    let mut thoughts = ThoughtDedup::default();

    let mut full_text = String::new();
    let mut full_thinking = String::new();
    let mut inline_calls: Vec<ToolCall> = Vec::new();
    let mut native_calls: BTreeMap<usize, ToolCall> = BTreeMap::new();
    let mut usage = Usage {
        input_basis: InputBasis::IncludesCache,
        ..Usage::default()
    };
    let mut usage_measured = false;
    let mut ttft_ms: Option<u64> = None;
    let mut finish_reason = FinishReason::Stop;

    let mut byte_stream = resp.bytes_stream();
    loop {
        let next_chunk =
            tokio::time::timeout(std::time::Duration::from_secs(120), byte_stream.next())
                .await
                .map_err(|_| {
                    UpstreamError::new(UpstreamKind::Timeout, 504, "Trae 流超过 120 秒未返回新数据")
                })?;
        let Some(chunk_res) = next_chunk else {
            break;
        };
        let chunk = chunk_res.map_err(|e| {
            UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!("读取 Trae 流中断：{e}"),
            )
        })?;
        for ev in decoder.push(&chunk) {
            let data = ev.data.trim();
            if data.is_empty() || data == "[DONE]" {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(data) else {
                continue;
            };
            let ev_name = if !ev.event.is_empty() {
                ev.event.to_ascii_lowercase()
            } else {
                v.get("event")
                    .or_else(|| v.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("output")
                    .to_ascii_lowercase()
            };

            if ev_name == "error"
                || (ev_name != "output"
                    && v.get("code").is_some()
                    && v.get("message").is_some()
                    && v.get("response").is_none()
                    && v.get("content").is_none())
            {
                return Err(classify_trae_error(acct.backend, 502, data));
            }

            if let Some(u) = v
                .get("usage")
                .or_else(|| (ev_name == "token_usage").then_some(&v))
            {
                if let Some(inp) = u.get("prompt_tokens").and_then(Value::as_u64) {
                    usage.input_tokens = inp as u32;
                    usage_measured = true;
                }
                if let Some(out) = u.get("completion_tokens").and_then(Value::as_u64) {
                    usage.output_tokens = out as u32;
                    usage_measured = true;
                }
                if let Some(cr) = u
                    .get("cache_read_input_tokens")
                    .or_else(|| u.get("prompt_cache_hit_tokens"))
                    .and_then(Value::as_u64)
                    .filter(|&n| n > 0)
                {
                    usage.cache_read_tokens = cr as u32;
                }
            }
            if matches!(ev_name.as_str(), "token_usage") {
                continue;
            }
            if matches!(ev_name.as_str(), "done" | "response_done" | "stream_done") {
                if let Some(f) = v.get("finish_reason").and_then(Value::as_str) {
                    if f.eq_ignore_ascii_case("length") || f.eq_ignore_ascii_case("max_tokens") {
                        finish_reason = FinishReason::Length;
                    }
                }
                break;
            }

            let delta_obj = v.get("delta").and_then(Value::as_object);
            let r_piece = v
                .get("reasoning_content")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    v.get("reasoning")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                })
                .or_else(|| {
                    delta_obj
                        .and_then(|d| d.get("reasoning_content"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                });
            if let Some(r) = r_piece {
                let fresh = thoughts.push(r);
                if !fresh.is_empty() {
                    if ttft_ms.is_none() {
                        ttft_ms = Some(started.elapsed().as_millis() as u64);
                    }
                    full_thinking.push_str(&fresh);
                    on_delta(Delta::Thinking(fresh));
                }
            }

            let t_piece = v
                .get("response")
                .and_then(Value::as_str)
                .or_else(|| v.get("content").and_then(Value::as_str))
                .or_else(|| {
                    delta_obj
                        .and_then(|d| d.get("content"))
                        .and_then(Value::as_str)
                })
                .or_else(|| v.get("delta").and_then(Value::as_str))
                .unwrap_or("");
            if !t_piece.is_empty()
                && !t_piece.starts_with("Building prompt:")
                && !t_piece.starts_with("Completed building prompt")
            {
                if request.tools.is_empty() {
                    if ttft_ms.is_none() {
                        ttft_ms = Some(started.elapsed().as_millis() as u64);
                    }
                    full_text.push_str(t_piece);
                    on_delta(Delta::Text(t_piece.to_string()));
                } else {
                    let (vis, calls) = filter.push(t_piece);
                    if !vis.is_empty() {
                        if ttft_ms.is_none() {
                            ttft_ms = Some(started.elapsed().as_millis() as u64);
                        }
                        full_text.push_str(&vis);
                        on_delta(Delta::Text(vis));
                    }
                    for call in calls {
                        let block_index = native_calls.len() + inline_calls.len();
                        if ttft_ms.is_none() {
                            ttft_ms = Some(started.elapsed().as_millis() as u64);
                        }
                        on_delta(Delta::ToolStart {
                            block_index,
                            id: call.id.clone(),
                            name: call.name.clone(),
                        });
                        on_delta(Delta::ToolArguments {
                            block_index,
                            fragment: call.arguments.clone(),
                        });
                        inline_calls.push(call);
                    }
                }
            }

            if let Some(tcs) = v
                .get("tool_calls")
                .or_else(|| delta_obj.and_then(|d| d.get("tool_calls")))
                .and_then(Value::as_array)
            {
                for (pos, tc) in tcs.iter().enumerate() {
                    let idx = tc
                        .get("index")
                        .and_then(Value::as_u64)
                        .map(|n| n as usize)
                        .unwrap_or(pos);
                    let entry = native_calls.entry(idx).or_insert_with(|| ToolCall {
                        id: format!(
                            "call_trae_{idx}_{}",
                            &uuid::Uuid::new_v4().simple().to_string()[..8]
                        ),
                        name: String::new(),
                        arguments: String::new(),
                    });
                    let was_empty_name = entry.name.is_empty();
                    if let Some(id_s) = tc
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        entry.id = id_s.to_string();
                    }
                    let fn_obj = tc.get("function").unwrap_or(tc);
                    if let Some(name_s) = fn_obj
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        if entry.name.is_empty() {
                            entry.name = name_s.to_string();
                        }
                    }
                    if was_empty_name && !entry.name.is_empty() {
                        if ttft_ms.is_none() {
                            ttft_ms = Some(started.elapsed().as_millis() as u64);
                        }
                        on_delta(Delta::ToolStart {
                            block_index: idx,
                            id: entry.id.clone(),
                            name: entry.name.clone(),
                        });
                    }
                    if let Some(args_v) = fn_obj.get("arguments") {
                        let chunk_s = match args_v {
                            Value::String(s) => s.clone(),
                            other if other.is_object() => other.to_string(),
                            _ => String::new(),
                        };
                        if !chunk_s.is_empty() {
                            entry.arguments.push_str(&chunk_s);
                            on_delta(Delta::ToolArguments {
                                block_index: idx,
                                fragment: chunk_s,
                            });
                        }
                    }
                }
            }
        }
    }

    if !request.tools.is_empty() {
        let (tail_vis, tail_calls) = filter.finish();
        if !tail_vis.is_empty() {
            full_text.push_str(&tail_vis);
            on_delta(Delta::Text(tail_vis));
        }
        for call in tail_calls {
            let block_index = native_calls.len() + inline_calls.len();
            on_delta(Delta::ToolStart {
                block_index,
                id: call.id.clone(),
                name: call.name.clone(),
            });
            on_delta(Delta::ToolArguments {
                block_index,
                fragment: call.arguments.clone(),
            });
            inline_calls.push(call);
        }
    }

    let mut all_calls: Vec<ToolCall> = native_calls
        .into_values()
        .filter(|c| !c.name.is_empty())
        .map(|mut c| {
            if c.arguments.trim().is_empty() {
                c.arguments = "{}".to_string();
            }
            c
        })
        .collect();
    all_calls.extend(inline_calls);

    if !all_calls.is_empty() {
        finish_reason = FinishReason::ToolCalls;
    }

    if !usage_measured {
        let prompt_est: u32 = request
            .messages
            .iter()
            .map(|m| estimate_tokens(&m.text))
            .sum();
        usage.input_tokens = prompt_est.max(1);
        usage.output_tokens = estimate_tokens(&full_text)
            .saturating_add(estimate_tokens(&full_thinking))
            .max(1);
    }

    Ok(Completion {
        text: full_text,
        thinking: full_thinking,
        tool_calls: all_calls,
        finish_reason,
        usage,
        usage_measured,
        routed_model: Some(upstream_model.to_string()),
        ttft_ms,
        turn_ms: started.elapsed().as_millis() as u64,
        raw_response: None,
        thinking_signature: None,
        redacted_thinking: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::normalized::ToolDef;
    use nexus_store::{Db, MemorySecrets};

    #[tokio::test]
    async fn trae_upstream_streams_reasoning_and_glm_inline_tool_calls() {
        let app = axum::Router::new().route(
            "/api/agent/v3/llm_utils_chat",
            axum::routing::post(
                |headers: axum::http::HeaderMap, body: axum::Json<Value>| async move {
                    assert!(headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .starts_with("Cloud-IDE-JWT "));
                    assert_eq!(body.0["config_name"], "glm-5.3");
                    let sse = concat!(
                        "event: output\ndata: {\"reasoning_content\":\"先检查目录\",\"response\":\"好的\\n<tool_call>Read\\n<arg_key>path</arg_key><arg_value>Cargo.toml</arg_value></tool_call>\"}\n\n",
                        "event: token_usage\ndata: {\"prompt_tokens\":20,\"completion_tokens\":10}\n\n",
                        "event: done\ndata: {\"finish_reason\":\"stop\"}\n\n"
                    );
                    axum::response::Response::builder()
                        .header("content-type", "text/event-stream")
                        .body(axum::body::Body::from(sse))
                        .unwrap()
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets = Arc::new(MemorySecrets::new());
        let svc = Arc::new(TraeService::new(db, secrets));
        let acct = svc
            .upsert_account_record(
                TraeBackend::Domestic,
                &format!("http://{addr}"),
                &format!("http://{addr}"),
                Some("1001".into()),
                Some("tester".into()),
                None,
                None,
                "ono9krqynydwx5",
                "1234567890123456",
                "abcdef0123456789abcdef0123456789",
                "jwt_test",
                None,
                None,
                None,
                None,
            )
            .unwrap();

        let upstream = TraeUpstream::with_endpoint(svc, format!("http://{addr}"));
        let req = ChatRequest {
            model: "trae/glm-5.3".into(),
            messages: vec![Message::text(Role::User, "read cargo")],
            tools: vec![ToolDef {
                name: "Read".into(),
                description: "read file".into(),
                parameters: json!({
                    "type": "object",
                    "properties": { "path": { "type": "string" } }
                }),
                grammar: false,
                namespace: None,
            }],
            ..ChatRequest::default()
        };
        let cred = Credential {
            label: acct.label,
            access_token: "jwt_test".into(),
            identity: crate::identity::DeviceIdentity::derived("1001"),
        };
        let mut deltas = Vec::new();
        let done = upstream
            .run(&cred, &req, &mut |d| deltas.push(d))
            .await
            .unwrap();
        assert_eq!(done.thinking, "先检查目录");
        assert_eq!(done.text.trim(), "好的");
        assert_eq!(done.finish_reason, FinishReason::ToolCalls);
        assert_eq!(done.tool_calls.len(), 1);
        assert_eq!(done.tool_calls[0].name, "Read");
        assert_eq!(done.usage.input_tokens, 20);
        assert_eq!(done.usage.output_tokens, 10);
    }
}
