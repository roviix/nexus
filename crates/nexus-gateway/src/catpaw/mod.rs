//! 美团妙手 CatPaw 网关出站：`round -> event -> turn` 三步累积差分 SSE。
//!
//! 关键协议细节：
//! 1. `POST /api/agent/conversation/round` 创建会话轮次；
//! 2. `POST /api/agent/conversation/event` 发送 `running` 状态；
//! 3. `POST /api/agent/conversation/turn` 消费累积式全量文本 SSE，对比已提交字节长度切片输出增量；
//! 4. 同时兼容原生 `tool_use` 内容块与提示词工具调用块；
//! 5. 拦截 HTTP 200 余额耗尽软提示帧（`model == null` 且以 `"当前余额不足以完成本次操作"` 开头）并转为 429 `Quota`。

use crate::dsml::DsmlStreamFilter;
use crate::error::{UpstreamError, UpstreamKind};
use crate::lane::{BoxFuture, Credential};
use crate::normalized::{
    estimate_tokens, ChatRequest, Completion, Delta, FinishReason, InputBasis, Message, Role,
    ToolCall, ToolDef, Usage,
};
use crate::sse::SseDecoder;
use crate::upstream::{DeltaSink, Upstream};
use futures_util::StreamExt;
use nexus_catpaw::{
    build_event_body, build_round_body, build_turn_body, catpaw_gateway_headers,
    is_credit_gate_exhausted, model_type_for_slug, strip_route_prefix, CatpawService,
    AGENT_BASE_URL,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub struct CatpawUpstream {
    accounts: Arc<CatpawService>,
    base_url_override: Option<String>,
}

impl CatpawUpstream {
    pub fn new(accounts: Arc<CatpawService>) -> Self {
        Self {
            accounts,
            base_url_override: None,
        }
    }

    #[cfg(test)]
    pub fn with_base_url(accounts: Arc<CatpawService>, base_url: String) -> Self {
        Self {
            accounts,
            base_url_override: Some(base_url),
        }
    }

    async fn run(
        &self,
        credential: &Credential,
        request: &ChatRequest,
        on_delta: DeltaSink<'_>,
    ) -> Result<Completion, UpstreamError> {
        let started = Instant::now();
        if request.messages.iter().any(|m| !m.images.is_empty()) {
            return Err(UpstreamError::new(
                UpstreamKind::BadRequest,
                400,
                "美团妙手当前对话通道仅支持文本与工具调用，不支持直接传入图片。",
            ));
        }

        let acct = self.accounts.find_by_label_or_id(&credential.label);
        let custom_models = acct
            .as_ref()
            .map(|a| a.model_entries.as_slice())
            .unwrap_or(&[]);
        let model_type = model_type_for_slug(&request.model, custom_models);
        let prompt = flatten_catpaw_prompt(&request.messages, &request.tools);

        let conv_id = uuid::Uuid::new_v4().to_string();
        let msg_id = uuid::Uuid::new_v4().to_string();
        let turn_id = uuid::Uuid::new_v4().to_string();
        let token = credential.access_token.trim();

        let base = self
            .base_url_override
            .as_deref()
            .unwrap_or(AGENT_BASE_URL)
            .trim_end_matches('/');
        let client = crate::inference::http_client();

        // Step 1: conversation/round
        let mut round_req = client
            .post(format!("{base}/api/agent/conversation/round"))
            .timeout(Duration::from_secs(30))
            .json(&build_round_body(&conv_id, &msg_id, &prompt, model_type));
        for (k, v) in catpaw_gateway_headers(token, Some("0.2"), Some("conversation.round"), false)
        {
            round_req = round_req.header(k, v);
        }
        let round_resp = round_req.send().await.map_err(|e| {
            UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!("连接美团妙手创建会话失败：{e}"),
            )
        })?;
        check_step_response(&self.accounts, &credential.label, round_resp, "创建会话").await?;

        // Step 2: conversation/event
        let mut evt_req = client
            .post(format!("{base}/api/agent/conversation/event"))
            .timeout(Duration::from_secs(20))
            .json(&build_event_body(&conv_id));
        for (k, v) in catpaw_gateway_headers(token, Some("0.3"), Some("conversation.event"), false)
        {
            evt_req = evt_req.header(k, v);
        }
        let evt_resp = evt_req.send().await.map_err(|e| {
            UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!("启动美团妙手会话状态失败：{e}"),
            )
        })?;
        check_step_response(&self.accounts, &credential.label, evt_resp, "启动会话").await?;

        // Step 3: conversation/turn (SSE)
        let mut turn_req = client
            .post(format!("{base}/api/agent/conversation/turn"))
            .timeout(Duration::from_secs(900))
            .json(&build_turn_body(
                &conv_id, &turn_id, &msg_id, &prompt, model_type,
            ));
        for (k, v) in catpaw_gateway_headers(token, Some("0.4.1"), Some("conversation.turn"), true)
        {
            turn_req = turn_req.header(k, v);
        }
        let turn_resp = turn_req.send().await.map_err(|e| {
            UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!("连接美团妙手流式生成失败：{e}"),
            )
        })?;
        let status = turn_resp.status().as_u16();
        if !(200..300).contains(&status) {
            let text = turn_resp.text().await.unwrap_or_default();
            return Err(classify_catpaw_error(
                &self.accounts,
                &credential.label,
                status,
                &text,
            ));
        }

        on_delta(Delta::Headers(Vec::new()));
        let mut stream = turn_resp.bytes_stream();
        let mut decoder = SseDecoder::default();
        let mut filter = DsmlStreamFilter::new(request.tools.clone());

        let mut prev_text = String::new();
        let mut prev_thinking = String::new();
        let mut visible_text = String::new();
        let mut tool_calls: Vec<ToolCall> = Vec::new();
        let mut native_tools: BTreeMap<String, (String, String)> = BTreeMap::new();
        let mut routed_model: Option<String> = None;
        let mut usage = Usage {
            input_basis: InputBasis::IncludesCache,
            ..Usage::default()
        };
        let mut usage_measured = false;
        let mut ttft_ms: Option<u64> = None;

        while let Some(chunk_res) = stream.next().await {
            let chunk = chunk_res.map_err(|e| {
                UpstreamError::new(
                    UpstreamKind::Upstream,
                    502,
                    format!("读取美团妙手流数据中断：{e}"),
                )
            })?;
            for ev in decoder.push(&chunk) {
                process_turn_frame(
                    &ev.data,
                    &request.tools,
                    &mut filter,
                    &mut prev_text,
                    &mut prev_thinking,
                    &mut visible_text,
                    &mut tool_calls,
                    &mut native_tools,
                    &mut routed_model,
                    &mut usage,
                    &mut usage_measured,
                    &mut ttft_ms,
                    started,
                    on_delta,
                )?;
            }
        }
        for ev in decoder.finish() {
            process_turn_frame(
                &ev.data,
                &request.tools,
                &mut filter,
                &mut prev_text,
                &mut prev_thinking,
                &mut visible_text,
                &mut tool_calls,
                &mut native_tools,
                &mut routed_model,
                &mut usage,
                &mut usage_measured,
                &mut ttft_ms,
                started,
                on_delta,
            )?;
        }

        // 原生 tool_use 块优先交付
        for (call_id, (name, params)) in native_tools {
            let block_index = tool_calls.len();
            on_delta(Delta::ToolStart {
                block_index,
                id: call_id.clone(),
                name: name.clone(),
            });
            on_delta(Delta::ToolArguments {
                block_index,
                fragment: params.clone(),
            });
            tool_calls.push(ToolCall {
                id: call_id,
                name,
                arguments: if params.trim().is_empty() {
                    "{}".into()
                } else {
                    params
                },
            });
        }

        if !request.tools.is_empty() && tool_calls.is_empty() {
            let (tail_vis, tail_calls) = filter.finish();
            if !tail_vis.is_empty() {
                visible_text.push_str(&tail_vis);
                on_delta(Delta::Text(tail_vis));
            }
            for call in tail_calls {
                let block_index = tool_calls.len();
                on_delta(Delta::ToolStart {
                    block_index,
                    id: call.id.clone(),
                    name: call.name.clone(),
                });
                on_delta(Delta::ToolArguments {
                    block_index,
                    fragment: call.arguments.clone(),
                });
                tool_calls.push(call);
            }
        }

        if !usage_measured {
            usage.input_tokens = estimate_tokens(&prompt).max(1);
            usage.output_tokens = estimate_tokens(&visible_text)
                .saturating_add(estimate_tokens(&prev_thinking))
                .max(1);
        }

        let finish_reason = if !tool_calls.is_empty() {
            FinishReason::ToolCalls
        } else {
            FinishReason::Stop
        };

        Ok(Completion {
            text: visible_text,
            thinking: prev_thinking,
            tool_calls,
            finish_reason,
            usage,
            usage_measured,
            routed_model: routed_model
                .or_else(|| Some(format!("catpaw/{}", strip_route_prefix(&request.model)))),
            ttft_ms,
            turn_ms: started.elapsed().as_millis() as u64,
            raw_response: None,
            thinking_signature: None,
            redacted_thinking: None,
        })
    }
}

impl Upstream for CatpawUpstream {
    fn stream<'a>(
        &'a self,
        credential: &'a Credential,
        request: &'a ChatRequest,
        on_delta: DeltaSink<'a>,
    ) -> BoxFuture<'a, Result<Completion, UpstreamError>> {
        Box::pin(self.run(credential, request, on_delta))
    }
}

#[allow(clippy::too_many_arguments)]
fn process_turn_frame(
    raw_data: &str,
    req_tools: &[ToolDef],
    filter: &mut DsmlStreamFilter,
    prev_text: &mut String,
    prev_thinking: &mut String,
    visible_text: &mut String,
    tool_calls: &mut Vec<ToolCall>,
    native_tools: &mut BTreeMap<String, (String, String)>,
    routed_model: &mut Option<String>,
    usage: &mut Usage,
    usage_measured: &mut bool,
    ttft_ms: &mut Option<u64>,
    started: Instant,
    on_delta: DeltaSink<'_>,
) -> Result<(), UpstreamError> {
    let trimmed = raw_data.trim();
    if trimmed.is_empty() || trimmed == "[DONE]" {
        return Ok(());
    }
    let Ok(frame) = serde_json::from_str::<Value>(trimmed) else {
        return Ok(());
    };

    if let Some(err_obj) = frame.get("error").filter(|v| !v.is_null()) {
        let msg = err_obj
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("美团妙手流返回错误");
        let is_quota = msg.contains("余额不足") || msg.contains("积分不足");
        return Err(UpstreamError::new(
            if is_quota {
                UpstreamKind::Quota
            } else {
                UpstreamKind::Upstream
            },
            if is_quota { 429 } else { 502 },
            msg.to_string(),
        ));
    }

    if let Some(u) = frame.pointer("/contextInfo/usage") {
        if let Some(inp) = u
            .get("prompt_tokens")
            .or_else(|| u.get("promptTokens"))
            .and_then(Value::as_u64)
        {
            usage.input_tokens = inp as u32;
            *usage_measured = true;
        }
        if let Some(out) = u
            .get("completion_tokens")
            .or_else(|| u.get("completionTokens"))
            .and_then(Value::as_u64)
        {
            usage.output_tokens = out as u32;
            *usage_measured = true;
        }
        if let Some(cr) = u
            .get("cache_read_tokens")
            .or_else(|| u.get("cacheReadTokens"))
            .and_then(Value::as_u64)
        {
            usage.cache_read_tokens = cr as u32;
        }
        if let Some(cw) = u
            .get("cache_write_tokens")
            .or_else(|| u.get("cacheWriteTokens"))
            .and_then(Value::as_u64)
        {
            usage.cache_write_tokens = cw as u32;
        }
    }

    let Some(msg) = frame.get("message") else {
        return Ok(());
    };
    let model_str = msg.get("model").and_then(Value::as_str);
    let disp_str = msg.get("modelDisplayName").and_then(Value::as_str);
    if let Some(m) = model_str.filter(|s| !s.is_empty()) {
        *routed_model = Some(format!("catpaw/{m}"));
    }

    let has_model_tag = model_str.is_some() || disp_str.is_some() || routed_model.is_some();

    let mut cur_text = String::new();
    let mut cur_thinking = String::new();
    if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
        for b in blocks {
            match b.get("type").and_then(Value::as_str).unwrap_or("") {
                "text" => {
                    if let Some(rc) = b.get("reasoningContent").and_then(Value::as_str) {
                        cur_thinking.push_str(rc);
                    }
                    if let Some(t) = b.get("text").and_then(Value::as_str) {
                        cur_text.push_str(t);
                    }
                }
                "tool_use" => {
                    let cid = b
                        .get("toolCallId")
                        .and_then(Value::as_str)
                        .unwrap_or("call_0")
                        .to_string();
                    let tname = b
                        .get("toolName")
                        .and_then(Value::as_str)
                        .unwrap_or("tool")
                        .to_string();
                    let tparams = b
                        .get("toolParams")
                        .and_then(|v| {
                            v.as_str()
                                .map(str::to_string)
                                .or_else(|| Some(v.to_string()))
                        })
                        .unwrap_or_else(|| "{}".into());
                    native_tools.insert(cid, (tname, tparams));
                }
                _ => {}
            }
        }
    }

    // 拦截 HTTP 200 软余额不足提示帧
    if prev_text.is_empty() && is_credit_gate_exhausted(has_model_tag, &cur_text) {
        return Err(UpstreamError::new(
            UpstreamKind::Quota,
            429,
            "美团妙手当前账号积分余额不足，已切换其他可用账号。".to_string(),
        ));
    }

    let thinking_delta = diff_cumulative(prev_thinking, &cur_thinking);
    if !thinking_delta.is_empty() {
        if ttft_ms.is_none() {
            *ttft_ms = Some(started.elapsed().as_millis() as u64);
        }
        on_delta(Delta::Thinking(thinking_delta));
    }

    let text_delta = diff_cumulative(prev_text, &cur_text);
    if !text_delta.is_empty() {
        if req_tools.is_empty() {
            if ttft_ms.is_none() {
                *ttft_ms = Some(started.elapsed().as_millis() as u64);
            }
            visible_text.push_str(&text_delta);
            on_delta(Delta::Text(text_delta));
        } else {
            let (vis, calls) = filter.push(&text_delta);
            if !vis.is_empty() {
                if ttft_ms.is_none() {
                    *ttft_ms = Some(started.elapsed().as_millis() as u64);
                }
                visible_text.push_str(&vis);
                on_delta(Delta::Text(vis));
            }
            for call in calls {
                let block_index = tool_calls.len();
                if ttft_ms.is_none() {
                    *ttft_ms = Some(started.elapsed().as_millis() as u64);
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
                tool_calls.push(call);
            }
        }
    }

    Ok(())
}

fn diff_cumulative(prev: &mut String, cur: &str) -> String {
    if cur.is_empty() || cur == prev.as_str() {
        return String::new();
    }
    let delta = if let Some(rest) = cur.strip_prefix(prev.as_str()) {
        rest.to_string()
    } else if cur.chars().count() > prev.chars().count() {
        cur.chars().skip(prev.chars().count()).collect()
    } else {
        String::new()
    };
    *prev = cur.to_string();
    delta
}

async fn check_step_response(
    accounts: &CatpawService,
    label: &str,
    resp: reqwest::Response,
    step_name: &str,
) -> Result<(), UpstreamError> {
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        return Err(classify_catpaw_error(accounts, label, status, &text));
    }
    if let Ok(v) = serde_json::from_str::<Value>(&text) {
        let code = v.get("code").and_then(Value::as_i64).unwrap_or(0);
        if code != 0 {
            let msg = v
                .get("message")
                .or_else(|| v.get("msg"))
                .and_then(Value::as_str)
                .unwrap_or("上游拒绝请求");
            if code == 4010 || code == 4011 {
                accounts.mark_auth_failed(label, "登录态已过期");
                return Err(UpstreamError::new(
                    UpstreamKind::Auth,
                    401,
                    format!("美团妙手{step_name}鉴权失败：{msg}"),
                ));
            }
            if msg.contains("余额不足") || msg.contains("积分不足") {
                return Err(UpstreamError::new(
                    UpstreamKind::Quota,
                    429,
                    format!("美团妙手积分不足：{msg}"),
                ));
            }
            return Err(UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!("美团妙手{step_name}返回错误（{code}）：{msg}"),
            ));
        }
    }
    Ok(())
}

fn classify_catpaw_error(
    accounts: &CatpawService,
    label: &str,
    status: u16,
    text: &str,
) -> UpstreamError {
    if status == 401 || status == 403 {
        accounts.mark_auth_failed(label, "登录态被拒绝");
        return UpstreamError::new(
            UpstreamKind::Auth,
            status,
            format!("美团妙手登录态已过期（{status}），请重新登录或导入。"),
        );
    }
    if status == 429 {
        return UpstreamError::new(
            UpstreamKind::RateLimit,
            429,
            "美团妙手触发短暂频率限制，正在冷却重试。".to_string(),
        );
    }
    if status == 402 || text.contains("余额不足") || text.contains("积分不足") {
        return UpstreamError::new(
            UpstreamKind::Quota,
            429,
            format!("美团妙手积分不足：{text}"),
        );
    }
    UpstreamError::new(
        UpstreamKind::Upstream,
        status.max(502),
        format!("美团妙手返回 {status}：{text}"),
    )
}

fn flatten_catpaw_prompt(messages: &[Message], tools: &[ToolDef]) -> String {
    let mut sections: Vec<String> = Vec::new();
    if !tools.is_empty() {
        let mut tool_spec = String::from(
            "[System Instructions]\nWhen calling a client tool, output an XML block in the exact shape:\n<tool_call>{\"name\":\"TOOL_NAME\",\"arguments\":{...}}</tool_call>\nAvailable client tools:\n",
        );
        for t in tools {
            let p = serde_json::to_string(&t.parameters).unwrap_or_else(|_| json!({}).to_string());
            tool_spec.push_str(&format!(
                "- {}: {} (parameters: {})\n",
                t.name, t.description, p
            ));
        }
        sections.push(tool_spec);
    }

    if messages.len() == 1 && tools.is_empty() && messages[0].role == Role::User {
        return messages[0].text.clone();
    }

    for m in messages {
        match m.role {
            Role::System => {
                if !m.text.trim().is_empty() {
                    sections.push(format!("[System Instructions]\n{}", m.text.trim()));
                }
            }
            Role::User => {
                if !m.text.trim().is_empty() {
                    sections.push(format!("[User]\n{}", m.text.trim()));
                }
            }
            Role::Assistant => {
                let mut body = m.text.trim().to_string();
                for tc in &m.tool_calls {
                    body.push_str(&format!(
                        "\n<tool_call>{}</tool_call>",
                        json!({ "name": tc.name, "arguments": serde_json::from_str::<Value>(&tc.arguments).unwrap_or(Value::Null) })
                    ));
                }
                if !body.trim().is_empty() {
                    sections.push(format!("[Assistant]\n{}", body.trim()));
                }
            }
            Role::Tool => {
                for r in &m.tool_results {
                    sections.push(format!("[Tool Result {}]\n{}", r.tool_name, r.text));
                }
                if m.tool_results.is_empty() && !m.text.trim().is_empty() {
                    sections.push(format!("[Tool Result]\n{}", m.text.trim()));
                }
            }
        }
    }

    sections.join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::DeviceIdentity;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::post;
    use axum::Router;
    use nexus_store::{Db, MemorySecrets};

    #[tokio::test]
    async fn executes_round_event_turn_and_diffs_cumulative_sse() {
        let app = Router::new()
            .route(
                "/api/agent/conversation/round",
                post(|headers: HeaderMap, body: axum::Json<Value>| async move {
                    assert_eq!(
                        headers.get("m-appkey").and_then(|v| v.to_str().ok()),
                        Some("com.sankuai.mcopilot.cli")
                    );
                    assert!(headers
                        .get("cookie")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .contains("X-Passport-Token=cp-tok"));
                    assert_eq!(body.0["source"], "CatX");
                    assert_eq!(body.0["mode"], "CATX_APP");
                    let cid = body.0["conversationId"].as_str().unwrap_or("").to_string();
                    axum::Json(json!({ "code": 0, "data": { "conversationId": cid } }))
                }),
            )
            .route(
                "/api/agent/conversation/event",
                post(|| async { axum::Json(json!({ "code": 0 })) }),
            )
            .route(
                "/api/agent/conversation/turn",
                post(|| async {
                    let f1 = json!({
                        "message": {
                            "type": "assistant",
                            "model": "longcat-2.0",
                            "content": [{ "type": "text", "text": "你好", "reasoningContent": "先想" }]
                        }
                    });
                    let f2 = json!({
                        "message": {
                            "type": "assistant",
                            "model": "longcat-2.0",
                            "content": [{ "type": "text", "text": "你好，世界", "reasoningContent": "先想清楚" }],
                            "finished": true
                        },
                        "contextInfo": {
                            "usage": { "prompt_tokens": 20, "completion_tokens": 8, "cache_read_tokens": 100 }
                        }
                    });
                    let sse = format!("data: {f1}\n\ndata: {f2}\n\ndata: [DONE]\n\n");
                    ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], sse).into_response()
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets = Arc::new(MemorySecrets::new());
        let svc = Arc::new(CatpawService::new(db, secrets));
        let upstream = CatpawUpstream::with_base_url(svc, format!("http://{addr}"));

        let req = ChatRequest {
            model: "catpaw/longcat-2.0".into(),
            messages: vec![Message::text(Role::User, "say hi")],
            ..ChatRequest::default()
        };
        let cred = Credential {
            label: "妙手 · test".into(),
            access_token: "cp-tok".into(),
            identity: DeviceIdentity::derived("cp"),
        };

        let mut text_chunks = Vec::new();
        let done = upstream
            .run(&cred, &req, &mut |d| {
                if let Delta::Text(s) = d {
                    text_chunks.push(s);
                }
            })
            .await
            .unwrap();
        assert_eq!(text_chunks, vec!["你好".to_string(), "，世界".to_string()]);
        assert_eq!(done.text, "你好，世界");
        assert_eq!(done.thinking, "先想清楚");
        assert_eq!(done.usage.input_tokens, 20);
        assert_eq!(done.usage.cache_read_tokens, 100);
    }

    #[tokio::test]
    async fn intercepts_http_200_credit_gate_as_quota_429() {
        let app = Router::new()
            .route(
                "/api/agent/conversation/round",
                post(|body: axum::Json<Value>| async move {
                    let cid = body.0["conversationId"].as_str().unwrap_or("").to_string();
                    axum::Json(json!({ "code": 0, "data": { "conversationId": cid } }))
                }),
            )
            .route(
                "/api/agent/conversation/event",
                post(|| async { axum::Json(json!({ "code": 0 })) }),
            )
            .route(
                "/api/agent/conversation/turn",
                post(|| async {
                    let f1 = json!({
                        "message": {
                            "type": "assistant",
                            "model": null,
                            "modelDisplayName": null,
                            "content": [{ "type": "text", "text": "当前余额不足以完成本次操作，请前往 https://credit.catpaw.meituan.com/#/plan 充值" }]
                        }
                    });
                    let sse = format!("data: {f1}\n\ndata: [DONE]\n\n");
                    (StatusCode::OK, [(axum::http::header::CONTENT_TYPE, "text/event-stream")], sse)
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets = Arc::new(MemorySecrets::new());
        let svc = Arc::new(CatpawService::new(db, secrets));
        let upstream = CatpawUpstream::with_base_url(svc, format!("http://{addr}"));

        let req = ChatRequest {
            model: "catpaw/longcat-2.0".into(),
            messages: vec![Message::text(Role::User, "hi")],
            ..ChatRequest::default()
        };
        let cred = Credential {
            label: "妙手 · test".into(),
            access_token: "cp-tok".into(),
            identity: DeviceIdentity::derived("cp"),
        };
        let err = upstream.run(&cred, &req, &mut |_| {}).await.unwrap_err();
        assert_eq!(err.kind, UpstreamKind::Quota);
        assert_eq!(err.status, 429);
    }
}
