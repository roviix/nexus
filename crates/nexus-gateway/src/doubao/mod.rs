//! 豆包工作（Doubao Work）网关出站后端。
//!
//! 走纯 HTTP `/chat/completion` 工作模式 SSE，支持：
//! - 多账号 Cookie 接力与同账号会话上下文复用（换号自动压平历史重开会话）；
//! - `CHUNK_DELTA` 正文流、`STREAM_CHUNK` `block_type=10040` 思考流与 `SSE_REPLY_END` 兜底；
//! - 任意第三方工具 / MCP 工具（通过提示注入 + [`crate::dsml::DsmlStreamFilter`] 无损还原结构化 `ToolCall`）。

use crate::dsml::DsmlStreamFilter;
use crate::error::{UpstreamError, UpstreamKind};
use crate::inference::{DEFAULT_IDLE_TIMEOUT, DEFAULT_MAX_TURN};
use crate::lane::{BoxFuture, Credential};
use crate::normalized::{
    estimate_tokens, ChatRequest, Completion, Delta, FinishReason, InputBasis, Message, Role,
    ToolCall, ToolChoice, Usage,
};
use crate::sse::SseDecoder;
use crate::upstream::{DeltaSink, Upstream};
use nexus_doubao::protocol::{
    build_chat_body, build_chat_url, normalize_effort, parse_sse_event, resolve_model,
    BuildChatOptions, DoubaoSsePiece, CHAT_UA, CHAT_URL, DEFAULT_MODEL,
};
use nexus_doubao::DoubaoService;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const CONV_TTL: Duration = Duration::from_secs(2 * 60 * 60);

#[derive(Clone)]
struct StoredDoubaoConv {
    conversation_id: String,
    account_label: String,
    at: Instant,
}

pub struct DoubaoUpstream {
    #[allow(dead_code)]
    client: reqwest::Client,
    accounts: Arc<DoubaoService>,
    chat_url: String,
    conversations: Mutex<HashMap<String, StoredDoubaoConv>>,
    idle_timeout: Duration,
    max_turn: Duration,
}

impl DoubaoUpstream {
    pub fn new(accounts: Arc<DoubaoService>) -> Self {
        Self {
            client: crate::outbound::http_client(),
            accounts,
            chat_url: CHAT_URL.to_string(),
            conversations: Mutex::new(HashMap::new()),
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            max_turn: DEFAULT_MAX_TURN,
        }
    }

    #[cfg(test)]
    pub fn with_chat_url(accounts: Arc<DoubaoService>, chat_url: String) -> Self {
        Self {
            chat_url,
            ..Self::new(accounts)
        }
    }

    fn lookup_account(&self, label: &str) -> (String, String, Option<String>) {
        if let Ok(list) = self.accounts.list() {
            if let Some(a) = list.into_iter().find(|a| {
                a.label.eq_ignore_ascii_case(label) || a.account_ref.eq_ignore_ascii_case(label)
            }) {
                return (a.id.as_str().to_string(), a.device_id, a.web_id);
            }
        }
        let hash = format!("{:x}", Sha256::digest(label.as_bytes()));
        (String::new(), format!("71{}", &hash[..16]), None)
    }

    fn recall_conv(&self, key: &str, account_label: &str) -> Option<String> {
        if key.is_empty() {
            return None;
        }
        let mut map = self.conversations.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, v| v.at.elapsed() < CONV_TTL);
        map.get(key)
            .filter(|v| v.account_label.eq_ignore_ascii_case(account_label))
            .map(|v| v.conversation_id.clone())
    }

    fn remember_conv(&self, key: String, conversation_id: String, account_label: &str) {
        if key.is_empty() || conversation_id.is_empty() {
            return;
        }
        let mut map = self.conversations.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(
            key,
            StoredDoubaoConv {
                conversation_id,
                account_label: account_label.to_string(),
                at: Instant::now(),
            },
        );
    }

    fn forget_conv(&self, key: &str) {
        if key.is_empty() {
            return;
        }
        self.conversations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key);
    }

    async fn run(
        &self,
        credential: &Credential,
        request: &ChatRequest,
        on_delta: DeltaSink<'_>,
    ) -> Result<Completion, UpstreamError> {
        let resolved = resolve_model(&request.model).unwrap_or_else(|| {
            resolve_model(DEFAULT_MODEL).expect("DEFAULT_MODEL exists in Doubao table")
        });
        let effort = normalize_effort(request.requested_reasoning_effort(), resolved.effort);
        let (acct_id, device_id, web_id) = self.lookup_account(&credential.label);

        let parent_key = history_fingerprint(&request.messages, true, &request.tools);
        let existing_conv = self.recall_conv(&parent_key, &credential.label);

        let mut emitted = false;
        let first = self
            .drive_once(
                credential,
                request,
                resolved.spec.id,
                resolved.spec.upstream_key,
                resolved.spec.memory_profile,
                resolved.spec.context_window,
                resolved.spec.work_mode,
                &effort,
                &device_id,
                web_id.as_deref(),
                existing_conv.as_deref(),
                &parent_key,
                &mut |d| {
                    if !matches!(d, Delta::Headers(_)) {
                        emitted = true;
                    }
                    on_delta(d);
                },
            )
            .await;

        match first {
            Ok(done) => Ok(done),
            Err(err) if existing_conv.is_some() && err.kind != UpstreamKind::Auth && !emitted => {
                // 旧 conversation_id 失效时忘掉会话并压平完整历史重发一轮。
                self.forget_conv(&parent_key);
                let retry = self
                    .drive_once(
                        credential,
                        request,
                        resolved.spec.id,
                        resolved.spec.upstream_key,
                        resolved.spec.memory_profile,
                        resolved.spec.context_window,
                        resolved.spec.work_mode,
                        &effort,
                        &device_id,
                        web_id.as_deref(),
                        None,
                        &parent_key,
                        on_delta,
                    )
                    .await;
                if let Err(ref e2) = retry {
                    if e2.kind == UpstreamKind::Auth && !acct_id.is_empty() {
                        let _ = self.accounts.mark_auth_failed(&acct_id, &e2.message);
                    }
                }
                retry
            }
            Err(err) => {
                if err.kind == UpstreamKind::Auth && !acct_id.is_empty() {
                    let _ = self.accounts.mark_auth_failed(&acct_id, &err.message);
                }
                Err(err)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn drive_once(
        &self,
        credential: &Credential,
        request: &ChatRequest,
        model_id: &str,
        model_key: &str,
        memory_profile: &str,
        total_window: &str,
        work_mode: bool,
        effort: &str,
        device_id: &str,
        web_id: Option<&str>,
        conversation_id: Option<&str>,
        _parent_key: &str,
        on_delta: DeltaSink<'_>,
    ) -> Result<Completion, UpstreamError> {
        let started = Instant::now();
        let has_tools =
            !request.tools.is_empty() && !matches!(request.tool_choice, ToolChoice::None);
        let prompt = if conversation_id.is_some() {
            render_latest_turn(request)
        } else {
            render_full_prompt(request, has_tools)
        };
        if prompt.trim().is_empty() {
            return Err(UpstreamError::new(
                UpstreamKind::BadRequest,
                400,
                "发往豆包工作的消息内容不能为空",
            ));
        }

        let body = build_chat_body(&BuildChatOptions {
            prompt_text: &prompt,
            model_key,
            reasoning_effort: effort,
            memory_profile,
            total_window,
            device_id,
            conversation_id,
            work_mode,
        });
        let url = build_chat_url(&self.chat_url, device_id, web_id);

        let resp = crate::outbound::http_client()
            .post(&url)
            .timeout(self.max_turn)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::ACCEPT, "*/*")
            .header("agw-js-conv", "str, str")
            .header("last-event-id", "undefined")
            .header(
                "x-flow-trace",
                "04-0000000000000000000000000000000-0000000000000000-01",
            )
            .header(reqwest::header::USER_AGENT, CHAT_UA)
            .header(reqwest::header::REFERER, "https://www.doubao.com/")
            .header(reqwest::header::COOKIE, credential.access_token.trim())
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    UpstreamError::new(UpstreamKind::Timeout, 504, format!("连豆包工作超时：{e}"))
                } else {
                    UpstreamError::new(UpstreamKind::Upstream, 502, format!("连不上豆包工作：{e}"))
                }
            })?;

        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            let text = resp.text().await.unwrap_or_default();
            return Err(map_doubao_http_error(status, &text));
        }

        on_delta(Delta::Headers(Vec::new()));
        let mut decoder = SseDecoder::default();
        let mut res = resp;
        let mut saw_chunk_delta = false;
        let mut ttft_ms: Option<u64> = None;
        let mut text_acc = String::new();
        let mut thinking_acc = String::new();
        let mut tool_calls: Vec<ToolCall> = Vec::new();
        let mut brief_fallback = String::new();
        let mut ack_conv_id = conversation_id.unwrap_or("").to_string();
        let mut dsml = has_tools.then(|| DsmlStreamFilter::new(request.tools.clone()));

        loop {
            let chunk = match tokio::time::timeout(self.idle_timeout, res.chunk()).await {
                Ok(Ok(Some(c))) => c,
                Ok(Ok(None)) => break,
                Ok(Err(e)) => {
                    return Err(UpstreamError::new(
                        UpstreamKind::Upstream,
                        502,
                        format!("豆包工作流中断：{e}"),
                    ));
                }
                Err(_) => {
                    return Err(UpstreamError::new(
                        UpstreamKind::Timeout,
                        504,
                        format!("豆包工作 {} 秒没有返回新内容", self.idle_timeout.as_secs()),
                    ));
                }
            };

            for ev in decoder.push(&chunk) {
                for piece in parse_sse_event(&ev.event, &ev.data, &mut saw_chunk_delta) {
                    apply_doubao_piece(
                        piece,
                        started,
                        &mut ttft_ms,
                        &mut text_acc,
                        &mut thinking_acc,
                        &mut tool_calls,
                        &mut brief_fallback,
                        &mut ack_conv_id,
                        &mut dsml,
                        on_delta,
                    )?;
                }
            }
        }
        for ev in decoder.finish() {
            for piece in parse_sse_event(&ev.event, &ev.data, &mut saw_chunk_delta) {
                apply_doubao_piece(
                    piece,
                    started,
                    &mut ttft_ms,
                    &mut text_acc,
                    &mut thinking_acc,
                    &mut tool_calls,
                    &mut brief_fallback,
                    &mut ack_conv_id,
                    &mut dsml,
                    on_delta,
                )?;
            }
        }

        if let Some(mut filter) = dsml.take() {
            let (tail, calls) = filter.finish();
            if !tail.is_empty() {
                if ttft_ms.is_none() {
                    ttft_ms = Some(started.elapsed().as_millis() as u64);
                }
                text_acc.push_str(&tail);
                on_delta(Delta::Text(tail));
            }
            for c in calls {
                let idx = tool_calls.len();
                tool_calls.push(c.clone());
                on_delta(Delta::ToolStart {
                    block_index: idx,
                    id: c.id,
                    name: c.name,
                });
                on_delta(Delta::ToolArguments {
                    block_index: idx,
                    fragment: c.arguments,
                });
            }
        }

        if text_acc.is_empty() && tool_calls.is_empty() && !brief_fallback.is_empty() {
            if ttft_ms.is_none() {
                ttft_ms = Some(started.elapsed().as_millis() as u64);
            }
            text_acc.push_str(&brief_fallback);
            on_delta(Delta::Text(brief_fallback));
        }

        if text_acc.is_empty() && thinking_acc.is_empty() && tool_calls.is_empty() {
            return Err(UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                "豆包工作返回了空响应（可能是 Cookie 需要刷新或触发风控）",
            ));
        }

        if !ack_conv_id.is_empty() {
            let mut next_msgs = request.messages.clone();
            let mut reply = Message::text(Role::Assistant, &text_acc);
            reply.tool_calls = tool_calls.clone();
            next_msgs.push(reply);
            let child_key = history_fingerprint(&next_msgs, false, &request.tools);
            self.remember_conv(child_key, ack_conv_id, &credential.label);
        }

        let finish_reason = if tool_calls.is_empty() {
            FinishReason::Stop
        } else {
            FinishReason::ToolCalls
        };
        let input_toks = estimate_tokens(&prompt);
        let reasoning_toks = estimate_tokens(&thinking_acc);
        let output_toks = estimate_tokens(&text_acc) + reasoning_toks;

        Ok(Completion {
            text: text_acc,
            thinking: thinking_acc,
            tool_calls,
            finish_reason,
            usage: Usage {
                input_tokens: input_toks,
                output_tokens: output_toks,
                reasoning_tokens: reasoning_toks,
                input_basis: InputBasis::Unspecified,
                ..Usage::default()
            },
            usage_measured: false,
            routed_model: Some(model_id.to_string()),
            ttft_ms,
            turn_ms: started.elapsed().as_millis() as u64,
            raw_response: None,
            thinking_signature: None,
            redacted_thinking: None,
        })
    }
}

impl Upstream for DoubaoUpstream {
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
fn apply_doubao_piece(
    piece: DoubaoSsePiece,
    started: Instant,
    ttft_ms: &mut Option<u64>,
    text_acc: &mut String,
    thinking_acc: &mut String,
    tool_calls: &mut Vec<ToolCall>,
    brief_fallback: &mut String,
    ack_conv_id: &mut String,
    dsml: &mut Option<DsmlStreamFilter>,
    on_delta: DeltaSink<'_>,
) -> Result<(), UpstreamError> {
    match piece {
        DoubaoSsePiece::Text(t) => {
            if let Some(ref mut filter) = dsml {
                let (visible, calls) = filter.push(&t);
                if !visible.is_empty() {
                    if ttft_ms.is_none() {
                        *ttft_ms = Some(started.elapsed().as_millis() as u64);
                    }
                    text_acc.push_str(&visible);
                    on_delta(Delta::Text(visible));
                }
                for c in calls {
                    if ttft_ms.is_none() {
                        *ttft_ms = Some(started.elapsed().as_millis() as u64);
                    }
                    let idx = tool_calls.len();
                    tool_calls.push(c.clone());
                    on_delta(Delta::ToolStart {
                        block_index: idx,
                        id: c.id,
                        name: c.name,
                    });
                    on_delta(Delta::ToolArguments {
                        block_index: idx,
                        fragment: c.arguments,
                    });
                }
            } else {
                if ttft_ms.is_none() {
                    *ttft_ms = Some(started.elapsed().as_millis() as u64);
                }
                text_acc.push_str(&t);
                on_delta(Delta::Text(t));
            }
        }
        DoubaoSsePiece::Reasoning(r) => {
            if ttft_ms.is_none() {
                *ttft_ms = Some(started.elapsed().as_millis() as u64);
            }
            thinking_acc.push_str(&r);
            on_delta(Delta::Thinking(r));
        }
        DoubaoSsePiece::Conversation {
            conversation_id, ..
        } => {
            if !conversation_id.is_empty() {
                *ack_conv_id = conversation_id;
            }
        }
        DoubaoSsePiece::Finish { brief, .. } => {
            if !brief.is_empty() && brief_fallback.is_empty() {
                *brief_fallback = brief;
            }
        }
        DoubaoSsePiece::Error { code, message } => {
            let lower = message.to_ascii_lowercase();
            let kind = if code == 401
                || code == 403
                || lower.contains("login")
                || message.contains("登录")
                || message.contains("未授权")
            {
                UpstreamKind::Auth
            } else if code == 429 || message.contains("频繁") || message.contains("限流") {
                UpstreamKind::RateLimit
            } else if message.contains("额度") || lower.contains("quota") {
                UpstreamKind::Quota
            } else {
                UpstreamKind::Upstream
            };
            let status = match kind {
                UpstreamKind::Auth => 401,
                UpstreamKind::Quota => 402,
                UpstreamKind::RateLimit => 429,
                _ => 502,
            };
            return Err(UpstreamError::new(
                kind,
                status,
                format!("豆包工作（{code}）：{message}"),
            ));
        }
    }
    Ok(())
}

fn map_doubao_http_error(status: u16, body: &str) -> UpstreamError {
    let snippet: String = body.trim().chars().take(240).collect();
    let kind = match status {
        401 | 403 => UpstreamKind::Auth,
        402 => UpstreamKind::Quota,
        429 => UpstreamKind::RateLimit,
        400 => UpstreamKind::BadRequest,
        _ => UpstreamKind::Upstream,
    };
    let msg = if snippet.is_empty() {
        format!("豆包工作返回 HTTP {status}")
    } else {
        format!("豆包工作 HTTP {status}：{snippet}")
    };
    UpstreamError::new(kind, status, msg)
}

fn render_latest_turn(request: &ChatRequest) -> String {
    if request.messages.is_empty() {
        return String::new();
    }
    let start = request
        .messages
        .iter()
        .rposition(|m| m.role == Role::Assistant)
        .map_or(request.messages.len().saturating_sub(1), |idx| idx + 1);
    let mut parts = Vec::new();
    for m in &request.messages[start..] {
        match m.role {
            Role::Tool => {
                for r in &m.tool_results {
                    parts.push(format!(
                        "[工具执行结果 {} (id={})]:\n{}",
                        r.tool_name, r.tool_call_id, r.text
                    ));
                }
                if m.tool_results.is_empty() && !m.text.trim().is_empty() {
                    parts.push(format!("[工具执行结果]:\n{}", m.text));
                }
            }
            Role::System => {
                if !m.text.trim().is_empty() {
                    parts.push(format!("系统提示：{}", m.text.trim()));
                }
            }
            _ => {
                if !m.text.trim().is_empty() {
                    parts.push(m.text.clone());
                }
            }
        }
    }
    parts.join("\n\n")
}

fn render_full_prompt(request: &ChatRequest, with_tools: bool) -> String {
    let mut parts = Vec::new();
    if with_tools {
        let defs = serde_json::to_string_pretty(
            &request
                .tools
                .iter()
                .map(|t| {
                    serde_json::json!({
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.parameters,
                    })
                })
                .collect::<Vec<_>>(),
        )
        .unwrap_or_default();
        let choice_rule = match &request.tool_choice {
            ToolChoice::Required => {
                "本轮必须调用至少一个工具，直接输出 <tool_calls> 块，不要编造执行结果。".to_string()
            }
            ToolChoice::Tool(name) => {
                format!("本轮必须调用工具 `{name}`，直接输出 <tool_calls> 块。")
            }
            _ => "需要调用工具时，请严格按下方 XML 格式输出 <tool_calls> 块；不需要调用工具时正常回答。".to_string(),
        };
        parts.push(format!(
            "系统工具协议：\n你可以使用以下客户端工具。调用工具时请输出：\n<tool_calls>\n<invoke name=\"工具名\">\n<parameter name=\"参数名\">参数值</parameter>\n</invoke>\n</tool_calls>\n{choice_rule}\n\n可用工具定义：\n{defs}"
        ));
    }

    for m in &request.messages {
        match m.role {
            Role::System => {
                if !m.text.trim().is_empty() {
                    parts.push(format!("系统指令：{}", m.text.trim()));
                }
            }
            Role::User => {
                if !m.text.trim().is_empty() {
                    parts.push(format!("用户：{}", m.text));
                }
            }
            Role::Assistant => {
                let mut seg = m.text.clone();
                if !m.tool_calls.is_empty() {
                    seg.push_str("\n<tool_calls>");
                    for c in &m.tool_calls {
                        seg.push_str(&format!("\n<invoke name=\"{}\">", c.name));
                        if let Ok(serde_json::Value::Object(map)) =
                            serde_json::from_str::<serde_json::Value>(&c.arguments)
                        {
                            for (k, v) in map {
                                let rendered = match v {
                                    serde_json::Value::String(s) => s,
                                    other => other.to_string(),
                                };
                                seg.push_str(&format!(
                                    "\n<parameter name=\"{k}\">{rendered}</parameter>"
                                ));
                            }
                        }
                        seg.push_str("\n</invoke>");
                    }
                    seg.push_str("\n</tool_calls>");
                }
                if !seg.trim().is_empty() {
                    parts.push(format!("助手：{seg}"));
                }
            }
            Role::Tool => {
                for r in &m.tool_results {
                    parts.push(format!(
                        "[工具执行结果 {} (id={})]:\n{}",
                        r.tool_name, r.tool_call_id, r.text
                    ));
                }
            }
        }
    }
    parts.join("\n\n")
}

fn history_fingerprint(
    messages: &[Message],
    drop_last: bool,
    tools: &[crate::normalized::ToolDef],
) -> String {
    let end = if drop_last && !messages.is_empty() {
        messages
            .iter()
            .rposition(|m| m.role == Role::Assistant)
            .map_or(0, |idx| idx + 1)
    } else {
        messages.len()
    };
    if end == 0 {
        return String::new();
    }
    let mut hasher = Sha256::new();
    for t in tools {
        hasher.update(t.name.as_bytes());
        hasher.update(b"\x1f");
    }
    for m in &messages[..end] {
        hasher.update([m.role as u8, 0x1f]);
        hasher.update(m.text.trim().as_bytes());
        for c in &m.tool_calls {
            hasher.update(b"\x1f");
            hasher.update(c.name.as_bytes());
            hasher.update(c.arguments.as_bytes());
        }
        for r in &m.tool_results {
            hasher.update(b"\x1f");
            hasher.update(r.tool_call_id.as_bytes());
            hasher.update(r.text.as_bytes());
        }
        hasher.update(b"\x1e");
    }
    format!("{:x}", hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::normalized::ToolDef;
    use nexus_store::{Db, MemorySecrets};

    #[tokio::test]
    async fn streams_doubao_sse_and_extracts_tool_calls() {
        let app = axum::Router::new().route(
            "/chat/completion",
            axum::routing::post(|| async move {
                let sse = concat!(
                    "event: SSE_ACK\n",
                    "data: {\"ack_client_meta\":{\"conversation_id\":\"conv_99\",\"section_id\":\"sec_1\"}}\n\n",
                    "event: STREAM_CHUNK\n",
                    "data: {\"patch_op\":[{\"patch_value\":{\"content_block\":[{\"block_type\":10040,\"content\":{\"thinking_block\":{\"streaming_title\":\"准备查看目录\"}}}]}}]}\n\n",
                    "event: CHUNK_DELTA\n",
                    "data: {\"text\":\"好的，马上执行。\\n<tool_calls><invoke name=\\\"Bash\\\"><parameter name=\\\"command\\\">ls -la</parameter></invoke></tool_calls>\"}\n\n",
                    "event: SSE_REPLY_END\n",
                    "data: {\"end_type\":1,\"msg_finish_attr\":{\"brief\":\"\"}}\n\n"
                );
                axum::response::Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from(sse))
                    .unwrap()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets = Arc::new(MemorySecrets::new());
        let svc = Arc::new(DoubaoService::new(db, secrets));
        let acct = svc
            .import_cookie("sessionid=tok_test_123", Some("d1".into()), None)
            .unwrap();
        let upstream = DoubaoUpstream::with_chat_url(svc, format!("http://{addr}/chat/completion"));

        let req = ChatRequest {
            model: "deepseek-v4-pro".into(),
            messages: vec![Message::text(Role::User, "看看当前目录")],
            tools: vec![ToolDef {
                name: "Bash".into(),
                description: "shell".into(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": { "command": { "type": "string" } }
                }),
                grammar: false,
                namespace: None,
            }],
            ..ChatRequest::default()
        };
        let cred = Credential {
            label: acct.label,
            access_token: "sessionid=tok_test_123".into(),
            identity: crate::identity::DeviceIdentity::derived("d1"),
        };

        let mut deltas = Vec::new();
        let done = upstream
            .run(&cred, &req, &mut |d| deltas.push(d))
            .await
            .unwrap();
        assert_eq!(done.thinking, "准备查看目录");
        assert_eq!(done.text.trim(), "好的，马上执行。");
        assert_eq!(done.finish_reason, FinishReason::ToolCalls);
        assert_eq!(done.tool_calls.len(), 1);
        assert_eq!(done.tool_calls[0].name, "Bash");
        assert_eq!(done.tool_calls[0].arguments, "{\"command\":\"ls -la\"}");
    }
}
