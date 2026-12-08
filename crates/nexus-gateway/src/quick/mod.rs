//! Amazon Quick（AWS Quick）双向 WebSocket 网关出站后端。
//!
//! 完整复刻官方桌面渲染层 `quickwork-chat-bidirectional-stream` 协议：
//! - 上行发 `rawInputEvent`（`session_connect` 握手 → `user_message`），系统提示词与客户端工具规范走独立的 `custom_prompt`；
//! - 下行实时解码 AWS event-stream 帧（`thinking_delta`、`text_delta`、`turn_usage`、`message_complete`），不缓冲整段回复；
//! - 识别 `"You've reached your usage limit"` 伪 200 回复并立即转为 429 `Quota` 让通道自动切号；
//! - 严格控制单帧在 60KB 安全水位内，并支持客户端工具调用桥接。

mod ws;

use crate::dsml::DsmlStreamFilter;
use crate::error::{UpstreamError, UpstreamKind};
use crate::lane::{BoxFuture, Credential};
use crate::normalized::{
    estimate_tokens, ChatRequest, Completion, Delta, FinishReason, InputBasis, Message, Role,
    ToolCall, ToolDef, Usage,
};
use crate::upstream::{DeltaSink, Upstream};
use nexus_quick::{
    drain_aws_event_stream, effort_for_request, mode_for_model, wrap_raw_input_event, QuickService,
    QuickWsEvent, APP_VERSION, SURFACE_TYPE,
};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Instant;
use ws::Rfc6455Client;

const MAX_PROMPT_BYTES: usize = 36 * 1024;

pub struct QuickUpstream {
    accounts: Arc<QuickService>,
    ws_override: Option<String>,
}

impl QuickUpstream {
    pub fn new(accounts: Arc<QuickService>) -> Self {
        Self {
            accounts,
            ws_override: None,
        }
    }

    #[cfg(test)]
    pub fn with_ws_override(accounts: Arc<QuickService>, ws_base: String) -> Self {
        Self {
            accounts,
            ws_override: Some(ws_base),
        }
    }

    async fn run(
        &self,
        credential: &Credential,
        request: &ChatRequest,
        on_delta: DeltaSink<'_>,
    ) -> Result<Completion, UpstreamError> {
        let started = Instant::now();
        let found = self
            .accounts
            .find_by_label_or_id(&credential.label)
            .ok_or_else(|| {
                UpstreamError::new(
                    UpstreamKind::Auth,
                    401,
                    "找不到这个 Amazon Quick 账号，请重新登录或导入。",
                )
            })?;

        let (acct, sess) = self
            .accounts
            .fresh_session(found.id.as_str())
            .await
            .map_err(|e| {
                let (kind, status) = if e.code == nexus_core::ErrorCode::Unauthorized {
                    (UpstreamKind::Auth, 401)
                } else {
                    (UpstreamKind::Upstream, 502)
                };
                UpstreamError::new(kind, status, e.message)
            })?;

        let id_token = if !credential.access_token.trim().is_empty() {
            credential.access_token.as_str()
        } else {
            sess.jwt.as_str()
        };

        let resolved_req = request.resolve_remote_media().await;

        let raw_ws_base = self.ws_override.as_deref().unwrap_or(&acct.ws_host);
        let ws_base = if raw_ws_base.starts_with("ws://") || raw_ws_base.starts_with("wss://") {
            raw_ws_base.trim_end_matches('/').to_string()
        } else {
            format!("wss://{}", raw_ws_base.trim_end_matches('/'))
        };

        let working_session = uuid::Uuid::new_v4().to_string();
        let ws_url = format!(
            "{ws_base}/streaming/quickwork-chat-bidirectional-stream?surfaceType={SURFACE_TYPE}&token={}&outpostId={}&workingSessionId={working_session}&channel=prod",
            url_encode(id_token),
            url_encode(&acct.device_id),
        );

        let mut client = Rfc6455Client::connect(&ws_url).await?;

        // 1) 发送 session_connect 握手并等待 session_established / connected
        let connect_evt = wrap_raw_input_event(&json!({
            "type": "session_connect",
            "payload": {
                "actor_id": acct.actor_arn.as_deref().unwrap_or(""),
                "surfaceType": SURFACE_TYPE,
                "outpostId": acct.device_id,
                "appVersion": APP_VERSION,
            }
        }));
        client.send_binary(&connect_evt).await?;

        let mut es_buf = Vec::new();
        let ack_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(8);
        loop {
            let recv = tokio::time::timeout_at(ack_deadline, client.read_message()).await;
            let Ok(msg_res) = recv else {
                break;
            };
            let Some(raw_bytes) = msg_res? else {
                return Err(UpstreamError::new(
                    UpstreamKind::Auth,
                    401,
                    "Amazon Quick 握手阶段关闭了连接，请检查登录态是否过期。",
                ));
            };
            es_buf.extend_from_slice(&raw_bytes);
            let mut acked = false;
            for evt in drain_aws_event_stream(&mut es_buf) {
                match evt {
                    QuickWsEvent::StreamError { code, message } => {
                        let kind = if code.to_ascii_lowercase().contains("limit") {
                            UpstreamKind::Quota
                        } else {
                            UpstreamKind::Upstream
                        };
                        return Err(UpstreamError::new(
                            kind,
                            if kind == UpstreamKind::Quota {
                                429
                            } else {
                                502
                            },
                            format!("Amazon Quick 握手错误（{code}）：{message}"),
                        ));
                    }
                    QuickWsEvent::Output(v) => {
                        let t = v.get("type").and_then(Value::as_str).unwrap_or("");
                        if t == "session_established" || t == "connected" {
                            acked = true;
                        }
                    }
                }
            }
            if acked {
                break;
            }
        }

        // 2) 构造并发送 user_message（总帧严格控制在 64KB 服务端上限内）
        let thread_id = uuid::Uuid::new_v4().to_string();
        let agent_mode = mode_for_model(&resolved_req.model);
        let user_payload = build_quick_user_payload(&resolved_req, &thread_id, agent_mode);
        let msg_frame = wrap_raw_input_event(&json!({
            "type": "user_message",
            "payload": user_payload,
        }));
        client.send_binary(&msg_frame).await?;

        // 3) 流式读取 AWS event-stream 输出帧
        let mut filter = DsmlStreamFilter::new(resolved_req.tools.clone());
        let mut full_text = String::new();
        let mut full_thinking = String::new();
        let mut tool_calls: Vec<ToolCall> = Vec::new();
        let mut usage = Usage {
            input_basis: InputBasis::ExcludesCache,
            ..Usage::default()
        };
        let mut usage_measured = false;
        let mut ttft_ms: Option<u64> = None;
        let mut finished = false;
        let mut aborted_reason: Option<String> = None;

        while !finished {
            let recv =
                tokio::time::timeout(std::time::Duration::from_secs(180), client.read_message())
                    .await
                    .map_err(|_| {
                        UpstreamError::new(
                            UpstreamKind::Timeout,
                            504,
                            "Amazon Quick 超过 180 秒无响应，已中止本轮。",
                        )
                    })?;

            let Some(raw_bytes) = recv? else {
                break;
            };
            es_buf.extend_from_slice(&raw_bytes);

            for evt in drain_aws_event_stream(&mut es_buf) {
                match evt {
                    QuickWsEvent::StreamError { code, message } => {
                        let is_quota = code.to_ascii_lowercase().contains("limit")
                            || message.to_ascii_lowercase().contains("usage limit");
                        return Err(UpstreamError::new(
                            if is_quota {
                                UpstreamKind::Quota
                            } else {
                                UpstreamKind::Upstream
                            },
                            if is_quota { 429 } else { 502 },
                            format!("Amazon Quick 流错误：{message}"),
                        ));
                    }
                    QuickWsEvent::Output(v) => {
                        let ev_type = v.get("type").and_then(Value::as_str).unwrap_or("");
                        let p = v.get("payload").unwrap_or(&Value::Null);
                        match ev_type {
                            "thinking_delta" => {
                                if let Some(d) = p
                                    .get("delta")
                                    .or_else(|| p.get("thinking"))
                                    .or_else(|| p.get("text"))
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                                {
                                    if ttft_ms.is_none() {
                                        ttft_ms = Some(started.elapsed().as_millis() as u64);
                                    }
                                    full_thinking.push_str(d);
                                    on_delta(Delta::Thinking(d.to_string()));
                                }
                            }
                            "text_delta" => {
                                if let Some(d) = p
                                    .get("delta")
                                    .or_else(|| p.get("text"))
                                    .or_else(|| p.get("content"))
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                                {
                                    if resolved_req.tools.is_empty() {
                                        if ttft_ms.is_none() {
                                            ttft_ms = Some(started.elapsed().as_millis() as u64);
                                        }
                                        full_text.push_str(d);
                                        on_delta(Delta::Text(d.to_string()));
                                    } else {
                                        let (vis, calls) = filter.push(d);
                                        if !vis.is_empty() {
                                            if ttft_ms.is_none() {
                                                ttft_ms =
                                                    Some(started.elapsed().as_millis() as u64);
                                            }
                                            full_text.push_str(&vis);
                                            on_delta(Delta::Text(vis));
                                        }
                                        for call in calls {
                                            let block_index = tool_calls.len();
                                            if ttft_ms.is_none() {
                                                ttft_ms =
                                                    Some(started.elapsed().as_millis() as u64);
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
                            }
                            "turn_usage" => {
                                if let Some(inp) = p
                                    .get("input_tokens")
                                    .or_else(|| p.get("prompt_tokens"))
                                    .and_then(Value::as_u64)
                                {
                                    usage.input_tokens = inp as u32;
                                    usage_measured = true;
                                }
                                if let Some(out) = p
                                    .get("output_tokens")
                                    .or_else(|| p.get("completion_tokens"))
                                    .and_then(Value::as_u64)
                                {
                                    usage.output_tokens = out as u32;
                                    usage_measured = true;
                                }
                                if let Some(cr) =
                                    p.get("cache_read_input_tokens").and_then(Value::as_u64)
                                {
                                    usage.cache_read_tokens = cr as u32;
                                }
                            }
                            "message_complete" => {
                                if p.get("continuation_expected").and_then(Value::as_bool)
                                    != Some(true)
                                {
                                    finished = true;
                                    break;
                                }
                            }
                            "stream_ended" => {
                                finished = true;
                                break;
                            }
                            "turn_aborted" => {
                                let msg = p
                                    .get("message")
                                    .or_else(|| p.get("reason"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("Amazon Quick 中止了本轮生成")
                                    .to_string();
                                aborted_reason = Some(msg);
                                finished = true;
                                break;
                            }
                            "error" | "guardrail_blocked" | "stream_truncated" => {
                                let msg = p
                                    .get("message")
                                    .or_else(|| p.get("error"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("Amazon Quick 生成异常中止");
                                let is_quota = p
                                    .get("error_type")
                                    .or_else(|| p.get("code"))
                                    .and_then(Value::as_str)
                                    .is_some_and(|s| s == "usage_limit")
                                    || msg.to_ascii_lowercase().contains("usage limit");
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
                            _ => {}
                        }
                    }
                }
            }
        }

        client.send_close().await;

        if let Some(msg) = aborted_reason {
            return Err(UpstreamError::new(UpstreamKind::Upstream, 502, msg));
        }
        if !finished {
            return Err(UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                "Amazon Quick 连接在回复完成前中断",
            ));
        }

        if !resolved_req.tools.is_empty() {
            let (tail_vis, tail_calls) = filter.finish();
            if !tail_vis.is_empty() {
                full_text.push_str(&tail_vis);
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

        // 识别 Quick 服务端用尽窗口时的伪 200 提示语，转为 429 触发通道自动切号
        let trimmed_reply = full_text.trim();
        if tool_calls.is_empty()
            && trimmed_reply.starts_with("You've reached your usage limit")
            && trimmed_reply.len() < 320
        {
            return Err(UpstreamError::new(
                UpstreamKind::Quota,
                429,
                format!("Amazon Quick 当前账号额度已用尽：{trimmed_reply}"),
            ));
        }

        if !usage_measured {
            let prompt_est: u32 = resolved_req
                .messages
                .iter()
                .map(|m| estimate_tokens(&m.text))
                .sum();
            usage.input_tokens = prompt_est.max(1);
            usage.output_tokens = estimate_tokens(&full_text)
                .saturating_add(estimate_tokens(&full_thinking))
                .max(1);
        }

        let finish_reason = if !tool_calls.is_empty() {
            FinishReason::ToolCalls
        } else {
            FinishReason::Stop
        };

        Ok(Completion {
            text: full_text,
            thinking: full_thinking,
            tool_calls,
            finish_reason,
            usage,
            usage_measured,
            routed_model: Some(format!("quick/{agent_mode}")),
            ttft_ms,
            turn_ms: started.elapsed().as_millis() as u64,
            raw_response: None,
            thinking_signature: None,
            redacted_thinking: None,
        })
    }
}

impl Upstream for QuickUpstream {
    fn stream<'a>(
        &'a self,
        credential: &'a Credential,
        request: &'a ChatRequest,
        on_delta: DeltaSink<'a>,
    ) -> BoxFuture<'a, Result<Completion, UpstreamError>> {
        Box::pin(self.run(credential, request, on_delta))
    }
}

fn build_quick_user_payload(req: &ChatRequest, thread_id: &str, agent_mode: &str) -> Value {
    let mut custom_sections = Vec::new();
    if !req.tools.is_empty() {
        custom_sections.push(build_quick_tool_instructions(&req.tools));
    }
    let system_text: String = req
        .messages
        .iter()
        .filter(|m| m.role == Role::System && !m.text.trim().is_empty())
        .map(|m| m.text.trim())
        .collect::<Vec<_>>()
        .join("\n\n");
    if !system_text.is_empty() {
        custom_sections.push(cap_utf8_bytes(&system_text, 18 * 1024));
    }
    let custom_prompt = custom_sections.join("\n\n");

    let mut attachments = Vec::new();
    let mut attach_bytes = 0usize;
    let mut seq = 0usize;
    for m in &req.messages {
        for img in &m.images {
            if img.as_remote_url().is_none()
                && !img.is_pdf()
                && attach_bytes + img.data.len() <= 20 * 1024
            {
                seq += 1;
                let mime = img.effective_image_mime();
                let ext = mime.split('/').nth(1).unwrap_or("png");
                attachments.push(json!({
                    "type": "image",
                    "name": format!("image-{seq}.{ext}"),
                    "size": (img.data.len() * 3) / 4,
                    "mimeType": mime,
                    "data": img.data,
                }));
                attach_bytes += img.data.len();
            }
        }
    }

    let non_system: Vec<&Message> = req
        .messages
        .iter()
        .filter(|m| m.role != Role::System)
        .collect();
    let text_budget = MAX_PROMPT_BYTES
        .saturating_sub(custom_prompt.len())
        .saturating_sub(attach_bytes)
        .max(4096);
    let rendered_text = render_quick_messages(&non_system, text_budget);

    let mut payload = json!({
        "thread_id": thread_id,
        "text": rendered_text,
        "agent_mode": agent_mode,
    });
    if !custom_prompt.is_empty() {
        payload["system_prompt"] =
            json!("Follow the application instructions supplied for this turn.");
        payload["custom_prompt"] = json!(custom_prompt);
    }
    if let Some(eff) = effort_for_request(req.requested_reasoning_effort()) {
        payload["thinking_effort"] = json!(eff);
    }
    if !attachments.is_empty() {
        payload["attachments"] = Value::Array(attachments);
    }
    payload
}

fn build_quick_tool_instructions(tools: &[ToolDef]) -> String {
    let mut out = String::from(
        "Client tools run in the caller's environment. Whenever you need to call one or more client tools, output an XML block in the exact shape:\n<tool_call>{\"name\":\"TOOL_NAME\",\"arguments\":{...}}</tool_call>\nDo not execute client tools using built-in server tools.\nDeclared client tools:\n",
    );
    for t in tools {
        let params = serde_json::to_string(&t.parameters).unwrap_or_else(|_| "{}".into());
        let slim_params = cap_utf8_bytes(&params, 2048);
        out.push_str(&format!(
            "- {}: {}\n  parameters: {}\n",
            t.name, t.description, slim_params
        ));
        if out.len() > 16 * 1024 {
            break;
        }
    }
    out
}

fn render_quick_messages(messages: &[&Message], budget_bytes: usize) -> String {
    if messages.len() == 1 {
        return cap_utf8_bytes(&msg_body(messages[0]), budget_bytes);
    }
    let mut blocks = Vec::with_capacity(messages.len());
    for m in messages {
        let role_tag = match m.role {
            Role::System => "[system]",
            Role::User => "[user]",
            Role::Assistant => "[assistant]",
            Role::Tool => "[tool_result]",
        };
        let mut b = msg_body(m);
        for tc in &m.tool_calls {
            let args_val = serde_json::from_str::<Value>(&tc.arguments)
                .unwrap_or_else(|_| json!({ "_raw": tc.arguments }));
            let call_json = json!({
                "name": tc.name,
                "arguments": args_val,
            });
            b.push_str(&format!("\n<tool_call>{call_json}</tool_call>"));
        }
        if !b.trim().is_empty() {
            blocks.push(format!("{role_tag}\n{}", b.trim()));
        }
    }
    let joined = blocks.join("\n\n");
    cap_utf8_bytes(&joined, budget_bytes)
}

fn msg_body(m: &Message) -> String {
    if m.role == Role::Tool && !m.tool_results.is_empty() {
        let mut parts = Vec::with_capacity(m.tool_results.len());
        for tr in &m.tool_results {
            if tr.tool_name.is_empty() {
                parts.push(tr.text.clone());
            } else {
                parts.push(format!("[{}]\n{}", tr.tool_name, tr.text));
            }
        }
        if !m.text.trim().is_empty() {
            parts.push(m.text.clone());
        }
        parts.join("\n")
    } else {
        m.text.clone()
    }
}

fn cap_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let head_target = max_bytes / 2;
    let tail_target = max_bytes.saturating_sub(head_target + 32);
    let mut head_end = head_target.min(s.len());
    while head_end > 0 && !s.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = s.len().saturating_sub(tail_target);
    while tail_start < s.len() && !s.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    format!("{}…[truncated]…{}", &s[..head_end], &s[tail_start..])
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use nexus_quick::{encode_aws_event_stream_frame, QuickStoredSession};
    use nexus_store::{Db, MemorySecrets};
    use ring::digest;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn ws_accept_key(client_key: &str) -> String {
        let mut combined = client_key.trim().to_string();
        combined.push_str("258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
        let sha = digest::digest(&digest::SHA1_FOR_LEGACY_USE_ONLY, combined.as_bytes());
        base64::engine::general_purpose::STANDARD.encode(sha.as_ref())
    }

    fn wrap_ws_server_binary(payload: &[u8]) -> Vec<u8> {
        let mut f = Vec::with_capacity(10 + payload.len());
        f.push(0x82); // FIN + Binary
        if payload.len() < 126 {
            f.push(payload.len() as u8);
        } else {
            f.push(126);
            f.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        }
        f.extend_from_slice(payload);
        f
    }

    async fn read_one_masked_frame(stream: &mut tokio::net::TcpStream) -> Vec<u8> {
        let mut h = [0u8; 2];
        stream.read_exact(&mut h).await.unwrap();
        let len_code = (h[1] & 0x7f) as usize;
        let len = if len_code < 126 {
            len_code
        } else if len_code == 126 {
            let mut ext = [0u8; 2];
            stream.read_exact(&mut ext).await.unwrap();
            u16::from_be_bytes(ext) as usize
        } else {
            let mut ext = [0u8; 8];
            stream.read_exact(&mut ext).await.unwrap();
            u64::from_be_bytes(ext) as usize
        };
        let mut mask = [0u8; 4];
        stream.read_exact(&mut mask).await.unwrap();
        let mut data = vec![0u8; len];
        stream.read_exact(&mut data).await.unwrap();
        for (i, b) in data.iter_mut().enumerate() {
            *b ^= mask[i & 3];
        }
        data
    }

    #[tokio::test]
    async fn quick_upstream_handshakes_streams_eventstream_and_parses_tools() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req_buf = vec![0u8; 4096];
            let n = sock.read(&mut req_buf).await.unwrap();
            let req_text = String::from_utf8_lossy(&req_buf[..n]);
            let key = req_text
                .lines()
                .find_map(|l| l.strip_prefix("Sec-WebSocket-Key:"))
                .unwrap()
                .trim();
            let accept = ws_accept_key(key);
            let resp = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            sock.write_all(resp.as_bytes()).await.unwrap();

            // 读 session_connect
            let f1 = read_one_masked_frame(&mut sock).await;
            let v1: Value = serde_json::from_slice(&f1).unwrap();
            assert_eq!(v1["eventType"], "rawInputEvent");

            // 回 session_established
            let ack = encode_aws_event_stream_frame(&json!({ "type": "session_established" }));
            sock.write_all(&wrap_ws_server_binary(&ack)).await.unwrap();

            // 读 user_message
            let f2 = read_one_masked_frame(&mut sock).await;
            let outer2: Value = serde_json::from_slice(&f2).unwrap();
            let inner2_bytes = base64::engine::general_purpose::STANDARD
                .decode(outer2["payload"]["payload"].as_str().unwrap())
                .unwrap();
            let inner2: Value = serde_json::from_slice(&inner2_bytes).unwrap();
            assert_eq!(inner2["type"], "user_message");
            assert_eq!(inner2["payload"]["agent_mode"], "smart");

            for ev in [
                json!({ "type": "thinking_delta", "payload": { "delta": "分析任务" } }),
                json!({ "type": "text_delta", "payload": { "delta": "准备执行\n<tool_call>{\"name\":\"Bash\",\"arguments\":{\"command\":\"ls\"}}</tool_call>" } }),
                json!({ "type": "turn_usage", "payload": { "input_tokens": 42, "output_tokens": 18 } }),
                json!({ "type": "message_complete", "payload": { "continuation_expected": false } }),
            ] {
                let es = encode_aws_event_stream_frame(&ev);
                sock.write_all(&wrap_ws_server_binary(&es)).await.unwrap();
            }
        });

        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets = Arc::new(MemorySecrets::new());
        let svc = Arc::new(QuickService::new(db, secrets));
        let acct = svc
            .save_stored_session(
                QuickStoredSession {
                    jwt: "valid_jwt".into(),
                    email: "quick@example.com".into(),
                    tenant_url: format!("http://{addr}"),
                    ws_host: format!("ws://{addr}"),
                    usable_until: time::OffsetDateTime::now_utc().unix_timestamp() + 3600,
                    ..QuickStoredSession::default()
                },
                None,
                None,
            )
            .unwrap();

        let upstream = QuickUpstream::with_ws_override(svc, format!("ws://{addr}"));
        let req = ChatRequest {
            model: "quick/smart".into(),
            messages: vec![Message::text(Role::User, "list files")],
            tools: vec![ToolDef {
                name: "Bash".into(),
                description: "run cmd".into(),
                parameters: json!({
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
            access_token: "valid_jwt".into(),
            identity: crate::identity::DeviceIdentity::derived("quick"),
        };
        let mut deltas = Vec::new();
        let done = upstream
            .run(&cred, &req, &mut |d| deltas.push(d))
            .await
            .unwrap();
        assert_eq!(done.thinking, "分析任务");
        assert_eq!(done.text.trim(), "准备执行");
        assert_eq!(done.finish_reason, FinishReason::ToolCalls);
        assert_eq!(done.tool_calls.len(), 1);
        assert_eq!(done.tool_calls[0].name, "Bash");
        assert_eq!(done.usage.input_tokens, 42);
        assert_eq!(done.usage.output_tokens, 18);
    }
}
