//! GitHub Copilot 网关出站后端。
//!
//! 自动完成短效推理票据续期，并按模型路由到 `/chat/completions` 或 `/responses`：
//! - 多轮对话或带工具回传时自动把 `X-Initiator` 设为 `agent`，避免重复扣减用户轮高级请求次数；
//! - 检测到图片内容块时自动附加 `Copilot-Vision-Request: true`；
//! - 支持 `claude-*`、`gpt-*`、`gemini-*` 与 `o*` 全系 Copilot 模型流式输出与工具调用。

use crate::error::{UpstreamError, UpstreamKind};
use crate::lane::{BoxFuture, Credential};
use crate::normalized::{ChatRequest, Completion, Delta, Role};
use crate::provider::wire::{self, Target};
use crate::upstream::{DeltaSink, Upstream};
use nexus_copilot::{
    build_copilot_headers, normalize_copilot_model, uses_responses_endpoint, CopilotService,
};
use nexus_store::key_providers::{ApiFormat, AuthField};
use std::sync::Arc;

pub struct CopilotUpstream {
    accounts: Arc<CopilotService>,
    endpoint_override: Option<String>,
}

impl CopilotUpstream {
    pub fn new(accounts: Arc<CopilotService>) -> Self {
        Self {
            accounts,
            endpoint_override: None,
        }
    }

    #[cfg(test)]
    pub fn with_endpoint(accounts: Arc<CopilotService>, endpoint: String) -> Self {
        Self {
            accounts,
            endpoint_override: Some(endpoint),
        }
    }

    async fn run(
        &self,
        credential: &Credential,
        request: &ChatRequest,
        on_delta: DeltaSink<'_>,
    ) -> Result<Completion, UpstreamError> {
        let acct = self
            .accounts
            .find_by_label_or_id(&credential.label)
            .ok_or_else(|| {
                UpstreamError::new(
                    UpstreamKind::Auth,
                    401,
                    "找不到这个 GitHub Copilot 账号，请重新登录或导入。",
                )
            })?;

        let cred_tok = credential.access_token.trim();
        let looks_like_github_oauth = cred_tok.starts_with("gho_")
            || cred_tok.starts_with("ghu_")
            || cred_tok.starts_with("ghp_")
            || cred_tok.starts_with("github_pat_");
        let (mut inference_token, mut acct_endpoint) =
            if !cred_tok.is_empty() && !looks_like_github_oauth {
                (cred_tok.to_string(), acct.api_endpoint.clone())
            } else {
                self.accounts
                    .fresh_inference_token(acct.id.as_str())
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

        let upstream_model = normalize_copilot_model(&request.model);

        let is_agent_turn = request.messages.iter().any(|m| {
            matches!(m.role, Role::Assistant | Role::Tool)
                || !m.tool_calls.is_empty()
                || !m.tool_results.is_empty()
        });
        let has_vision = request
            .messages
            .iter()
            .any(|m| !m.images.is_empty() || m.tool_results.iter().any(|r| !r.images.is_empty()));
        let extra_headers = build_copilot_headers(is_agent_turn, has_vision);

        let format = if uses_responses_endpoint(&upstream_model) {
            ApiFormat::OpenaiResponses
        } else {
            ApiFormat::OpenaiChat
        };

        for attempt in 0..2 {
            let base_root = self
                .endpoint_override
                .as_deref()
                .unwrap_or(&acct_endpoint)
                .trim_end_matches('/');
            let base_url = format!("{base_root}#");
            let target = Target {
                name: "GitHub Copilot".to_string(),
                base_url,
                api_key: inference_token.clone(),
                format,
                auth: AuthField::AuthToken,
                upstream_model: upstream_model.clone(),
                extra_headers: extra_headers.clone(),
                claude_oauth: None,
            };

            let mut emitted_anything = false;
            let res = {
                let mut sink = |d: Delta| {
                    if crate::server::reaches_the_client(&d) {
                        emitted_anything = true;
                    }
                    on_delta(d);
                };
                wire::translate_with_body_hook(&target, request, |_| {}, &mut sink).await
            };
            match res {
                Ok(done) => return Ok(done),
                Err(err)
                    if attempt == 0
                        && !emitted_anything
                        && err.kind == UpstreamKind::Auth
                        && self.endpoint_override.is_none() =>
                {
                    self.accounts.invalidate_inference_token(acct.id.as_str());
                    if let Ok((fresh_tok, fresh_ep)) =
                        self.accounts.fresh_inference_token(acct.id.as_str()).await
                    {
                        inference_token = fresh_tok;
                        acct_endpoint = fresh_ep;
                        continue;
                    }
                    let _ = self
                        .accounts
                        .mark_auth_failed(acct.id.as_str(), &err.message);
                    return Err(err);
                }
                Err(err) => {
                    if err.kind == UpstreamKind::Auth {
                        let _ = self
                            .accounts
                            .mark_auth_failed(acct.id.as_str(), &err.message);
                    }
                    return Err(err);
                }
            }
        }
        unreachable!()
    }
}

impl Upstream for CopilotUpstream {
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
    use crate::normalized::{FinishReason, Message};
    use nexus_store::{Db, MemorySecrets};

    #[tokio::test]
    async fn copilot_upstream_sets_agent_initiator_and_streams_chat() {
        let app = axum::Router::new().route(
            "/chat/completions",
            axum::routing::post(
                |headers: axum::http::HeaderMap, body: axum::Json<serde_json::Value>| async move {
                    assert_eq!(
                        headers.get("x-initiator").and_then(|v| v.to_str().ok()),
                        Some("agent")
                    );
                    assert_eq!(
                        headers
                            .get("copilot-integration-id")
                            .and_then(|v| v.to_str().ok()),
                        Some("vscode-chat")
                    );
                    assert_eq!(body.0["model"], "claude-sonnet-4.6");
                    let sse = concat!(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"Copilot 直连正常\"}}]}\n\n",
                        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}\n\n",
                        "data: [DONE]\n\n"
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
        let svc = Arc::new(CopilotService::new(db, secrets));
        let acct = svc
            .import_token_sync("ghu_test", None, Some("octocat".into()), None)
            .unwrap();

        let upstream = CopilotUpstream::with_endpoint(svc, format!("http://{addr}"));
        let req = ChatRequest {
            model: "copilot/claude-sonnet-4.6".into(),
            messages: vec![
                Message::text(Role::User, "hi"),
                Message::text(Role::Assistant, "hello"),
                Message::text(Role::User, "continue"),
            ],
            ..ChatRequest::default()
        };
        let cred = Credential {
            label: acct.label,
            access_token: "tid=mock_copilot_tok".into(),
            identity: crate::identity::DeviceIdentity::derived("octocat"),
        };
        let mut deltas = Vec::new();
        let done = upstream
            .run(&cred, &req, &mut |d| deltas.push(d))
            .await
            .unwrap();
        assert_eq!(done.text, "Copilot 直连正常");
        assert_eq!(done.finish_reason, FinishReason::Stop);
        assert_eq!(done.usage.input_tokens, 10);
        assert_eq!(done.usage.output_tokens, 5);
    }
}
