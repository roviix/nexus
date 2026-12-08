//! Kimi Work 网关出站：`POST https://agent-gw.kimi.com/coding/v1/chat/completions`。
//!
//! 负责：
//! - 拆分 `<model>-fast` 后缀并附加 `X-Kimi-Model-Speed: fast`；
//! - 对 `tools[].function.parameters` 执行 Moonshot Flavored JSON Schema 清洗；
//! - 把代表会员额度用完的 HTTP 403 改判为 429 `Quota` 让通道自动换号。

use crate::error::{UpstreamError, UpstreamKind};
use crate::lane::{BoxFuture, Credential};
use crate::normalized::{ChatRequest, Completion};
use crate::provider::wire::{self, Target};
use crate::upstream::{DeltaSink, Upstream};
use nexus_kimi_work::{
    is_spent_quota_403, resolve_model_and_speed, sanitize_moonshot_tool_schema, work_headers,
    KimiWorkService, WORK_BASE_URL,
};
use nexus_store::key_providers::{ApiFormat, AuthField};
use serde_json::Value;
use std::sync::Arc;

pub struct KimiWorkUpstream {
    accounts: Arc<KimiWorkService>,
    base_url_override: Option<String>,
}

impl KimiWorkUpstream {
    pub fn new(accounts: Arc<KimiWorkService>) -> Self {
        Self {
            accounts,
            base_url_override: None,
        }
    }

    #[cfg(test)]
    pub fn with_base_url(accounts: Arc<KimiWorkService>, base_url: String) -> Self {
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
        let device_id = acct.as_ref().and_then(|a| a.device_id.as_deref());
        let (upstream_model, mut speed_fast) = resolve_model_and_speed(&request.model);

        if !speed_fast {
            if let Some(raw) = &request.raw_inbound {
                if let Some(tier) = raw.body.get("service_tier").and_then(Value::as_str) {
                    if matches!(
                        tier.trim().to_ascii_lowercase().as_str(),
                        "fast" | "priority"
                    ) {
                        speed_fast = true;
                    }
                }
            }
        }

        let base_root = self
            .base_url_override
            .as_deref()
            .unwrap_or(WORK_BASE_URL)
            .trim_end_matches('/');

        let target = Target {
            name: credential.label.clone(),
            base_url: format!("{base_root}#"),
            api_key: credential.access_token.clone(),
            format: ApiFormat::OpenaiChat,
            auth: AuthField::AuthToken,
            upstream_model,
            extra_headers: work_headers(device_id, speed_fast),
            claude_oauth: None,
        };

        let result = wire::translate_with_body_hook(
            &target,
            request,
            |body| {
                if let Some(obj) = body.as_object_mut() {
                    obj.remove("service_tier");
                    if let Some(tools) = obj.get_mut("tools").and_then(Value::as_array_mut) {
                        for tool in tools {
                            if let Some(params) = tool.pointer_mut("/function/parameters") {
                                sanitize_moonshot_tool_schema(params);
                            }
                        }
                    }
                }
            },
            on_delta,
        )
        .await;

        match result {
            Ok(done) => Ok(done),
            Err(mut err) => {
                if err.status == 401 {
                    self.accounts.mark_auth_failed(
                        &credential.label,
                        "Kimi Work 凭证已失效，请在桌面端重新登录后导入",
                    );
                    err.kind = UpstreamKind::Auth;
                } else if err.status == 403 && is_spent_quota_403(&err.message) {
                    err.kind = UpstreamKind::Quota;
                    err.status = 429;
                }
                Err(err)
            }
        }
    }
}

impl Upstream for KimiWorkUpstream {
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
    use crate::normalized::{Message, Role, ToolDef};
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::post;
    use axum::Router;
    use nexus_store::{Db, MemorySecrets};
    use serde_json::json;
    use tokio::sync::Mutex;

    #[tokio::test]
    async fn streams_with_fast_header_and_sanitizes_tool_schema() {
        #[derive(Default)]
        struct Seen {
            speed: Option<String>,
            ua: Option<String>,
            body: Value,
        }
        let seen = Arc::new(Mutex::new(Seen::default()));
        let seen_clone = seen.clone();

        let app = Router::new()
            .route(
                "/coding/v1/chat/completions",
                post(
                    |State(s): State<Arc<Mutex<Seen>>>, headers: HeaderMap, body: axum::Json<Value>| async move {
                        let mut guard = s.lock().await;
                        guard.speed = headers
                            .get("x-kimi-model-speed")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        guard.ua = headers
                            .get("user-agent")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        guard.body = body.0;
                        let sse = concat!(
                            "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"你好 Kimi Work\"}}]}\n\n",
                            "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":4}}\n\n",
                            "data: [DONE]\n\n"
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
        let svc = Arc::new(KimiWorkService::new(db, secrets));
        let upstream = KimiWorkUpstream::with_base_url(svc, format!("http://{addr}/coding/v1"));

        let req = ChatRequest {
            model: "kimi-work/k3d1-agent-fast".into(),
            messages: vec![Message::text(Role::User, "hi")],
            tools: vec![ToolDef {
                name: "read".into(),
                description: "read file".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "fmt": {
                            "type": "string",
                            "anyOf": [{ "type": "string" }, { "type": "null" }]
                        }
                    }
                }),
                grammar: false,
                namespace: None,
            }],
            ..ChatRequest::default()
        };
        let cred = Credential {
            label: "Kimi Work · test".into(),
            access_token: "sk-work-test".into(),
            identity: DeviceIdentity::derived("kw"),
        };
        let mut deltas = Vec::new();
        let done = upstream
            .run(&cred, &req, &mut |d| deltas.push(d))
            .await
            .unwrap();
        assert_eq!(done.text, "你好 Kimi Work");
        let g = seen.lock().await;
        assert_eq!(g.speed.as_deref(), Some("fast"));
        assert!(g.ua.as_deref().unwrap_or("").starts_with("kimi-code-cli/"));
        assert_eq!(g.body["model"], "k3d1-agent");
        assert!(
            g.body["tools"][0]["function"]["parameters"]["properties"]["fmt"]
                .get("type")
                .is_none()
        );
    }

    #[tokio::test]
    async fn maps_billing_cycle_403_to_quota_429() {
        let app = Router::new().route(
            "/coding/v1/chat/completions",
            post(|| async {
                (
                    StatusCode::FORBIDDEN,
                    r#"{"error":{"message":"You've reached your usage limit for this billing cycle."}}"#,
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
        let svc = Arc::new(KimiWorkService::new(db, secrets));
        let upstream = KimiWorkUpstream::with_base_url(svc, format!("http://{addr}/coding/v1"));

        let req = ChatRequest {
            model: "k3-agent".into(),
            messages: vec![Message::text(Role::User, "hi")],
            ..ChatRequest::default()
        };
        let cred = Credential {
            label: "Kimi Work · test".into(),
            access_token: "sk-work-test".into(),
            identity: DeviceIdentity::derived("kw"),
        };
        let err = upstream.run(&cred, &req, &mut |_| {}).await.unwrap_err();
        assert_eq!(err.kind, UpstreamKind::Quota);
        assert_eq!(err.status, 429);
    }
}
