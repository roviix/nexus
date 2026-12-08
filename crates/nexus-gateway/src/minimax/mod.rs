//! MiniMax Code 网关出站：`POST <llm>/mavis/api/v1/llm/v1/messages`（Anthropic Messages）。
//!
//! 关键细节：
//! - 附带 `x-api-key: sk-xxx`、`User-Agent: MiniMaxAgent`、`X-Mavis-Agent-Id: main`；
//! - 强制 `accept-encoding: identity` 防止上游把整段 SSE 压成单个 gzip 块在流结束才吐出；
//! - 识别 402/403 积分或窗口耗尽错误并转为 429 `Quota` 让通道自动换号。

use crate::error::{UpstreamError, UpstreamKind};
use crate::lane::{BoxFuture, Credential};
use crate::normalized::{ChatRequest, Completion};
use crate::provider::wire::{self, Target};
use crate::upstream::{DeltaSink, Upstream};
use nexus_minimax::{
    is_quota_error, minimax_chat_headers, strip_route_prefix, MinimaxRegion, MinimaxService,
};
use nexus_store::key_providers::{ApiFormat, AuthField};
use std::sync::Arc;

pub struct MinimaxUpstream {
    accounts: Arc<MinimaxService>,
    base_url_override: Option<String>,
}

impl MinimaxUpstream {
    pub fn new(accounts: Arc<MinimaxService>) -> Self {
        Self {
            accounts,
            base_url_override: None,
        }
    }

    #[cfg(test)]
    pub fn with_base_url(accounts: Arc<MinimaxService>, base_url: String) -> Self {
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
        let acct = self.accounts.find_by_label_or_id(&credential.label);
        let region = acct.as_ref().map(|a| a.region).unwrap_or(MinimaxRegion::Cn);
        let session_id = request
            .conversation_id
            .as_deref()
            .filter(|s| uuid::Uuid::parse_str(s).is_ok())
            .map(str::to_string)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

        let wire_base = match &self.base_url_override {
            Some(ov) => format!("{}#", ov.trim_end_matches('/')),
            None => region.anthropic_wire_base(),
        };

        let target = Target {
            name: credential.label.clone(),
            base_url: wire_base,
            api_key: credential.access_token.clone(),
            format: ApiFormat::Anthropic,
            auth: AuthField::AuthToken,
            upstream_model: strip_route_prefix(&request.model).to_string(),
            extra_headers: minimax_chat_headers(&session_id),
            claude_oauth: None,
        };

        match wire::execute(&target, request, on_delta).await {
            Ok(done) => Ok(done),
            Err(mut err) => {
                if err.status == 401 {
                    self.accounts
                        .mark_auth_failed(&credential.label, "MiniMax 登录已失效，请重新授权");
                    err.kind = UpstreamKind::Auth;
                } else if is_quota_error(err.status, &err.message) {
                    err.kind = UpstreamKind::Quota;
                    err.status = 429;
                }
                Err(err)
            }
        }
    }
}

impl Upstream for MinimaxUpstream {
    fn stream<'a>(
        &'a self,
        credential: &'a Credential,
        request: &'a ChatRequest,
        on_delta: DeltaSink<'a>,
    ) -> BoxFuture<'a, Result<Completion, UpstreamError>> {
        Box::pin(self.run(credential, request, on_delta))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::DeviceIdentity;
    use crate::normalized::{Message, Role};
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::post;
    use axum::Router;
    use nexus_store::{Db, MemorySecrets};
    use serde_json::Value;
    use tokio::sync::Mutex;

    #[tokio::test]
    async fn sends_mavis_headers_and_identity_encoding() {
        #[derive(Default)]
        struct Seen {
            enc: Option<String>,
            agent_id: Option<String>,
            api_key: Option<String>,
            model: Option<String>,
        }
        let seen = Arc::new(Mutex::new(Seen::default()));
        let seen_clone = seen.clone();

        let app = Router::new()
            .route(
                "/mavis/api/v1/llm/v1/messages",
                post(
                    |State(s): State<Arc<Mutex<Seen>>>, headers: HeaderMap, body: axum::Json<Value>| async move {
                        let mut g = s.lock().await;
                        g.enc = headers
                            .get("accept-encoding")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        g.agent_id = headers
                            .get("x-mavis-agent-id")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        g.api_key = headers
                            .get("x-api-key")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        g.model = body.0.get("model").and_then(Value::as_str).map(str::to_string);

                        let sse = concat!(
                            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"model\":\"MiniMax-M3\",\"usage\":{\"input_tokens\":10}}}\n\n",
                            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"MiniMax OK\"}}\n\n",
                            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":3}}\n\n",
                            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
                        );
                        ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], sse).into_response()
                    },
                ),
            )
            .with_state(seen_clone);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets = Arc::new(MemorySecrets::new());
        let svc = Arc::new(MinimaxService::new(db, secrets));
        let upstream =
            MinimaxUpstream::with_base_url(svc, format!("http://{addr}/mavis/api/v1/llm/v1"));

        let req = ChatRequest {
            model: "minimax-code/MiniMax-M3".into(),
            messages: vec![Message::text(Role::User, "hello")],
            ..ChatRequest::default()
        };
        let cred = Credential {
            label: "MiniMax 国内站 · test".into(),
            access_token: "eyJ-test".into(),
            identity: DeviceIdentity::derived("mm"),
        };
        let done = upstream.run(&cred, &req, &mut |_| {}).await.unwrap();
        assert_eq!(done.text, "MiniMax OK");
        let g = seen.lock().await;
        assert_eq!(g.enc.as_deref(), Some("identity"));
        assert_eq!(g.agent_id.as_deref(), Some("main"));
        assert_eq!(g.api_key.as_deref(), Some("sk-xxx"));
        assert_eq!(g.model.as_deref(), Some("MiniMax-M3"));
    }

    #[tokio::test]
    async fn maps_402_insufficient_balance_to_quota_429() {
        let app = Router::new().route(
            "/mavis/api/v1/llm/v1/messages",
            post(|| async {
                (
                    StatusCode::PAYMENT_REQUIRED,
                    r#"{"error":{"message":"当前积分余额不足"}}"#,
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let db = Arc::new(Db::open_in_memory().unwrap());
        let secrets = Arc::new(MemorySecrets::new());
        let svc = Arc::new(MinimaxService::new(db, secrets));
        let upstream =
            MinimaxUpstream::with_base_url(svc, format!("http://{addr}/mavis/api/v1/llm/v1"));

        let req = ChatRequest {
            model: "MiniMax-M3".into(),
            messages: vec![Message::text(Role::User, "hi")],
            ..ChatRequest::default()
        };
        let cred = Credential {
            label: "MiniMax 国内站 · test".into(),
            access_token: "eyJ-test".into(),
            identity: DeviceIdentity::derived("mm"),
        };
        let err = upstream.run(&cred, &req, &mut |_| {}).await.unwrap_err();
        assert_eq!(err.kind, UpstreamKind::Quota);
        assert_eq!(err.status, 429);
    }
}
