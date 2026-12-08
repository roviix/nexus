//! 腾讯 WorkBuddy / CodeBuddy 网关出站后端。
//!
//! 走 `/v2/chat/completions` OpenAI Chat 兼容 SSE，自动叠加：
//! - 账号所属区域（国内版 `copilot.tencent.com` / 国际版 `www.workbuddy.ai`）路由与模型门禁；
//! - `WorkBuddy/<ver>` 身份头、会话关联头（`X-Conversation-ID` / `X-B3-TraceId`）与 `prompt_cache_key`；
//! - `developer` → `system` 角色转换、DeepSeek `thinking` 档位收敛、历史 `reasoning_content` 补齐与 DSML 工具调用解析。

use crate::error::{UpstreamError, UpstreamKind};
use crate::lane::{BoxFuture, Credential};
use crate::normalized::{ChatRequest, Completion};
use crate::provider::wire::{self, Target};
use crate::upstream::{DeltaSink, Upstream};
use nexus_store::key_providers::{ApiFormat, AuthField};
use nexus_workbuddy::{
    build_chat_headers, catalog_for_backend, normalize_workbuddy_body, strip_route_prefix,
    WorkbuddyBackend, WorkbuddyService,
};
use std::sync::Arc;

pub struct WorkbuddyUpstream {
    accounts: Arc<WorkbuddyService>,
    endpoint_override: Option<String>,
}

impl WorkbuddyUpstream {
    pub fn new(accounts: Arc<WorkbuddyService>) -> Self {
        Self {
            accounts,
            endpoint_override: None,
        }
    }

    #[cfg(test)]
    pub fn with_endpoint(accounts: Arc<WorkbuddyService>, endpoint: String) -> Self {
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
                    "找不到这个 WorkBuddy 账号，请重新登录或导入。",
                )
            })?;

        let raw_model = strip_route_prefix(&request.model);
        let upstream_model = if raw_model.is_empty() {
            match acct.backend {
                WorkbuddyBackend::Domestic => "deepseek-v4-flash".to_string(),
                WorkbuddyBackend::Global => "claude-4.0".to_string(),
            }
        } else {
            nexus_store::key_providers::bare_model(raw_model).to_string()
        };

        // 若模型明确只属于另一区域（如国内版号收到了国际版专属 `claude-4.0` / `gpt-6-astra`），
        // 返回 ModelUnsupported 让接力队自动换到同通道内的国际版号。
        let region_static = catalog_for_backend(acct.backend);
        let other_static = catalog_for_backend(match acct.backend {
            WorkbuddyBackend::Domestic => WorkbuddyBackend::Global,
            WorkbuddyBackend::Global => WorkbuddyBackend::Domestic,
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
                    "当前 WorkBuddy {}账号不支持模型 {}，请添加对应区域账号或切换模型。",
                    acct.backend.label(),
                    upstream_model
                ),
            ));
        }

        let identity = acct.identity();
        let conv_id = request.conversation_id.as_deref().unwrap_or("");
        let mut extra_headers = build_chat_headers(&identity, &credential.access_token, conv_id);
        // Authorization 交给 wire::apply_auth_reqwest 统一注入，避免重复头
        extra_headers.retain(|(k, _)| !k.eq_ignore_ascii_case("authorization"));

        let base_endpoint = self
            .endpoint_override
            .as_deref()
            .unwrap_or(&acct.endpoint)
            .trim_end_matches('/');
        let base_url = format!("{base_endpoint}/v2");

        let target = Target {
            name: format!("WorkBuddy {}", acct.backend.label()),
            base_url,
            api_key: credential.access_token.clone(),
            format: ApiFormat::OpenaiChat,
            auth: AuthField::AuthToken,
            upstream_model,
            extra_headers,
            claude_oauth: None,
        };

        let mut res = wire::translate_with_body_hook(
            &target,
            request,
            |body| normalize_workbuddy_body(body, &identity, conv_id),
            on_delta,
        )
        .await;

        if let Err(ref mut err) = res {
            if err.status == 403
                && err
                    .message
                    .to_ascii_lowercase()
                    .contains("unapproved channel")
            {
                err.kind = UpstreamKind::BadRequest;
                err.status = 400;
            } else if err.kind == UpstreamKind::Auth {
                let _ = self
                    .accounts
                    .mark_auth_failed(acct.id.as_str(), &err.message);
            }
        }
        res
    }
}

impl Upstream for WorkbuddyUpstream {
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
    use crate::normalized::{Delta, FinishReason, Message, Role, ToolDef};
    use nexus_store::{Db, MemorySecrets};

    #[tokio::test]
    async fn workbuddy_upstream_sends_v2_headers_and_parses_dsml_tool_calls() {
        let app = axum::Router::new().route(
            "/v2/chat/completions",
            axum::routing::post(
                |headers: axum::http::HeaderMap, body: axum::Json<serde_json::Value>| async move {
                    assert_eq!(
                        headers
                            .get("x-codebuddy-request")
                            .and_then(|v| v.to_str().ok()),
                        Some("1")
                    );
                    assert_eq!(body.0["model"], "deepseek-v4-pro");
                    assert_eq!(body.0["thinking"]["type"], "enabled");
                    let sse = concat!(
                        "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"分析需求\",\"content\":\"开始执行\\n<｜DSML｜function_calls><｜DSML｜invoke name=\\\"Read\\\"><｜DSML｜parameter name=\\\"path\\\">README.md</｜DSML｜parameter></｜DSML｜invoke></｜DSML｜function_calls>\"}}]}\n\n",
                        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":8}}\n\n",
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
        let svc = Arc::new(WorkbuddyService::new(db, secrets));
        let acct = svc
            .import_json(
                r#"{"backend":"domestic","auth":{"accessToken":"wb_tok"},"account":{"uid":"u1","nickname":"tester"}}"#,
                None,
                None,
            )
            .unwrap();

        let upstream = WorkbuddyUpstream::with_endpoint(svc, format!("http://{addr}"));
        let req = ChatRequest {
            model: "workbuddy/deepseek-v4-pro".into(),
            messages: vec![Message::text(Role::User, "read readme")],
            tools: vec![ToolDef {
                name: "Read".into(),
                description: "read".into(),
                parameters: serde_json::json!({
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
            access_token: "wb_tok".into(),
            identity: crate::identity::DeviceIdentity::derived("u1"),
        };
        let mut deltas = Vec::new();
        let done = upstream
            .run(&cred, &req, &mut |d| deltas.push(d))
            .await
            .unwrap();
        assert_eq!(done.thinking, "分析需求");
        assert_eq!(done.text.trim(), "开始执行");
        assert_eq!(done.finish_reason, FinishReason::ToolCalls);
        assert_eq!(done.tool_calls.len(), 1);
        assert_eq!(done.tool_calls[0].name, "Read");
        assert!(deltas
            .iter()
            .any(|d| matches!(d, Delta::ToolStart { name, .. } if name == "Read")));
    }
}
