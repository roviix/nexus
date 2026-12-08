//! Ollama 本地兼容接口（`/api/version`、`/api/tags`、`/api/ps`、`/api/show`、`/api/chat`、`/api/generate`）。
//!
//! 许多编辑器插件（如 VS Code Copilot 自定义本地模型、Visual Studio、Zed Ollama 模式）只允许连接
//! 本地 Ollama 地址而不开放任意第三方 OpenAI 接口，且往往不提供 API Key 输入框。
//!
//! 安全边界：
//! - 纯本机回环监听、无反向代理转发头、无外部网页 `Origin` 头且未显式携带 `nx-` / `nxk-` 凭证时，
//!   本机桌面/终端客户端可直接免密调用；
//! - 一旦来自外部网页 `Origin`（防浏览器跨站消耗配额）、经过反向代理、监听在局域网/公网，或显式带了子密钥，
//!   一律执行完整的 `KeyRing` 鉴权、通道白名单、子密钥预算与 RPM 限流。

use crate::channel::{qualify, Capability};
use crate::inbound::Dialect;
use crate::normalized::{
    ChatRequest, Completion, Delta, FinishReason, ImageInput, Message, Role, Sampling, ToolCall,
    ToolChoice, ToolDef, ToolResult,
};
use crate::server::{
    authenticate_ollama_request, collect_models_for_caller, run_internal_chat, LoopbackOnly, Scope,
    Shared,
};
use axum::body::Body;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use bytes::Bytes;
use serde_json::{json, Value};
use tokio::sync::mpsc;

pub(crate) fn routes(gw: Shared, scope: Scope, loopback_only: bool) -> Router {
    Router::new()
        .route("/version", get(version))
        .route("/tags", get(tags))
        .route("/ps", get(ps))
        .route("/show", post(show))
        .route("/chat", post(chat))
        .route("/generate", post(generate))
        .layer(Extension(scope))
        .layer(Extension(LoopbackOnly(loopback_only)))
        .with_state(gw)
}

fn now_rfc3339() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "2026-01-01T00:00:00Z".into())
}

fn ollama_err(status: u16, message: &str) -> Response {
    let code = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    (code, Json(json!({ "error": message }))).into_response()
}

/// Ollama 客户端常在模型名末尾自动补 `:latest`；除非真有模型带 `:latest`，否则剥掉再匹配。
fn strip_latest<'a>(raw: &'a str, known_ids: &[String]) -> &'a str {
    let trimmed = raw.trim();
    if known_ids.iter().any(|k| k.eq_ignore_ascii_case(trimmed)) {
        return trimmed;
    }
    trimmed.strip_suffix(":latest").unwrap_or(trimmed)
}

async fn version() -> Response {
    Json(json!({ "version": "0.6.4" })).into_response()
}

async fn ps(
    State(gw): State<Shared>,
    Extension(LoopbackOnly(loopback_only)): Extension<LoopbackOnly>,
    headers: HeaderMap,
) -> Response {
    if let Err((status, msg)) = authenticate_ollama_request(&gw, &headers, loopback_only, false) {
        return ollama_err(status, &msg);
    }
    Json(json!({ "models": [] })).into_response()
}

async fn tags(
    State(gw): State<Shared>,
    Extension(scope): Extension<Scope>,
    Extension(LoopbackOnly(loopback_only)): Extension<LoopbackOnly>,
    headers: HeaderMap,
) -> Response {
    let principal = match authenticate_ollama_request(&gw, &headers, loopback_only, false) {
        Ok(p) => p,
        Err((status, msg)) => return ollama_err(status, &msg),
    };
    let (data, _) = collect_models_for_caller(&gw, scope, &principal);
    let now = now_rfc3339();
    let models: Vec<Value> = data
        .into_iter()
        .filter_map(|item| {
            let id = item.get("id")?.as_str()?;
            let digest = crate::identity::sha256_hex(id.as_bytes());
            let family = item
                .get("owned_by")
                .and_then(Value::as_str)
                .unwrap_or("nexus");
            Some(json!({
                "name": id,
                "model": id,
                "modified_at": now,
                "size": 0,
                "digest": digest,
                "details": {
                    "parent_model": "",
                    "format": "gguf",
                    "family": family,
                    "families": [family],
                    "parameter_size": "cloud",
                    "quantization_level": "none",
                }
            }))
        })
        .collect();
    Json(json!({ "models": models })).into_response()
}

async fn show(
    State(gw): State<Shared>,
    Extension(scope): Extension<Scope>,
    Extension(LoopbackOnly(loopback_only)): Extension<LoopbackOnly>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let principal = match authenticate_ollama_request(&gw, &headers, loopback_only, false) {
        Ok(p) => p,
        Err((status, msg)) => return ollama_err(status, &msg),
    };
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return ollama_err(400, &format!("invalid JSON body: {e}")),
    };
    let raw_name = v
        .get("model")
        .or_else(|| v.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if raw_name.is_empty() {
        return ollama_err(400, "model name is required");
    }
    let (data, _) = collect_models_for_caller(&gw, scope, &principal);
    let known: Vec<String> = data
        .iter()
        .filter_map(|m| m.get("id").and_then(Value::as_str).map(str::to_string))
        .collect();
    let clean = strip_latest(raw_name, &known);
    let lower = clean.to_ascii_lowercase();
    let mut caps = vec!["completion", "tools", "vision"];
    if lower.contains("opus")
        || lower.contains("sonnet")
        || lower.contains("gpt-5")
        || lower.contains("gpt-6")
        || lower.contains("o1")
        || lower.contains("o3")
        || lower.contains("o4")
        || lower.contains("gemini")
        || lower.contains("grok")
        || lower.contains("deepseek")
        || lower.contains("r1")
        || lower.contains("qwq")
        || lower.contains("thinking")
        || lower.contains("kimi")
        || lower.contains("glm")
    {
        caps.push("thinking");
    }
    Json(json!({
        "modelfile": format!("FROM {clean}"),
        "parameters": "",
        "template": "{{ .Prompt }}",
        "capabilities": caps,
        "details": {
            "parent_model": "",
            "format": "gguf",
            "family": "nexus",
            "families": ["nexus"],
            "parameter_size": "cloud",
            "quantization_level": "none",
        },
        "model_info": {
            "general.architecture": "nexus",
            "general.basename": clean,
            "nexus.context_length": 200_000,
            "nexus.embedding_length": 4096,
        },
        "modified_at": now_rfc3339(),
    }))
    .into_response()
}

fn sniff_image_mime(b64: &str) -> &'static str {
    let s = b64.trim();
    if s.starts_with("/9j/") {
        "image/jpeg"
    } else if s.starts_with("R0lGOD") {
        "image/gif"
    } else if s.starts_with("UklGR") {
        "image/webp"
    } else if s.starts_with("JVBERi0") {
        "application/pdf"
    } else {
        "image/png"
    }
}

fn parse_ollama_tools(raw: Option<&Value>) -> Vec<ToolDef> {
    let Some(Value::Array(items)) = raw else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        let Some(f) = item
            .get("function")
            .or(Some(item))
            .and_then(Value::as_object)
        else {
            continue;
        };
        let Some(name) = f.get("name").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        let description = f
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let parameters = f
            .get("parameters")
            .cloned()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
        out.push(ToolDef {
            name: name.to_string(),
            description,
            parameters,
            grammar: false,
            namespace: None,
        });
    }
    out
}

fn parse_ollama_sampling(body: &Value) -> Sampling {
    let opts = body.get("options").and_then(Value::as_object);
    let f32_opt = |k: &str| {
        opts.and_then(|o| o.get(k))
            .or_else(|| body.get(k))
            .and_then(Value::as_f64)
            .map(|n| n as f32)
    };
    let max_output_tokens = opts
        .and_then(|o| o.get("num_predict"))
        .and_then(Value::as_i64)
        .filter(|&n| n > 0)
        .map(|n| n as u32);
    let stop_sequences = match opts
        .and_then(|o| o.get("stop"))
        .or_else(|| body.get("stop"))
    {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    };
    Sampling {
        max_output_tokens,
        temperature: f32_opt("temperature"),
        top_p: f32_opt("top_p"),
        stop_sequences,
    }
}

fn ollama_synthetic_inbound(body: &Value, stream: bool) -> crate::normalized::RawInbound {
    let mut syn = serde_json::Map::new();
    match body.get("think") {
        Some(Value::Bool(true)) => {
            syn.insert("reasoning_effort".into(), json!("medium"));
        }
        Some(Value::Bool(false)) => {
            syn.insert("reasoning_effort".into(), json!("none"));
        }
        Some(Value::String(level)) => {
            syn.insert("reasoning_effort".into(), json!(level));
        }
        _ => {}
    }
    match body.get("format") {
        Some(Value::String(s)) if s.eq_ignore_ascii_case("json") => {
            syn.insert("response_format".into(), json!({ "type": "json_object" }));
        }
        Some(schema @ Value::Object(_)) => {
            syn.insert(
                "response_format".into(),
                json!({
                    "type": "json_schema",
                    "json_schema": { "name": "response", "schema": schema },
                }),
            );
        }
        _ => {}
    }
    crate::normalized::RawInbound {
        dialect: Dialect::OpenAiChat,
        body: std::sync::Arc::new(Value::Object(syn)),
        stream,
        headers: Vec::new(),
    }
}

fn ollama_done_reason(reason: FinishReason) -> &'static str {
    match reason {
        FinishReason::Length => "length",
        _ => "stop",
    }
}

async fn chat(
    State(gw): State<Shared>,
    Extension(scope): Extension<Scope>,
    Extension(LoopbackOnly(loopback_only)): Extension<LoopbackOnly>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let principal = match authenticate_ollama_request(&gw, &headers, loopback_only, true) {
        Ok(p) => p,
        Err((status, msg)) => return ollama_err(status, &msg),
    };
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return ollama_err(400, &format!("invalid JSON body: {e}")),
    };
    let raw_model = v
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let msgs_arr = v.get("messages").and_then(Value::as_array);
    // 空 messages 是 Ollama 预热请求：立即回 done_reason = "load"，不白跑上游额度。
    if msgs_arr.is_none_or(|a| a.is_empty()) {
        return Json(json!({
            "model": raw_model,
            "created_at": now_rfc3339(),
            "message": { "role": "assistant", "content": "" },
            "done": true,
            "done_reason": "load",
        }))
        .into_response();
    }

    let (known_data, _) = collect_models_for_caller(&gw, scope, &principal);
    let known_ids: Vec<String> = known_data
        .iter()
        .filter_map(|m| m.get("id").and_then(Value::as_str).map(str::to_string))
        .collect();
    let requested = strip_latest(&raw_model, &known_ids).to_string();

    let mut messages = Vec::new();
    let mut call_seq = 0usize;
    let mut pending_calls: Vec<(String, String)> = Vec::new();

    for m in msgs_arr.unwrap() {
        let Some(mo) = m.as_object() else { continue };
        let role_str = mo
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("user")
            .to_ascii_lowercase();
        let content = mo
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let mut imgs = Vec::new();
        if let Some(arr) = mo.get("images").and_then(Value::as_array) {
            for item in arr {
                if let Some(b64) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    let clean_b64 = b64.split_once(";base64,").map(|(_, d)| d).unwrap_or(b64);
                    imgs.push(ImageInput {
                        data: clean_b64.to_string(),
                        mime_type: sniff_image_mime(clean_b64).to_string(),
                    });
                }
            }
        }
        match role_str.as_str() {
            "system" => messages.push(Message::text(Role::System, content)),
            "assistant" => {
                let mut reasoning = Vec::new();
                if let Some(th) = mo
                    .get("thinking")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    reasoning.push(crate::normalized::Reasoning {
                        text: th.to_string(),
                        signature: None,
                        redacted: None,
                    });
                }
                let mut tool_calls = Vec::new();
                if let Some(calls) = mo.get("tool_calls").and_then(Value::as_array) {
                    for c in calls {
                        let Some(fn_obj) = c.get("function").and_then(Value::as_object) else {
                            continue;
                        };
                        let name = fn_obj
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_string();
                        if name.is_empty() {
                            continue;
                        }
                        call_seq += 1;
                        let id = c
                            .get("id")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("ollama_call_{call_seq}"));
                        let args = match fn_obj.get("arguments") {
                            Some(Value::String(s)) => s.clone(),
                            Some(v @ Value::Object(_)) => v.to_string(),
                            _ => "{}".to_string(),
                        };
                        pending_calls.push((id.clone(), name.clone()));
                        tool_calls.push(ToolCall {
                            id,
                            name,
                            arguments: args,
                        });
                    }
                }
                messages.push(Message {
                    role: Role::Assistant,
                    text: content,
                    images: Vec::new(),
                    tool_calls,
                    tool_results: Vec::new(),
                    reasoning,
                });
            }
            "tool" => {
                let explicit_id = mo
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let tool_name = mo
                    .get("tool_name")
                    .or_else(|| mo.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let (id, resolved_name) = if let Some(eid) = explicit_id {
                    let pos = pending_calls.iter().position(|(cid, _)| cid == &eid);
                    let n = pos.map(|i| pending_calls.remove(i).1).unwrap_or(tool_name);
                    (eid, n)
                } else if !tool_name.is_empty() {
                    let pos = pending_calls.iter().position(|(_, cn)| cn == &tool_name);
                    let cid = pos.map(|i| pending_calls.remove(i).0).unwrap_or_else(|| {
                        call_seq += 1;
                        format!("ollama_call_{call_seq}")
                    });
                    (cid, tool_name)
                } else if !pending_calls.is_empty() {
                    pending_calls.remove(0)
                } else {
                    call_seq += 1;
                    (format!("ollama_call_{call_seq}"), String::new())
                };
                messages.push(Message {
                    role: Role::Tool,
                    text: String::new(),
                    images: Vec::new(),
                    tool_calls: Vec::new(),
                    tool_results: vec![ToolResult {
                        tool_call_id: id,
                        tool_name: resolved_name,
                        text: content,
                        is_error: false,
                        images: imgs,
                    }],
                    reasoning: Vec::new(),
                });
            }
            _ => {
                messages.push(Message {
                    role: Role::User,
                    text: content,
                    images: imgs,
                    tool_calls: Vec::new(),
                    tool_results: Vec::new(),
                    reasoning: Vec::new(),
                });
            }
        }
    }

    let stream = v.get("stream").and_then(Value::as_bool).unwrap_or(true);
    let tools = parse_ollama_tools(v.get("tools"));
    let sampling = parse_ollama_sampling(&v);
    let chat_req = ChatRequest {
        model: requested.clone(),
        messages,
        tools,
        tool_choice: ToolChoice::Auto,
        sampling,
        conversation_id: None,
        raw_responses: None,
        client_headers: Default::default(),
        raw_inbound: Some(ollama_synthetic_inbound(&v, stream)),
    };

    dispatch_ollama(
        gw, scope, principal, raw_model, requested, chat_req, stream, false,
    )
    .await
}

async fn generate(
    State(gw): State<Shared>,
    Extension(scope): Extension<Scope>,
    Extension(LoopbackOnly(loopback_only)): Extension<LoopbackOnly>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let principal = match authenticate_ollama_request(&gw, &headers, loopback_only, true) {
        Ok(p) => p,
        Err((status, msg)) => return ollama_err(status, &msg),
    };
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return ollama_err(400, &format!("invalid JSON body: {e}")),
    };
    let raw_model = v
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let prompt = v.get("prompt").and_then(Value::as_str).unwrap_or("");
    if prompt.is_empty()
        && v.get("images")
            .and_then(Value::as_array)
            .is_none_or(|a| a.is_empty())
    {
        return Json(json!({
            "model": raw_model,
            "created_at": now_rfc3339(),
            "response": "",
            "done": true,
            "done_reason": "load",
        }))
        .into_response();
    }

    let (known_data, _) = collect_models_for_caller(&gw, scope, &principal);
    let known_ids: Vec<String> = known_data
        .iter()
        .filter_map(|m| m.get("id").and_then(Value::as_str).map(str::to_string))
        .collect();
    let requested = strip_latest(&raw_model, &known_ids).to_string();

    let mut messages = Vec::new();
    if let Some(sys) = v
        .get("system")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        messages.push(Message::text(Role::System, sys));
    }
    let mut imgs = Vec::new();
    if let Some(arr) = v.get("images").and_then(Value::as_array) {
        for item in arr {
            if let Some(b64) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                let clean_b64 = b64.split_once(";base64,").map(|(_, d)| d).unwrap_or(b64);
                imgs.push(ImageInput {
                    data: clean_b64.to_string(),
                    mime_type: sniff_image_mime(clean_b64).to_string(),
                });
            }
        }
    }
    messages.push(Message {
        role: Role::User,
        text: prompt.to_string(),
        images: imgs,
        tool_calls: Vec::new(),
        tool_results: Vec::new(),
        reasoning: Vec::new(),
    });

    let stream = v.get("stream").and_then(Value::as_bool).unwrap_or(true);
    let chat_req = ChatRequest {
        model: requested.clone(),
        messages,
        tools: Vec::new(),
        tool_choice: ToolChoice::Auto,
        sampling: parse_ollama_sampling(&v),
        conversation_id: None,
        raw_responses: None,
        client_headers: Default::default(),
        raw_inbound: Some(ollama_synthetic_inbound(&v, stream)),
    };

    dispatch_ollama(
        gw, scope, principal, raw_model, requested, chat_req, stream, true,
    )
    .await
}

fn format_ollama_tool_calls(calls: &[ToolCall]) -> Vec<Value> {
    calls
        .iter()
        .map(|c| {
            let args_obj = serde_json::from_str::<Value>(&c.arguments)
                .ok()
                .filter(Value::is_object)
                .unwrap_or_else(|| json!({}));
            json!({
                "id": if c.id.is_empty() { crate::inbound::random_id("call") } else { c.id.clone() },
                "type": "function",
                "function": {
                    "name": c.name,
                    "arguments": args_obj,
                }
            })
        })
        .collect()
}

fn build_final_ollama_json(
    echo_model: &str,
    c: &Completion,
    is_generate: bool,
    include_full_body: bool,
) -> Value {
    let prompt_tokens = c.usage.total_input();
    let eval_tokens = c.usage.output_tokens;
    let total_ns = c.turn_ms.saturating_mul(1_000_000);
    if is_generate {
        let mut obj = json!({
            "model": echo_model,
            "created_at": now_rfc3339(),
            "response": if include_full_body { c.text.as_str() } else { "" },
            "done": true,
            "done_reason": ollama_done_reason(c.finish_reason),
            "total_duration": total_ns,
            "prompt_eval_count": prompt_tokens,
            "eval_count": eval_tokens,
        });
        if include_full_body && !c.thinking.is_empty() {
            obj["thinking"] = json!(c.thinking);
        }
        obj
    } else {
        let mut msg = json!({
            "role": "assistant",
            "content": if include_full_body { c.text.as_str() } else { "" },
        });
        if include_full_body && !c.thinking.is_empty() {
            msg["thinking"] = json!(c.thinking);
        }
        if !c.tool_calls.is_empty() {
            msg["tool_calls"] = Value::Array(format_ollama_tool_calls(&c.tool_calls));
        }
        json!({
            "model": echo_model,
            "created_at": now_rfc3339(),
            "message": msg,
            "done": true,
            "done_reason": ollama_done_reason(c.finish_reason),
            "total_duration": total_ns,
            "prompt_eval_count": prompt_tokens,
            "eval_count": eval_tokens,
        })
    }
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_ollama(
    gw: Shared,
    scope: Scope,
    principal: crate::sub_keys::AuthPrincipal,
    raw_model: String,
    requested: String,
    mut request: ChatRequest,
    stream: bool,
    is_generate: bool,
) -> Response {
    let target = gw.scoped_model_for(&principal, scope.0, &requested);
    let reg = gw.registry();
    let resolved = reg.resolve(&target, Capability::Chat);
    if let Some(sk) = principal.sub_key() {
        if !sk.allows_channel(resolved.channel.id) {
            return ollama_err(
                403,
                &format!(
                    "sub-key is not allowed to access channel '{}'",
                    resolved.channel.id
                ),
            );
        }
    }
    let model_label = if target.trim().is_empty() {
        qualify(resolved.channel.id, &resolved.base_model)
    } else {
        target
    };
    let echo = if raw_model.is_empty() {
        model_label.clone()
    } else {
        raw_model
    };
    request.model = resolved.base_model;

    if !stream {
        let res = run_internal_chat(
            gw,
            scope.0,
            &principal,
            &requested,
            &model_label,
            &request,
            false,
            &mut |_d| false,
        )
        .await;
        return match res {
            Ok(c) => Json(build_final_ollama_json(&echo, &c, is_generate, true)).into_response(),
            Err((status, msg)) => ollama_err(status, &msg),
        };
    }

    let (tx, rx) = mpsc::unbounded_channel::<Result<Bytes, std::convert::Infallible>>();
    let (early_tx, early_rx) = tokio::sync::oneshot::channel::<Result<(), (u16, String)>>();
    tokio::spawn(async move {
        let mut early_tx = Some(early_tx);
        let mut sent_any = false;
        let mut on_delta = |d: Delta| -> bool {
            let line = match d {
                Delta::Text(s) if !s.is_empty() => {
                    if is_generate {
                        Some(json!({
                            "model": echo,
                            "created_at": now_rfc3339(),
                            "response": s,
                            "done": false,
                        }))
                    } else {
                        Some(json!({
                            "model": echo,
                            "created_at": now_rfc3339(),
                            "message": { "role": "assistant", "content": s },
                            "done": false,
                        }))
                    }
                }
                Delta::Thinking(s) if !s.is_empty() => {
                    if is_generate {
                        Some(json!({
                            "model": echo,
                            "created_at": now_rfc3339(),
                            "response": "",
                            "thinking": s,
                            "done": false,
                        }))
                    } else {
                        Some(json!({
                            "model": echo,
                            "created_at": now_rfc3339(),
                            "message": { "role": "assistant", "content": "", "thinking": s },
                            "done": false,
                        }))
                    }
                }
                _ => None,
            };
            if let Some(obj) = line {
                if let Some(ch) = early_tx.take() {
                    let _ = ch.send(Ok(()));
                }
                sent_any = true;
                let mut text = obj.to_string();
                text.push('\n');
                let _ = tx.send(Ok(Bytes::from(text)));
                return true;
            }
            false
        };

        let result = run_internal_chat(
            gw,
            scope.0,
            &principal,
            &requested,
            &model_label,
            &request,
            true,
            &mut on_delta,
        )
        .await;

        match result {
            Ok(c) => {
                if let Some(ch) = early_tx.take() {
                    let _ = ch.send(Ok(()));
                }
                if !sent_any && (!c.text.is_empty() || !c.thinking.is_empty()) {
                    let final_line = build_final_ollama_json(&echo, &c, is_generate, true);
                    let mut text = final_line.to_string();
                    text.push('\n');
                    let _ = tx.send(Ok(Bytes::from(text)));
                } else {
                    let final_line = build_final_ollama_json(&echo, &c, is_generate, false);
                    let mut text = final_line.to_string();
                    text.push('\n');
                    let _ = tx.send(Ok(Bytes::from(text)));
                }
            }
            Err((status, msg)) => {
                if let Some(ch) = early_tx.take() {
                    let _ = ch.send(Err((status, msg)));
                } else {
                    let mut err_line = json!({ "error": msg, "done": true }).to_string();
                    err_line.push('\n');
                    let _ = tx.send(Ok(Bytes::from(err_line)));
                }
            }
        }
    });

    match early_rx.await {
        Ok(Ok(())) => Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/x-ndjson")
            .header("cache-control", "no-cache")
            .body(Body::from_stream(futures_util::stream::unfold(
                rx,
                |mut rx| async move { rx.recv().await.map(|item| (item, rx)) },
            )))
            .expect("static ollama response"),
        Ok(Err((status, msg))) => ollama_err(status, &msg),
        Err(_) => ollama_err(502, "upstream closed unexpectedly"),
    }
}
