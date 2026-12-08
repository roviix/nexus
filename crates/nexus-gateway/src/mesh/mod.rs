//! Nexus Mesh (去中心化共享网络) 通道后端与门禁。
//!
//! 统一通过 `gateway_bidi`（以及 ChatGPT `/v1/responses` 直通的 `codex_bidi`）走
//! `Noise_X` `SealedStream` 端到端加密流转发全平台请求（聊天、`count_tokens`、`compact`、生图）；
//! 遇到尚未升级协议的旧版节点时直接返回清晰的升级提示，不再维护有损的旧版降级拼接。

pub mod codex_bidi;
pub mod gateway_bidi;

use crate::channel::{Capability, Channel, ChannelGate, MESH};
use crate::error::{UpstreamError, UpstreamKind};
use crate::images::{GeneratedImage, ImageRequest};
use crate::lane::{BoxFuture, Credential, Lane};
use crate::normalized::{ChatRequest, Completion};
use crate::upstream::{CompactResponse, DeltaSink, Upstream};
use nexus_mesh::MeshService;
use std::collections::HashMap;
use std::sync::Arc;

pub const ROUTE_PREFIXES: &[&str] = &["mesh/", "p2p/"];

pub const DEFAULT_MESH_MODELS: &[&str] = &["auto/smart"];

/// 根据裸模型名判断是否为生图模型（用于区分对外导出的 `Capability::Image` 与 `Capability::Chat` 清单）。
pub fn is_mesh_image_model(model: &str) -> bool {
    let m = model.trim().to_ascii_lowercase();
    let bare = m.rsplit('/').next().unwrap_or(&m);
    bare.starts_with("gpt-image")
        || bare.starts_with("dall-e")
        || bare.starts_with("imagen")
        || bare.starts_with("grok-imagine-image")
        || bare.starts_with("nano-banana")
        || bare.contains("-image")
        || bare.ends_with("_image")
}

pub struct MeshGate {
    service: Arc<MeshService>,
}

impl MeshGate {
    pub fn new(service: Arc<MeshService>) -> Self {
        Self { service }
    }
}

impl ChannelGate for MeshGate {
    fn ready(&self) -> bool {
        true
    }

    fn media_ready(&self) -> bool {
        true
    }

    fn owns(&self, cap: Capability, base_model: &str) -> bool {
        if !matches!(cap, Capability::Chat | Capability::Image) {
            return false;
        }
        let m = base_model.trim().to_ascii_lowercase();
        let stripped = m.strip_prefix("mesh/").unwrap_or(&m);
        if cap == Capability::Chat && stripped == "auto/smart" {
            return true;
        }
        for peer in self.service.blocking_peers() {
            let name_clean = peer.device_name.trim().to_ascii_lowercase();
            let prefix = format!("{name_clean}/");
            let prefix_slug = format!("{}/", name_clean.replace(' ', "-"));
            if stripped.starts_with(&prefix) || stripped.starts_with(&prefix_slug) {
                return true;
            }
            let id_prefix = format!("{}/", peer.node_id.trim().to_ascii_lowercase());
            if stripped.starts_with(&id_prefix) {
                return true;
            }
            let short_prefix = format!("{}/", peer.route_prefix().to_ascii_lowercase());
            if stripped.starts_with(&short_prefix) {
                return true;
            }
            for rm in &peer.remote_models {
                let rm_clean = rm.trim().to_ascii_lowercase();
                if stripped == rm_clean || stripped.ends_with(&format!("/{rm_clean}")) {
                    return true;
                }
            }
        }
        false
    }

    fn claims_bare(&self, base_model: &str) -> bool {
        let m = base_model.trim().to_ascii_lowercase();
        let stripped = m.strip_prefix("mesh/").unwrap_or(&m);
        for peer in self.service.blocking_peers() {
            let name_clean = peer.device_name.trim().to_ascii_lowercase();
            let prefix = format!("{name_clean}/");
            let prefix_slug = format!("{}/", name_clean.replace(' ', "-"));
            if stripped.starts_with(&prefix) || stripped.starts_with(&prefix_slug) {
                return true;
            }
            let id_prefix = format!("{}/", peer.node_id.trim().to_ascii_lowercase());
            if stripped.starts_with(&id_prefix) {
                return true;
            }
            let short_prefix = format!("{}/", peer.route_prefix().to_ascii_lowercase());
            if stripped.starts_with(&short_prefix) {
                return true;
            }
        }
        false
    }

    fn models(&self, cap: Capability) -> Vec<String> {
        if !matches!(cap, Capability::Chat | Capability::Image) {
            return Vec::new();
        }
        let want_image = cap == Capability::Image;
        let peers = self.service.blocking_peers();
        let mut list: Vec<String> = Vec::new();
        for peer in &peers {
            let peer_clean = peer.device_name.trim().to_ascii_lowercase();
            for rm in &peer.remote_models {
                if is_mesh_image_model(rm) != want_image {
                    continue;
                }
                let scoped = if rm
                    .to_ascii_lowercase()
                    .starts_with(&format!("{peer_clean}/"))
                {
                    rm.clone()
                } else {
                    format!("{}/{}", peer_clean, rm)
                };
                if !list.contains(&scoped) {
                    list.push(scoped);
                }
            }
        }
        if !want_image && list.is_empty() {
            list.push("auto/smart".to_string());
        }
        list
    }
}

pub struct MeshUpstream {
    service: Arc<MeshService>,
}

impl MeshUpstream {
    pub fn new(service: Arc<MeshService>) -> Self {
        Self { service }
    }

    fn resolve_peer_and_channel(
        &self,
        raw_m: &str,
    ) -> Result<(nexus_mesh::MeshPeer, String, String), UpstreamError> {
        let stripped = raw_m.trim().strip_prefix("mesh/").unwrap_or(raw_m.trim());
        let m_lower = stripped.to_ascii_lowercase();

        let peers = self.service.blocking_peers();
        let mut target_peer: Option<nexus_mesh::MeshPeer> = None;
        let mut sub_model = stripped.to_string();

        for peer in &peers {
            let name_clean = peer.device_name.trim().to_ascii_lowercase();
            let dev_prefix = format!("{name_clean}/");
            let dev_prefix_slug = format!("{}/", name_clean.replace(' ', "-"));
            let node_prefix = format!("{}/", peer.node_id.trim().to_ascii_lowercase());
            let short_prefix = format!("{}/", peer.route_prefix().to_ascii_lowercase());
            if m_lower.starts_with(&dev_prefix) {
                sub_model = stripped[dev_prefix.len()..].to_string();
                target_peer = Some(peer.clone());
                break;
            } else if m_lower.starts_with(&dev_prefix_slug) {
                sub_model = stripped[dev_prefix_slug.len()..].to_string();
                target_peer = Some(peer.clone());
                break;
            } else if m_lower.starts_with(&node_prefix) {
                sub_model = stripped[node_prefix.len()..].to_string();
                target_peer = Some(peer.clone());
                break;
            } else if m_lower.starts_with(&short_prefix) {
                sub_model = stripped[short_prefix.len()..].to_string();
                target_peer = Some(peer.clone());
                break;
            }
        }

        if target_peer.is_none() {
            for peer in &peers {
                if peer
                    .remote_models
                    .iter()
                    .any(|rm| rm.trim().eq_ignore_ascii_case(stripped))
                {
                    target_peer = Some(peer.clone());
                    break;
                }
            }
        }
        // 当出借方以 `allowed_models = ["*"]` 共享整条通道且远端刚新增模型尚未同步进 `remote_models` 时，
        // 按模型家族匹配共享了对应平台通道的已配对节点兜底。
        if target_peer.is_none() {
            for peer in &peers {
                if !peer.shared_channels.is_empty() {
                    let guessed = nexus_mesh::guess_channel(&peer.shared_channels, stripped);
                    if peer
                        .shared_channels
                        .iter()
                        .any(|c| c.eq_ignore_ascii_case(&guessed))
                    {
                        target_peer = Some(peer.clone());
                        break;
                    }
                }
            }
        }

        let Some(peer) = target_peer else {
            return Err(UpstreamError::new(
                UpstreamKind::BadRequest,
                400,
                format!(
                    "模型 {raw_m} 没有对应的 Mesh 节点。请先在「通道」页配对一台出借设备，\
                     再用「设备名/模型名」调用"
                ),
            ));
        };

        if !peer.is_self && peer.outdated {
            return Err(gateway_bidi::outdated_peer_upstream_error(
                &peer.device_name,
            ));
        }

        let channel_id = nexus_mesh::guess_channel(&peer.shared_channels, &sub_model);
        let bare_sub_model = match sub_model.split_once('/') {
            Some((head, rest)) if head.eq_ignore_ascii_case(&channel_id) => rest.to_string(),
            _ => sub_model,
        };
        Ok((peer, bare_sub_model, channel_id))
    }
}

/// 出借方（或中继）报的错，翻成对客户端有意义的错误。
///
/// 不能把 401 / 403 原样往外传：Claude Code 见到 401 就让人 `/login`，而这里的问题是 Mesh 的
/// 授权，跟 Claude 登录毫无关系。一律是 502。
pub(crate) fn remote_error(code: &str, message: &str) -> UpstreamError {
    match code {
        "CONCURRENCY_LIMIT" | "BUSY" | "CHANNEL_BUSY" => UpstreamError::new(
            UpstreamKind::RateLimit,
            429,
            format!("出借方的这条通道正忙：{message}"),
        )
        .with_reset_at_ms(crate::ledger::now_ms() + 2_000),
        "UNAUTHORIZED" | "CHANNEL_DENIED" | "FORBIDDEN" => UpstreamError::new(
            UpstreamKind::Upstream,
            502,
            format!("出借方拒绝了这次调用：{message}"),
        ),
        "VERSION_TOO_OLD" | "OUTDATED_PEER" => {
            UpstreamError::new(UpstreamKind::Upstream, 502, message.to_string())
        }
        "CLOCK_SKEW"
        | "TRUNCATED"
        | "E2E_FAILED"
        | "INCOMPLETE"
        | "REPLAY"
        | "PROVIDER_DISCONNECTED"
        | "TIMEOUT" => UpstreamError::new(UpstreamKind::Upstream, 502, message.to_string()),
        _ => UpstreamError::new(
            UpstreamKind::Upstream,
            502,
            format!("Mesh 对端出错：{message}"),
        ),
    }
}

/// 发起调用本身就失败了（还没有任何事件）。
pub(crate) fn invoke_error(message: &str) -> UpstreamError {
    let status = if message.contains("离线") { 503 } else { 502 };
    UpstreamError::new(
        UpstreamKind::Upstream,
        status,
        format!("Mesh 出借节点不可用：{message}"),
    )
}

impl Upstream for MeshUpstream {
    fn stream<'a>(
        &'a self,
        _credential: &'a Credential,
        request: &'a ChatRequest,
        on_delta: DeltaSink<'a>,
    ) -> BoxFuture<'a, Result<Completion, UpstreamError>> {
        Box::pin(async move {
            let started = std::time::Instant::now();
            let raw_m = request.model.trim();
            let (peer, sub_model, channel_id) = self.resolve_peer_and_channel(raw_m)?;

            // ChatGPT 专属通道优先走原生 `/v1/responses` SSE 透传流（保留 `encrypted_content` / `apply_patch`）。
            if !peer.is_self && codex_bidi::is_chatgpt_mesh_channel(&channel_id) {
                let raw_responses_body = request.raw_responses.as_deref().or_else(|| {
                    request
                        .raw_inbound
                        .as_ref()
                        .filter(|r| r.dialect == crate::inbound::Dialect::OpenAiResponses)
                        .map(|r| r.body.as_ref())
                });
                let emit_raw = raw_responses_body.is_some()
                    && request
                        .raw_inbound
                        .as_ref()
                        .is_none_or(|r| r.dialect == crate::inbound::Dialect::OpenAiResponses);

                let mut bridged_aliases: HashMap<String, String> = HashMap::new();
                let mut synthesized_req: Option<ChatRequest> = None;
                let synthesized_body: Option<serde_json::Value> = if raw_responses_body.is_none() {
                    let sess_key = request
                        .conversation_id
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(&peer.node_id);
                    let opts = crate::codex::protocol::PrepareOptions {
                        model: &sub_model,
                        session_key: sess_key,
                        namespace: "mesh-borrower",
                        client_headers: &request.client_headers,
                        identity_mode: crate::codex::protocol::IdentityMode::Scope,
                    };
                    let prep = crate::codex::protocol::build_bridge_body(request, &opts);
                    bridged_aliases = prep.tool_aliases;
                    let mut req_copy = request.clone();
                    for (k, v) in prep.headers {
                        req_copy.client_headers.entry(k).or_insert(v);
                    }
                    synthesized_req = Some(req_copy);
                    Some(serde_json::Value::Object(prep.body))
                } else {
                    None
                };

                let body_ref = raw_responses_body
                    .or(synthesized_body.as_ref())
                    .expect("either raw or synthesized");
                let req_ref = synthesized_req.as_ref().unwrap_or(request);

                let mut done = codex_bidi::stream_codex_via_bidi(
                    &self.service,
                    &peer.node_id,
                    &peer.device_name,
                    &channel_id,
                    &sub_model,
                    raw_m,
                    req_ref,
                    body_ref,
                    emit_raw,
                    started,
                    &mut *on_delta,
                )
                .await?;
                if !bridged_aliases.is_empty() {
                    for tc in &mut done.tool_calls {
                        if let Some(orig) = bridged_aliases.get(&tc.name) {
                            tc.name = orig.clone();
                        }
                    }
                }
                return Ok(done);
            }

            gateway_bidi::stream_gateway_via_bidi(
                &self.service,
                &peer.node_id,
                &peer.device_name,
                &channel_id,
                &sub_model,
                raw_m,
                request,
                started,
                on_delta,
            )
            .await
        })
    }

    fn count_tokens<'a>(
        &'a self,
        _credential: &'a Credential,
        request: &'a ChatRequest,
    ) -> BoxFuture<'a, Result<u64, UpstreamError>> {
        Box::pin(async move {
            let raw_m = request.model.trim();
            let (peer, sub_model, channel_id) = self.resolve_peer_and_channel(raw_m)?;
            gateway_bidi::count_tokens_via_bidi(
                &self.service,
                &peer.node_id,
                &peer.device_name,
                &channel_id,
                &sub_model,
                request,
            )
            .await
        })
    }

    fn image<'a>(
        &'a self,
        _credential: &'a Credential,
        request: &'a ImageRequest,
    ) -> BoxFuture<'a, Result<GeneratedImage, UpstreamError>> {
        Box::pin(async move {
            let raw_m = request.model.trim();
            let (peer, sub_model, channel_id) = self.resolve_peer_and_channel(raw_m)?;
            gateway_bidi::image_via_bidi(
                &self.service,
                &peer.node_id,
                &peer.device_name,
                &channel_id,
                &sub_model,
                request,
            )
            .await
        })
    }

    fn compact_responses<'a>(
        &'a self,
        _credential: &'a Credential,
        raw_body: &'a serde_json::Value,
        client_headers: &'a HashMap<String, String>,
    ) -> BoxFuture<'a, Result<CompactResponse, UpstreamError>> {
        Box::pin(async move {
            let raw_m = raw_body
                .get("model")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .trim();
            let (peer, sub_model, channel_id) = self.resolve_peer_and_channel(raw_m)?;
            codex_bidi::compact_codex_via_bidi(
                &self.service,
                &peer.node_id,
                &peer.device_name,
                &channel_id,
                &sub_model,
                raw_body,
                client_headers,
            )
            .await
        })
    }
}

/// 当上游本身未回传精确 token 数时的兜底估算（调用方需将 `usage_measured` 设为 `false`）。
pub(crate) fn mesh_usage(
    request: &ChatRequest,
    reply: &str,
    reported_output: Option<u32>,
) -> crate::normalized::Usage {
    let input: String = request
        .messages
        .iter()
        .map(|m| m.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    crate::normalized::Usage {
        input_tokens: crate::normalized::estimate_tokens(&input),
        output_tokens: reported_output.unwrap_or_else(|| crate::normalized::estimate_tokens(reply)),
        ..Default::default()
    }
}

pub fn mesh_channel(lane: Arc<dyn Lane>, service: Arc<MeshService>) -> Channel {
    Channel {
        id: MESH,
        platform: MESH,
        label: "Mesh 共享网络",
        vendor: "nexus-mesh",
        prefixes: ROUTE_PREFIXES,
        lane,
        upstream: Arc::new(MeshUpstream::new(service.clone())),
        gate: Arc::new(MeshGate::new(service)),
        passthrough: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::DeviceIdentity;
    use crate::inbound::Dialect;
    use crate::lane::StaticLane;
    use crate::normalized::{
        Delta, FinishReason, ImageInput, InputBasis, Message, RawInbound, Reasoning, Role,
        Sampling, ToolCall, ToolChoice, ToolDef, Usage,
    };
    use nexus_mesh::broker::server::{start, BrokerConfig, RunningBroker};
    use nexus_mesh::tunnel::MeshBidiHook;
    use nexus_mesh::types::{HostChannel, MeshConfig, MeshPeer, MeshRole};
    use serde_json::json;
    use std::sync::Mutex;

    fn mk_peer(
        node_id: &str,
        device_name: &str,
        is_self: bool,
        shared_channels: Vec<&str>,
        remote_models: Vec<&str>,
        pubkey: &str,
    ) -> MeshPeer {
        MeshPeer {
            node_id: node_id.to_string(),
            device_name: device_name.to_string(),
            status: "connected".to_string(),
            latency_ms: 12,
            is_self,
            shared_channels: shared_channels.into_iter().map(str::to_string).collect(),
            remote_models: remote_models.into_iter().map(str::to_string).collect(),
            pubkey: pubkey.to_string(),
            fingerprint: String::new(),
            paired_at: 0,
            last_seen_at: 0,
            peer_version: None,
            outdated: false,
        }
    }

    #[tokio::test]
    #[allow(clippy::field_reassign_with_default)]
    async fn test_mesh_gate_owns_chat_and_image_models() {
        let mut config = MeshConfig::default();
        config.peers = vec![
            mk_peer(
                "node_remote_999",
                "Kiro-share",
                false,
                vec!["kiro", "chatgpt"],
                vec!["kiro-claude-sonnet-5", "gpt-image-2"],
                &"cd".repeat(32),
            ),
            mk_peer(
                "node_remote_888",
                "Nexus afb8dc4",
                false,
                vec!["kiro"],
                vec!["kro-claude-opus-4.5"],
                &"ab".repeat(32),
            ),
        ];

        let service = Arc::new(MeshService::new(config));
        let gate = MeshGate::new(service);

        assert!(gate.owns(Capability::Chat, "kiro-share/kiro-claude-sonnet-5"));
        assert!(gate.owns(Capability::Chat, "mesh/kiro-share/kiro-claude-sonnet-5"));
        assert!(gate.claims_bare("kiro-share/kiro-claude-sonnet-5"));
        assert!(gate.owns(Capability::Image, "kiro-share/gpt-image-2"));
        assert!(gate.owns(Capability::Image, "gpt-image-2"));

        assert!(gate.owns(Capability::Chat, "nexus-afb8dc4/kro-claude-opus-4.5"));
        assert!(gate.owns(Capability::Chat, "nexus afb8dc4/kro-claude-opus-4.5"));
        assert!(gate.claims_bare("nexus-afb8dc4/kro-claude-opus-4.5"));
        assert!(gate.owns(Capability::Chat, "node_remote_999/kiro-claude-sonnet-5"));
        assert!(gate.owns(Capability::Chat, "kiro-claude-sonnet-5"));

        let chat_models = gate.models(Capability::Chat);
        assert!(chat_models.contains(&"kiro-share/kiro-claude-sonnet-5".to_string()));
        assert!(!chat_models.contains(&"kiro-share/gpt-image-2".to_string()));

        let image_models = gate.models(Capability::Image);
        assert_eq!(image_models, vec!["kiro-share/gpt-image-2".to_string()]);
    }

    /// 捕获出借方收到的完整请求与算词/生图调用，用于验证跨节点 E2EE 全字段无损与身份脱敏。
    struct CapturingLenderUpstream {
        seen_chat: Mutex<Vec<ChatRequest>>,
        seen_count: Mutex<Vec<ChatRequest>>,
        seen_image: Mutex<Vec<ImageRequest>>,
        reply_usage: Usage,
        reply_measured: bool,
        reply_thinking: String,
        reply_sig: Option<String>,
        reply_redacted: Option<String>,
        reply_tools: Vec<ToolCall>,
        reply_text_chunks: Vec<String>,
        fail_mid_stream: Option<String>,
        count_result: Result<u64, UpstreamError>,
    }

    impl Default for CapturingLenderUpstream {
        fn default() -> Self {
            Self {
                seen_chat: Mutex::new(Vec::new()),
                seen_count: Mutex::new(Vec::new()),
                seen_image: Mutex::new(Vec::new()),
                reply_usage: Usage {
                    input_tokens: 120,
                    output_tokens: 45,
                    cache_read_tokens: 1850,
                    cache_write_tokens: 300,
                    reasoning_tokens: 20,
                    input_basis: InputBasis::ExcludesCache,
                },
                reply_measured: true,
                reply_thinking: String::new(),
                reply_sig: None,
                reply_redacted: None,
                reply_tools: Vec::new(),
                reply_text_chunks: vec!["你".into(), "好".into()],
                fail_mid_stream: None,
                count_result: Ok(2048),
            }
        }
    }

    impl Upstream for CapturingLenderUpstream {
        fn stream<'a>(
            &'a self,
            _credential: &'a Credential,
            request: &'a ChatRequest,
            on_delta: DeltaSink<'a>,
        ) -> BoxFuture<'a, Result<Completion, UpstreamError>> {
            Box::pin(async move {
                self.seen_chat.lock().unwrap().push(request.clone());
                if !self.reply_thinking.is_empty() {
                    on_delta(Delta::Thinking(self.reply_thinking.clone()));
                }
                if let Some(ref sig) = self.reply_sig {
                    on_delta(Delta::ThinkingSignature(sig.clone()));
                }
                if let Some(ref red) = self.reply_redacted {
                    on_delta(Delta::RedactedThinking(red.clone()));
                }
                let mut full_text = String::new();
                for chunk in &self.reply_text_chunks {
                    on_delta(Delta::Text(chunk.clone()));
                    full_text.push_str(chunk);
                }
                if let Some(ref err_msg) = self.fail_mid_stream {
                    return Err(UpstreamError::new(
                        UpstreamKind::Upstream,
                        502,
                        err_msg.clone(),
                    ));
                }
                for (idx, tc) in self.reply_tools.iter().enumerate() {
                    on_delta(Delta::ToolStart {
                        block_index: idx,
                        id: tc.id.clone(),
                        name: tc.name.clone(),
                    });
                    on_delta(Delta::ToolArguments {
                        block_index: idx,
                        fragment: tc.arguments.clone(),
                    });
                }
                let finish_reason = if !self.reply_tools.is_empty() {
                    FinishReason::ToolCalls
                } else {
                    FinishReason::Stop
                };
                Ok(Completion {
                    text: full_text,
                    thinking: self.reply_thinking.clone(),
                    tool_calls: self.reply_tools.clone(),
                    finish_reason,
                    usage: self.reply_usage,
                    usage_measured: self.reply_measured,
                    routed_model: Some(request.model.clone()),
                    ttft_ms: Some(12),
                    turn_ms: 25,
                    raw_response: None,
                    thinking_signature: self.reply_sig.clone(),
                    redacted_thinking: self.reply_redacted.clone(),
                })
            })
        }

        fn count_tokens<'a>(
            &'a self,
            _credential: &'a Credential,
            request: &'a ChatRequest,
        ) -> BoxFuture<'a, Result<u64, UpstreamError>> {
            Box::pin(async move {
                self.seen_count.lock().unwrap().push(request.clone());
                self.count_result.clone()
            })
        }

        fn image<'a>(
            &'a self,
            _credential: &'a Credential,
            request: &'a ImageRequest,
        ) -> BoxFuture<'a, Result<GeneratedImage, UpstreamError>> {
            Box::pin(async move {
                self.seen_image.lock().unwrap().push(request.clone());
                Ok(GeneratedImage {
                    b64: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAAB".into(),
                    mime: "image/png".into(),
                    size: Some((1024, 1024)),
                    revised_prompt: Some("a crisp titanium icon".into()),
                })
            })
        }
    }

    struct Net {
        _broker: RunningBroker,
        provider: Arc<MeshService>,
        consumer: Arc<MeshService>,
        upstream: MeshUpstream,
        lender_backend: Arc<CapturingLenderUpstream>,
    }

    async fn setup_net(lender_backend: Arc<CapturingLenderUpstream>) -> Net {
        let broker = start(BrokerConfig {
            http_addr: "127.0.0.1:0".parse().unwrap(),
            tunnel_addr: None,
            tls: None,
            allow_plaintext_tunnel: false,
            shared_secret: None,
            trust_proxy: false,
            cert_reload: std::time::Duration::from_secs(60),
        })
        .await
        .unwrap();
        let cfg = |name: &str| MeshConfig {
            broker_url: format!("http://{}", broker.http_addr),
            device_name: name.to_string(),
            ..MeshConfig::default()
        };

        let provider = Arc::new(MeshService::new(cfg("home-pc")));
        for (cid, models) in [
            ("claude", vec!["claude-sonnet-5", "imagen-4"]),
            ("cursor", vec!["composer-2.5", "nano-banana-2"]),
        ] {
            provider
                .update_host_channel(HostChannel {
                    channel_id: cid.into(),
                    label: cid.into(),
                    tier: "tier1_local".into(),
                    enabled: true,
                    max_concurrency: 4,
                    allowed_models: models.into_iter().map(str::to_string).collect(),
                })
                .await;
        }

        let lane: Arc<dyn Lane> = Arc::new(StaticLane::new(Credential {
            label: "lender-acct".into(),
            access_token: "sk-lender-secret".into(),
            identity: DeviceIdentity::derived("lender-acct"),
        }));
        let backend_for_hook = lender_backend.clone();
        let bidi_hook: MeshBidiHook = Arc::new(move |channel_id, model, path, headers, req_rx| {
            let lane = lane.clone();
            let up: Arc<dyn Upstream> = backend_for_hook.clone();
            Box::pin(async move {
                let effective = match model.split_once('/') {
                    Some((h, r)) if h.eq_ignore_ascii_case(&channel_id) => r.to_string(),
                    _ => model,
                };
                gateway_bidi::serve_lender_gateway_bidi(
                    channel_id, effective, None, true, lane, up, None, path, headers, req_rx,
                )
                .await
            })
        });
        provider.set_bidi_hook(Some(bidi_hook));

        for _ in 0..300 {
            if provider.get_status().await.connected {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(provider.get_status().await.connected, "出借隧道应当连上");

        let consumer = Arc::new(MeshService::new(cfg("laptop")));
        let code = provider.generate_pairing_code().await.unwrap().code;
        consumer
            .pair_device(&code, Some("home-pc".into()))
            .await
            .unwrap();
        let _ = consumer
            .sync_peer_catalog(&provider.get_status().await.node_id)
            .await;
        let upstream = MeshUpstream::new(Arc::clone(&consumer));
        Net {
            _broker: broker,
            provider,
            consumer,
            upstream,
            lender_backend,
        }
    }

    fn cred() -> Credential {
        Credential {
            label: "t".to_string(),
            access_token: "t".to_string(),
            identity: DeviceIdentity::derived("t"),
        }
    }

    fn remote_request() -> ChatRequest {
        ChatRequest {
            model: "home-pc/claude-sonnet-5".to_string(),
            messages: vec![Message::text(
                Role::User,
                "你好，帮我看一下这个仓库有哪些改动",
            )],
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn full_parameters_cache_thinking_and_measured_usage_survive_encrypted_tunnel() {
        let backend = CapturingLenderUpstream {
            reply_thinking: "先检查缓存与工具参数".into(),
            reply_sig: Some("sig_real_anthropic_xyz".into()),
            reply_redacted: Some("redacted_cipher_blob".into()),
            reply_tools: vec![ToolCall {
                id: "toolu_01".into(),
                name: "Read".into(),
                arguments: r#"{"path":"src/main.rs"}"#.into(),
            }],
            ..Default::default()
        };
        let n = setup_net(Arc::new(backend)).await;

        let mut prev_asst = Message::text(Role::Assistant, "上一轮回复");
        prev_asst.reasoning = vec![Reasoning {
            text: "上一轮思考".into(),
            signature: Some("sig_turn_1".into()),
            redacted: None,
        }];
        let mut user_msg = Message::text(Role::User, "继续分析附件与截图");
        user_msg.images = vec![
            ImageInput {
                data: "https://example.com/diagram.png".into(),
                mime_type: "image/png".into(),
            },
            ImageInput {
                data: "JVBERi0xLjQK".into(),
                mime_type: "application/pdf".into(),
            },
        ];

        let raw_body = json!({
            "model": "home-pc/claude-sonnet-5",
            "max_tokens": 8192,
            "system": [
                {
                    "type": "text",
                    "text": "大段仓库上下文",
                    "cache_control": { "type": "ephemeral" }
                }
            ],
            "thinking": { "type": "enabled", "budget_tokens": 4096 },
            "metadata": {
                "user_id": "user_borrower_secret_device_account_uuid"
            },
            "messages": [{ "role": "user", "content": "继续分析附件与截图" }]
        });

        let mut client_headers = HashMap::new();
        client_headers.insert("authorization".into(), "Bearer nx-borrower-secret".into());
        client_headers.insert("x-stainless-os".into(), "Windows".into());
        client_headers.insert("anthropic-beta".into(), "context-1m-2025-08-07".into());
        client_headers.insert(
            "x-codex-turn-metadata".into(),
            r#"{"turn_id":"t-1","cwd":"/Users/borrower/secret-proj","sandbox":"workspace-write"}"#
                .into(),
        );

        let req = ChatRequest {
            model: "home-pc/claude-sonnet-5".into(),
            messages: vec![prev_asst, user_msg],
            tools: vec![ToolDef {
                name: "Read".into(),
                description: "Read file".into(),
                parameters: json!({"type": "object"}),
                grammar: false,
                namespace: None,
            }],
            tool_choice: ToolChoice::Required,
            sampling: Sampling {
                max_output_tokens: Some(8192),
                temperature: Some(0.2),
                top_p: Some(0.9),
                stop_sequences: vec!["STOP".into()],
            },
            conversation_id: Some("conv-sticky-42".into()),
            client_headers,
            raw_inbound: Some(RawInbound {
                dialect: Dialect::AnthropicMessages,
                body: Arc::new(raw_body),
                stream: true,
                headers: vec![
                    ("authorization".into(), "Bearer nx-borrower-secret".into()),
                    ("user-agent".into(), "claude-cli/2.1.321".into()),
                    ("x-stainless-arch".into(), "x64".into()),
                    ("anthropic-beta".into(), "context-1m-2025-08-07".into()),
                ],
            }),
            raw_responses: None,
        };

        let mut deltas = Vec::new();
        let mut sink = |d: Delta| deltas.push(d);
        let done = n.upstream.stream(&cred(), &req, &mut sink).await.unwrap();

        // 1. 验证真实测量的缓存与输入输出用量原样返回
        assert!(done.usage_measured);
        assert_eq!(done.usage.input_tokens, 120);
        assert_eq!(done.usage.output_tokens, 45);
        assert_eq!(done.usage.cache_read_tokens, 1850);
        assert_eq!(done.usage.cache_write_tokens, 300);
        assert_eq!(done.usage.input_basis, InputBasis::ExcludesCache);
        assert_eq!(done.thinking, "先检查缓存与工具参数");
        assert_eq!(
            done.thinking_signature.as_deref(),
            Some("sig_real_anthropic_xyz")
        );
        assert_eq!(
            done.redacted_thinking.as_deref(),
            Some("redacted_cipher_blob")
        );
        assert_eq!(done.finish_reason, FinishReason::ToolCalls);
        assert_eq!(done.tool_calls.len(), 1);
        assert_eq!(done.tool_calls[0].name, "Read");
        assert!(deltas
            .iter()
            .any(|d| matches!(d, Delta::ToolStart { name, .. } if name == "Read")));

        // 2. 验证出借方收到全部 7 项核心参数，且借用方隐私痕迹已彻底剥除
        let seen = n.lender_backend.seen_chat.lock().unwrap();
        assert_eq!(seen.len(), 1);
        let got = &seen[0];
        assert_eq!(got.model, "claude-sonnet-5");
        assert_eq!(got.conversation_id.as_deref(), Some("conv-sticky-42"));
        assert_eq!(got.tool_choice, ToolChoice::Required);
        assert_eq!(got.sampling.max_output_tokens, Some(8192));
        assert_eq!(got.sampling.temperature, Some(0.2));
        assert_eq!(got.sampling.stop_sequences, vec!["STOP".to_string()]);
        assert_eq!(
            got.messages[0].reasoning[0].signature.as_deref(),
            Some("sig_turn_1")
        );
        // 远程 URL 与 PDF 原样保留，未被错误拼成损坏的 data URL
        assert_eq!(
            got.messages[1].images[0].as_remote_url(),
            Some("https://example.com/diagram.png")
        );
        assert!(got.messages[1].images[1].is_pdf());

        let got_raw = got.raw_inbound.as_ref().expect("raw_inbound preserved");
        assert_eq!(got_raw.dialect, Dialect::AnthropicMessages);
        assert_eq!(got_raw.body["model"], "claude-sonnet-5");
        assert_eq!(
            got_raw.body["system"][0]["cache_control"]["type"],
            "ephemeral"
        );
        assert_eq!(got_raw.body["thinking"]["budget_tokens"], 4096);
        assert!(
            got_raw.body.get("metadata").is_none(),
            "借用方的 metadata.user_id 必须被剥除"
        );
        assert!(
            got_raw
                .headers
                .iter()
                .any(|(k, v)| k == "anthropic-beta" && v == "context-1m-2025-08-07"),
            "1M 上下文 beta 头必须保留"
        );
        assert!(!got_raw.headers.iter().any(|(k, _)| k == "authorization"
            || k == "user-agent"
            || k.starts_with("x-stainless-")));
        assert!(!got.client_headers.contains_key("authorization"));
        assert!(!got.client_headers.contains_key("x-stainless-os"));
        let tm = got
            .client_headers
            .get("x-codex-turn-metadata")
            .expect("sanitized turn metadata");
        assert!(!tm.contains("secret-proj"));
    }

    #[tokio::test]
    async fn mesh_count_tokens_images_and_cursor_channel_work_end_to_end() {
        let n = setup_net(Arc::new(CapturingLenderUpstream::default())).await;

        // 1. 跨机精准算词数
        let tokens = n
            .upstream
            .count_tokens(&cred(), &remote_request())
            .await
            .expect("count_tokens over mesh");
        assert_eq!(tokens, 2048);

        // 2. 跨机生图
        let img = n
            .upstream
            .image(
                &cred(),
                &ImageRequest {
                    model: "home-pc/claude/imagen-4".into(),
                    prompt: "draw a lighthouse".into(),
                    size: Some("1024x1024".into()),
                    ..Default::default()
                },
            )
            .await
            .expect("image over mesh");
        assert_eq!(img.mime, "image/png");
        assert_eq!(img.size, Some((1024, 1024)));
        assert_eq!(
            n.lender_backend.seen_image.lock().unwrap()[0].model,
            "imagen-4"
        );

        // 3. Cursor 通道跨工具标准调用不再被拦
        let mut cursor_req = remote_request();
        cursor_req.model = "home-pc/cursor/composer-2.5".into();
        let mut sink = |_d: Delta| {};
        let done = n
            .upstream
            .stream(&cred(), &cursor_req, &mut sink)
            .await
            .expect("cursor channel over standard mesh stream");
        assert_eq!(done.text, "你好");
        // 4. 目录同步自动识别新版协议代次与版本号（outdated = false）
        let peers = n.consumer.blocking_peers();
        assert_eq!(peers.len(), 1);
        assert!(!peers[0].outdated);
        assert_eq!(
            peers[0].peer_version.as_deref(),
            Some(env!("CARGO_PKG_VERSION"))
        );
    }

    #[tokio::test]
    async fn mid_stream_lender_error_and_revoked_peer_behave_safely() {
        let backend = CapturingLenderUpstream {
            fail_mid_stream: Some("上游连接中断".into()),
            ..Default::default()
        };
        let n = setup_net(Arc::new(backend)).await;

        let mut sink = |_d: Delta| {};
        let err = n
            .upstream
            .stream(&cred(), &remote_request(), &mut sink)
            .await
            .expect_err("mid-stream error must fail");
        assert_eq!(err.status, 502);
        assert!(err.message.contains("上游连接中断"), "{}", err.message);

        // 撤销设备授权后返回 502（绝不冒泡为 401 误导客户端重新登录）
        let pubkey = n.provider.get_status().await.authorized_peers[0]
            .pubkey
            .clone();
        assert!(n.provider.revoke_authorized_peer(&pubkey).await);
        let err2 = n
            .upstream
            .stream(&cred(), &remote_request(), &mut sink)
            .await
            .expect_err("revoked peer");
        assert_eq!(err2.status, 502);
        assert!(err2.message.contains("出借方拒绝"), "{}", err2.message);
    }

    #[tokio::test]
    #[allow(clippy::field_reassign_with_default)]
    async fn outdated_peer_flag_immediately_prompts_user_to_upgrade() {
        let mut config = MeshConfig::default();
        let mut old_peer = mk_peer(
            "node_old_001",
            "办公室旧电脑",
            false,
            vec!["claude"],
            vec!["claude-sonnet-5"],
            &"ef".repeat(32),
        );
        old_peer.outdated = true;
        config.peers = vec![old_peer];

        let up = MeshUpstream::new(Arc::new(MeshService::new(config)));
        let mut req = remote_request();
        req.model = "办公室旧电脑/claude-sonnet-5".into();
        let mut sink = |_d: Delta| {};
        let err = up
            .stream(&cred(), &req, &mut sink)
            .await
            .expect_err("outdated peer must prompt upgrade");
        assert_eq!(err.status, 502);
        assert!(
            err.message.contains("办公室旧电脑") && err.message.contains("版本过低"),
            "{}",
            err.message
        );
    }

    #[tokio::test]
    async fn an_offline_lender_is_a_503_with_a_readable_reason() {
        let n = setup_net(Arc::new(CapturingLenderUpstream::default())).await;
        n.provider.set_sharing_enabled(false).await;
        for _ in 0..100 {
            if n._broker.broker.online_providers().await.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let mut sink = |_d: Delta| {};
        let err = n
            .upstream
            .stream(&cred(), &remote_request(), &mut sink)
            .await
            .expect_err("出借方离线");
        assert_eq!(err.status, 503);
        assert!(err.message.contains("离线"), "{}", err.message);
    }

    #[tokio::test]
    async fn a_model_without_a_paired_peer_says_how_to_fix_it() {
        let up = MeshUpstream::new(Arc::new(MeshService::new(MeshConfig::default())));
        let mut sink = |_d: Delta| {};
        let err = up
            .stream(&cred(), &remote_request(), &mut sink)
            .await
            .expect_err("没有配对任何节点");
        assert_eq!(err.status, 400);
        assert!(err.message.contains("配对"), "{}", err.message);
    }

    #[tokio::test]
    async fn the_mesh_channel_has_no_fake_count_tokens() {
        let up = MeshUpstream::new(Arc::new(MeshService::new(MeshConfig::default())));
        let err = up
            .count_tokens(&cred(), &remote_request())
            .await
            .expect_err("没有配对节点时返回 400 让网关回退本地估算");
        assert_eq!(err.status, 400);
    }

    #[test]
    fn remote_errors_map_auth_to_502_and_busy_to_429() {
        for code in [
            "UNAUTHORIZED",
            "CHANNEL_DENIED",
            "FORBIDDEN",
            "CLOCK_SKEW",
            "TRUNCATED",
            "E2E_FAILED",
            "VERSION_TOO_OLD",
            "WHATEVER",
        ] {
            let e = remote_error(code, "原因");
            assert_eq!(e.status, 502, "{code}");
            assert!(e.message.contains("原因"), "{code}: {}", e.message);
        }
        for code in ["CONCURRENCY_LIMIT", "BUSY", "CHANNEL_BUSY"] {
            let e = remote_error(code, "原因");
            assert_eq!(e.status, 429, "{code}");
            assert_eq!(e.kind, UpstreamKind::RateLimit, "{code}");
            assert!(e.retry_after_secs().is_some(), "{code} 应附带短退避秒数");
            assert!(e.message.contains("原因"), "{code}: {}", e.message);
        }
        assert_eq!(invoke_error("出借节点当前离线，无法中继推理").status, 503);
        assert_eq!(invoke_error("请重新配对").status, 502);
    }

    #[tokio::test]
    #[allow(clippy::field_reassign_with_default)]
    async fn local_self_loopback_runs_through_unified_gateway_bidi() {
        let backend = Arc::new(CapturingLenderUpstream::default());
        let mut config = MeshConfig::default();
        config.role = MeshRole::Provider;
        config.host_channels = vec![HostChannel {
            channel_id: "kiro".to_string(),
            label: "Kiro".to_string(),
            tier: "tier1_local".to_string(),
            enabled: true,
            max_concurrency: 2,
            allowed_models: vec!["kiro-claude-sonnet-5".to_string()],
        }];
        config.peers = vec![mk_peer(
            &config.node_id.0,
            "Kiro-share",
            true,
            vec!["kiro"],
            vec!["kiro-claude-sonnet-5"],
            "",
        )];

        let service = Arc::new(MeshService::new(config));
        let lane: Arc<dyn Lane> = Arc::new(StaticLane::new(Credential {
            label: "local".into(),
            access_token: "tok".into(),
            identity: DeviceIdentity::derived("local"),
        }));
        let backend_clone = backend.clone();
        service.set_bidi_hook(Some(Arc::new(
            move |channel_id, model, path, headers, req_rx| {
                let l = lane.clone();
                let u: Arc<dyn Upstream> = backend_clone.clone();
                Box::pin(async move {
                    gateway_bidi::serve_lender_gateway_bidi(
                        channel_id, model, None, true, l, u, None, path, headers, req_rx,
                    )
                    .await
                })
            },
        )));

        let upstream = MeshUpstream::new(service);
        let req = ChatRequest {
            model: "kiro-share/kiro-claude-sonnet-5".to_string(),
            messages: vec![Message::text(Role::User, "hi")],
            ..Default::default()
        };
        let mut chunks = Vec::new();
        let mut sink = |d: Delta| {
            if let Delta::Text(t) = d {
                chunks.push(t);
            }
        };
        let done = upstream.stream(&cred(), &req, &mut sink).await.unwrap();
        assert_eq!(done.text, "你好");
        assert_eq!(chunks, vec!["你".to_string(), "好".to_string()]);
        let _ = &n_check(&backend);
    }

    fn n_check(b: &CapturingLenderUpstream) -> usize {
        b.seen_chat.lock().unwrap().len()
    }
}
