//! 阶跃星辰 StepCode 网关出站：`POST <planBase>/chat/completions`。
//!
//! 必带 `x-step-client: stepcode-desktop` 与 `User-Agent: StepCode/1.0.1` 才能解锁 StepCode
//! 活动额度及 `step-5` 系列模型；同时把套餐失效或余额不足错误归类为 429 `Quota` 自动换号。

use crate::error::{UpstreamError, UpstreamKind};
use crate::lane::{BoxFuture, Credential};
use crate::normalized::{ChatRequest, Completion};
use crate::provider::wire::{self, Target};
use crate::upstream::{DeltaSink, Upstream};
use nexus_stepcode::{
    is_step_quota_error, stepcode_chat_headers, strip_route_prefix, StepcodeBackend,
    StepcodeService,
};
use nexus_store::key_providers::{ApiFormat, AuthField};
use std::sync::Arc;

pub struct StepcodeUpstream {
    accounts: Arc<StepcodeService>,
    base_url_override: Option<String>,
}

impl StepcodeUpstream {
    pub fn new(accounts: Arc<StepcodeService>) -> Self {
        Self {
            accounts,
            base_url_override: None,
        }
    }

    #[cfg(test)]
    pub fn with_base_url(accounts: Arc<StepcodeService>, base_url: String) -> Self {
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
        let backend = acct
            .as_ref()
            .map(|a| a.backend)
            .unwrap_or(StepcodeBackend::StepPlan);

        let api_base = self
            .base_url_override
            .as_deref()
            .unwrap_or_else(|| backend.api_base())
            .trim_end_matches('/');

        let target = Target {
            name: credential.label.clone(),
            base_url: format!("{api_base}#"),
            api_key: credential.access_token.clone(),
            format: ApiFormat::OpenaiChat,
            auth: AuthField::AuthToken,
            upstream_model: strip_route_prefix(&request.model).to_string(),
            extra_headers: stepcode_chat_headers(),
            claude_oauth: None,
        };

        match wire::execute(&target, request, on_delta).await {
            Ok(done) => Ok(done),
            Err(mut err) => {
                if err.status == 401 {
                    self.accounts
                        .mark_auth_failed(&credential.label, "StepCode 密钥已失效，请重新登录");
                    err.kind = UpstreamKind::Auth;
                } else if is_step_quota_error(err.status, &err.message) {
                    err.kind = UpstreamKind::Quota;
                    err.status = 429;
                }
                Err(err)
            }
        }
    }
}

impl Upstream for StepcodeUpstream {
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
    async fn attaches_stepcode_desktop_headers_and_streams() {
        #[derive(Default)]
        struct Seen {
            step_client: Option<String>,
            ua: Option<String>,
            model: Option<String>,
        }
        let seen = Arc::new(Mutex::new(Seen::default()));
        let seen_clone = seen.clone();

        let app = Router::new()
            .route(
                "/step_plan/v1/chat/completions",
                post(
                    |State(s): State<Arc<Mutex<Seen>>>, headers: HeaderMap, body: axum::Json<Value>| async move {
                        let mut g = s.lock().await;
                        g.step_client = headers
                            .get("x-step-client")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        g.ua = headers
                            .get("user-agent")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        g.model = body.0.get("model").and_then(Value::as_str).map(str::to_string);

                        let sse = concat!(
                            "data: {\"id\":\"s1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Step-5 Ready\"}}]}\n\n",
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
        let svc = Arc::new(StepcodeService::new(db, secrets));
        let upstream = StepcodeUpstream::with_base_url(svc, format!("http://{addr}/step_plan/v1"));

        let req = ChatRequest {
            model: "stepcode/step-5".into(),
            messages: vec![Message::text(Role::User, "hi")],
            ..ChatRequest::default()
        };
        let cred = Credential {
            label: "StepCode 国内套餐 · test".into(),
            access_token: "sk-step-test".into(),
            identity: DeviceIdentity::derived("step"),
        };
        let done = upstream.run(&cred, &req, &mut |_| {}).await.unwrap();
        assert_eq!(done.text, "Step-5 Ready");
        let g = seen.lock().await;
        assert_eq!(g.step_client.as_deref(), Some("stepcode-desktop"));
        assert_eq!(g.ua.as_deref(), Some("StepCode/1.0.1"));
        assert_eq!(g.model.as_deref(), Some("step-5"));
    }

    #[tokio::test]
    async fn maps_no_active_step_plan_to_quota_429() {
        let app = Router::new().route(
            "/step_plan/v1/chat/completions",
            post(|| async {
                (
                    StatusCode::FORBIDDEN,
                    r#"{"error":{"message":"no active step plan subscription"}}"#,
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
        let svc = Arc::new(StepcodeService::new(db, secrets));
        let upstream = StepcodeUpstream::with_base_url(svc, format!("http://{addr}/step_plan/v1"));

        let req = ChatRequest {
            model: "step-5".into(),
            messages: vec![Message::text(Role::User, "hi")],
            ..ChatRequest::default()
        };
        let cred = Credential {
            label: "StepCode 国内套餐 · test".into(),
            access_token: "sk-step-test".into(),
            identity: DeviceIdentity::derived("step"),
        };
        let err = upstream.run(&cred, &req, &mut |_| {}).await.unwrap_err();
        assert_eq!(err.kind, UpstreamKind::Quota);
        assert_eq!(err.status, 429);
    }
}
