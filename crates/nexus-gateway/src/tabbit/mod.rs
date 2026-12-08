//! Tabbit 浏览器网关出站后端。
//!
//! 走 Tabbit 官方三步对话协议：
//! 1. `POST /api/v3/chat/rooms` 创建房间（并按网关会话键缓存复用房间与 `parent_message_id`，后续轮仅发增量以避开单轮 18,000 字上限）；
//! 2. `POST /api/v3/chat/rooms/{room}/runs` 提交本轮消息与 `selected_model`；
//! 3. `POST /api/v3/chat/rooms/{room}/join` 监听 SSE 流（提取 `thinking` 与 `assistant_message_delta`），并经 `DsmlStreamFilter` 桥接客户端工具调用。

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
use nexus_tabbit::{build_tabbit_headers, strip_route_prefix, TabbitService, DEVICE_HASH};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

const MAX_TURN_CHARS: usize = 17_500;

#[derive(Clone)]
struct CachedRoom {
    room_id: String,
    parent_message_id: Option<String>,
    prev_req_len: usize,
    prev_req_hash: u64,
    sent_messages: usize,
}

fn hash_messages_prefix(msgs: &[Message]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for m in msgs {
        (m.role as u8).hash(&mut h);
        m.text.hash(&mut h);
        for tc in &m.tool_calls {
            tc.id.hash(&mut h);
            tc.name.hash(&mut h);
        }
        for tr in &m.tool_results {
            tr.tool_call_id.hash(&mut h);
            tr.text.hash(&mut h);
        }
    }
    h.finish()
}

pub struct TabbitUpstream {
    accounts: Arc<TabbitService>,
    rooms: Mutex<HashMap<String, CachedRoom>>,
    endpoint_override: Option<String>,
}

impl TabbitUpstream {
    pub fn new(accounts: Arc<TabbitService>) -> Self {
        Self {
            accounts,
            rooms: Mutex::new(HashMap::new()),
            endpoint_override: None,
        }
    }

    #[cfg(test)]
    pub fn with_endpoint(accounts: Arc<TabbitService>, endpoint: String) -> Self {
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
                    "找不到这个 Tabbit 账号，请重新导入。",
                )
            })?;

        let cookie = if !credential.access_token.trim().is_empty()
            && credential.access_token.contains("token=")
        {
            credential.access_token.clone()
        } else {
            self.accounts
                .cookie_for(acct.id.as_str())
                .map_err(|e| UpstreamError::new(UpstreamKind::Auth, 401, e.message))?
        };

        let raw_model = strip_route_prefix(&request.model);
        let selected_model = if raw_model.is_empty() {
            "Default".to_string()
        } else {
            nexus_store::key_providers::bare_model(raw_model).to_string()
        };

        let base = self
            .endpoint_override
            .as_deref()
            .unwrap_or(&acct.site)
            .trim_end_matches('/');

        let cache_key = request
            .conversation_id
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|cid| format!("{}:{cid}:{selected_model}", acct.id.as_str()));

        let reused = cache_key.as_ref().and_then(|k| {
            let map = self.rooms.lock().unwrap();
            map.get(k)
                .filter(|r| {
                    request.messages.len() > r.sent_messages
                        && r.sent_messages > 0
                        && r.prev_req_len <= request.messages.len()
                        && hash_messages_prefix(&request.messages[..r.prev_req_len])
                            == r.prev_req_hash
                })
                .cloned()
        });

        let (room_id, parent_msg_id, content) = if let Some(r) = reused {
            let delta_slice = &request.messages[r.sent_messages..];
            let prompt = format_tabbit_prompt(delta_slice, &[]);
            (r.room_id, r.parent_message_id, prompt)
        } else {
            let room = self
                .create_room(base, &acct.site, &cookie, acct.id.as_str())
                .await?;
            let prompt = format_tabbit_prompt(&request.messages, &request.tools);
            (room, None, prompt)
        };

        // 2) POST /api/v3/chat/rooms/{room}/runs
        let rid = format!("tab_{}", uuid::Uuid::new_v4());
        let run_body = json!({
            "client_run_id": rid,
            "client_message_id": rid,
            "agent_plan_mode_enabled": true,
            "input_payload": {
                "task_name": "chat",
                "content": content,
                "parent_message_id": parent_msg_id,
                "selected_model": [selected_model.clone()],
                "references": [],
                "metadatas": { "html_content": format!("<p>{}</p>", escape_html(&content)) },
                "page_info_list": [],
                "is_mobile": false,
                "agent_mode": false,
            }
        });
        let run_url = format!("{base}/api/v3/chat/rooms/{room_id}/runs");
        let mut run_req = crate::outbound::http_client().post(&run_url);
        for (k, v) in build_tabbit_headers(&cookie, &acct.site) {
            run_req = run_req.header(k, v);
        }
        let run_resp = run_req.json(&run_body).send().await.map_err(|e| {
            UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!("提交 Tabbit 对话失败：{e}"),
            )
        })?;
        self.check_tabbit_http_status(&run_resp, acct.id.as_str())
            .await?;

        // 3) POST /api/v3/chat/rooms/{room}/join (SSE)
        let join_url = format!("{base}/api/v3/chat/rooms/{room_id}/join");
        let mut join_req = crate::outbound::http_client()
            .post(&join_url)
            .header("Accept", "text/event-stream");
        for (k, v) in build_tabbit_headers(&cookie, &acct.site) {
            if !k.eq_ignore_ascii_case("accept") {
                join_req = join_req.header(k, v);
            }
        }
        let join_resp = join_req
            .json(&json!({
                "page_instance_id": uuid::Uuid::new_v4().to_string(),
                "device_id_hash": DEVICE_HASH,
                "surface": "session",
                "last_event_id": Value::Null,
            }))
            .send()
            .await
            .map_err(|e| {
                UpstreamError::new(
                    UpstreamKind::Upstream,
                    502,
                    format!("连接 Tabbit 事件流失败：{e}"),
                )
            })?;
        self.check_tabbit_http_status(&join_resp, acct.id.as_str())
            .await?;

        let mut decoder = SseDecoder::default();
        let mut filter = DsmlStreamFilter::new(request.tools.clone());
        let mut full_text = String::new();
        let mut full_thinking = String::new();
        let mut tool_calls: Vec<ToolCall> = Vec::new();
        let mut assistant_msg_id: Option<String> = None;
        let mut ttft_ms: Option<u64> = None;
        let mut completed = false;

        let mut stream = join_resp.bytes_stream();
        loop {
            let next_chunk =
                tokio::time::timeout(std::time::Duration::from_secs(120), stream.next())
                    .await
                    .map_err(|_| {
                        UpstreamError::new(
                            UpstreamKind::Timeout,
                            504,
                            "Tabbit 流超过 120 秒未返回新数据",
                        )
                    })?;
            let Some(chunk_res) = next_chunk else {
                break;
            };
            let chunk = chunk_res.map_err(|e| {
                UpstreamError::new(
                    UpstreamKind::Upstream,
                    502,
                    format!("读取 Tabbit 流失败：{e}"),
                )
            })?;
            for ev in decoder.push(&chunk) {
                let data = ev.data.trim();
                if data.is_empty() {
                    continue;
                }
                let Ok(v) = serde_json::from_str::<Value>(data) else {
                    continue;
                };
                let payload = v.get("payload").unwrap_or(&v);
                match ev.event.as_str() {
                    "assistant_message_started" | "assistant_message_finished" => {
                        if let Some(mid) = payload
                            .get("message_id")
                            .or_else(|| {
                                payload
                                    .get("chunk_payload")
                                    .and_then(|c| c.get("message_id"))
                            })
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            assistant_msg_id = Some(mid.to_string());
                        }
                    }
                    "event_message_chunk" => {
                        if payload.get("chunk_type").and_then(Value::as_str) == Some("thinking") {
                            if let Some(r) = payload
                                .get("chunk_payload")
                                .and_then(|c| c.get("reasoning_content"))
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                            {
                                if ttft_ms.is_none() {
                                    ttft_ms = Some(started.elapsed().as_millis() as u64);
                                }
                                full_thinking.push_str(r);
                                on_delta(Delta::Thinking(r.to_string()));
                            }
                        }
                    }
                    "assistant_message_delta" => {
                        if let Some(t) = payload
                            .get("chunk_payload")
                            .and_then(|c| c.get("content"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            if request.tools.is_empty() {
                                if ttft_ms.is_none() {
                                    ttft_ms = Some(started.elapsed().as_millis() as u64);
                                }
                                full_text.push_str(t);
                                on_delta(Delta::Text(t.to_string()));
                            } else {
                                let (vis, calls) = filter.push(t);
                                if !vis.is_empty() {
                                    if ttft_ms.is_none() {
                                        ttft_ms = Some(started.elapsed().as_millis() as u64);
                                    }
                                    full_text.push_str(&vis);
                                    on_delta(Delta::Text(vis));
                                }
                                for call in calls {
                                    let block_index = tool_calls.len();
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
                                    tool_calls.push(call);
                                }
                            }
                        }
                    }
                    "run_completed" => {
                        completed = true;
                        break;
                    }
                    "run_failed" => {
                        let msg = payload
                            .get("error_message")
                            .or_else(|| payload.get("message"))
                            .and_then(Value::as_str)
                            .unwrap_or("Tabbit 本轮对话生成中断");
                        return Err(UpstreamError::new(UpstreamKind::Upstream, 502, msg));
                    }
                    _ => {}
                }
            }
            if completed {
                break;
            }
        }

        if !request.tools.is_empty() {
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

        if let Some(k) = cache_key {
            let mut map = self.rooms.lock().unwrap();
            if map.len() > 128 {
                map.clear();
            }
            map.insert(
                k,
                CachedRoom {
                    room_id,
                    parent_message_id: assistant_msg_id,
                    prev_req_len: request.messages.len(),
                    prev_req_hash: hash_messages_prefix(&request.messages),
                    sent_messages: request.messages.len() + 1,
                },
            );
        }

        let finish_reason = if !tool_calls.is_empty() {
            FinishReason::ToolCalls
        } else {
            FinishReason::Stop
        };

        Ok(Completion {
            usage: Usage {
                input_tokens: estimate_tokens(&content).max(1),
                output_tokens: estimate_tokens(&full_text)
                    .saturating_add(estimate_tokens(&full_thinking))
                    .max(1),
                input_basis: InputBasis::ExcludesCache,
                ..Usage::default()
            },
            text: full_text,
            thinking: full_thinking,
            tool_calls,
            finish_reason,
            usage_measured: false,
            routed_model: Some(selected_model),
            ttft_ms,
            turn_ms: started.elapsed().as_millis() as u64,
            raw_response: None,
            thinking_signature: None,
            redacted_thinking: None,
        })
    }

    async fn create_room(
        &self,
        base: &str,
        site: &str,
        cookie: &str,
        acct_id: &str,
    ) -> Result<String, UpstreamError> {
        let url = format!("{base}/api/v3/chat/rooms");
        let mut req = crate::outbound::http_client().post(&url);
        for (k, v) in build_tabbit_headers(cookie, site) {
            req = req.header(k, v);
        }
        let resp = req
            .header("Content-Type", "application/json")
            .body("{}")
            .send()
            .await
            .map_err(|e| {
                UpstreamError::new(
                    UpstreamKind::Upstream,
                    502,
                    format!("创建 Tabbit 会话失败：{e}"),
                )
            })?;
        self.check_tabbit_http_status(&resp, acct_id).await?;
        let body: Value = resp.json().await.map_err(|e| {
            UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!("解析 Tabbit 房间 ID 失败：{e}"),
            )
        })?;
        body.get("room_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .ok_or_else(|| {
                UpstreamError::new(UpstreamKind::Upstream, 502, "Tabbit 未返回有效的 room_id。")
            })
    }

    async fn check_tabbit_http_status(
        &self,
        resp: &reqwest::Response,
        acct_id: &str,
    ) -> Result<(), UpstreamError> {
        let code = resp.status().as_u16();
        if code < 400 {
            return Ok(());
        }
        if code == 401 {
            let msg = "Tabbit 登录已失效，请重新导入 Cookie。";
            let _ = self.accounts.mark_auth_failed(acct_id, msg);
            return Err(UpstreamError::new(UpstreamKind::Auth, 401, msg));
        }
        if code == 429 {
            return Err(UpstreamError::new(
                UpstreamKind::Quota,
                429,
                "Tabbit 当前账号周期额度或请求频率已达上限。",
            ));
        }
        if code == 403 {
            return Err(UpstreamError::new(
                UpstreamKind::ModelUnsupported,
                403,
                "当前 Tabbit 套餐暂不支持该付费模型，请切换免费模型或升级会员。",
            ));
        }
        Err(UpstreamError::new(
            UpstreamKind::Upstream,
            code,
            format!("Tabbit 服务返回 HTTP {code}"),
        ))
    }
}

impl Upstream for TabbitUpstream {
    fn stream<'a>(
        &'a self,
        credential: &'a Credential,
        request: &'a ChatRequest,
        on_delta: DeltaSink<'a>,
    ) -> BoxFuture<'a, Result<Completion, UpstreamError>> {
        Box::pin(self.run(credential, request, on_delta))
    }
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn format_tabbit_prompt(messages: &[Message], tools: &[ToolDef]) -> String {
    let mut sections = Vec::new();
    if !tools.is_empty() {
        let mut tool_doc = String::from(
            "[Client Tools]\nWhen you need to invoke a client tool, emit ONLY an XML block in the exact format:\n<tool_call>{\"name\":\"TOOL_NAME\",\"arguments\":{...}}</tool_call>\nAvailable tools:\n",
        );
        for t in tools {
            let p = serde_json::to_string(&t.parameters).unwrap_or_else(|_| "{}".into());
            tool_doc.push_str(&format!(
                "- {}: {} | schema: {}\n",
                t.name, t.description, p
            ));
        }
        sections.push(tool_doc);
    }

    if messages.len() == 1 && sections.is_empty() && messages[0].role == Role::User {
        return cap_chars(&message_text(&messages[0]), MAX_TURN_CHARS);
    }

    for msg in messages {
        let tag = match msg.role {
            Role::System => "System Instructions",
            Role::User => "User",
            Role::Assistant => "Assistant",
            Role::Tool => "ToolResult",
        };
        let mut text = message_text(msg);
        for tc in &msg.tool_calls {
            text.push_str(&format!("\n[Called {}({})]", tc.name, tc.arguments));
        }
        if !text.trim().is_empty() {
            sections.push(format!("[{tag}]\n{}", text.trim()));
        }
    }

    cap_chars(&sections.join("\n\n"), MAX_TURN_CHARS)
}

fn message_text(msg: &Message) -> String {
    if msg.role == Role::Tool && !msg.tool_results.is_empty() {
        let mut parts = Vec::with_capacity(msg.tool_results.len());
        for tr in &msg.tool_results {
            if tr.tool_name.is_empty() {
                parts.push(tr.text.clone());
            } else {
                parts.push(format!("[{}]\n{}", tr.tool_name, tr.text));
            }
        }
        if !msg.text.trim().is_empty() {
            parts.push(msg.text.clone());
        }
        parts.join("\n")
    } else {
        msg.text.clone()
    }
}

fn cap_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    let keep_head = max_chars / 3;
    let keep_tail = max_chars - keep_head - 32;
    let head: String = s.chars().take(keep_head).collect();
    let tail: String = s.chars().skip(count.saturating_sub(keep_tail)).collect();
    format!("{head}\n…[中间历史已压缩]…\n{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use nexus_store::{Db, MemorySecrets};

    #[tokio::test]
    async fn tabbit_upstream_runs_room_join_sse_and_parses_tool_call() {
        let app = axum::Router::new()
            .route(
                "/api/v3/chat/rooms",
                axum::routing::post(|headers: axum::http::HeaderMap| async move {
                    assert!(headers.get("unique-uuid").is_some());
                    axum::Json(json!({ "room_id": "room_abc" }))
                }),
            )
            .route(
                "/api/v3/chat/rooms/room_abc/runs",
                axum::routing::post(|body: axum::Json<Value>| async move {
                    assert_eq!(
                        body.0["input_payload"]["selected_model"][0],
                        "DeepSeek-V4.1-Flash"
                    );
                    axum::Json(json!({ "run_id": "run_1" }))
                }),
            )
            .route(
                "/api/v3/chat/rooms/room_abc/join",
                axum::routing::post(|| async move {
                    let sse = concat!(
                        "event: assistant_message_started\ndata: {\"payload\":{\"message_id\":\"msg_1\",\"run_id\":\"run_1\"}}\n\n",
                        "event: event_message_chunk\ndata: {\"payload\":{\"chunk_type\":\"thinking\",\"chunk_payload\":{\"reasoning_content\":\"思考路径\"}}}\n\n",
                        "event: assistant_message_delta\ndata: {\"payload\":{\"chunk_type\":\"message_chunk\",\"chunk_payload\":{\"content\":\"读取文件\\n<tool_call>{\\\"name\\\":\\\"Read\\\",\\\"arguments\\\":{\\\"path\\\":\\\"README.md\\\"}}</tool_call>\"}}}\n\n",
                        "event: run_completed\ndata: {\"payload\":{\"status\":\"COMPLETED\"}}\n\n"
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
        let svc = Arc::new(TabbitService::new(db, secrets));
        let acct = svc
            .upsert_account_record(
                &format!("http://{addr}"),
                Some("u1".into()),
                Some("tester".into()),
                "token=eyJhbGciOiJub25lIn0.eyJzdWIiOiJ1MSJ9.sig; managed=tab_browser",
                "eyJhbGciOiJub25lIn0.eyJzdWIiOiJ1MSJ9.sig",
                None,
                None,
                vec!["DeepSeek-V4.1-Flash".into()],
                None,
            )
            .unwrap();

        let upstream = TabbitUpstream::with_endpoint(svc, format!("http://{addr}"));
        let req = ChatRequest {
            model: "tabbit/DeepSeek-V4.1-Flash".into(),
            messages: vec![Message::text(Role::User, "read readme")],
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
            access_token: "token=eyJhbGciOiJub25lIn0.eyJzdWIiOiJ1MSJ9.sig; managed=tab_browser"
                .into(),
            identity: crate::identity::DeviceIdentity::derived("u1"),
        };
        let mut deltas = Vec::new();
        let done = upstream
            .run(&cred, &req, &mut |d| deltas.push(d))
            .await
            .unwrap();
        assert_eq!(done.thinking, "思考路径");
        assert_eq!(done.text.trim(), "读取文件");
        assert_eq!(done.finish_reason, FinishReason::ToolCalls);
        assert_eq!(done.tool_calls.len(), 1);
        assert_eq!(done.tool_calls[0].name, "Read");
    }
}
