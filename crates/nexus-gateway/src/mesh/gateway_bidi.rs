//! 全平台统一的 Mesh 端到端加密网关流（聊天流、`count_tokens`、生图）与借用方身份清洗。
//!
//! 除 Cursor IDE 自有面板走 Connect-RPC 二进制流、ChatGPT `/v1/responses` 直通走 `codex_bidi` 外，
//! 网关支持的全部上游平台（Claude、ChatGPT、Antigravity、Kiro、Grok、ZCode、Qoder、Gemini Web、
//! 豆包、WorkBuddy、自定义供应商、Cursor 生图等）与全部入站协议（OpenAI Chat、OpenAI Responses、
//! Anthropic Messages、Google Gemini `/v1beta`、Ollama `/api/*`、OpenAI Images）均经此模块走
//! `Noise_X` `SealedStream` 全双工加密流无损转发：
//! - 完整保留 `raw_inbound`（如 Anthropic `cache_control` 缓存断点、`[1m]` 请求头、结构化输出、思考预算）、
//!   多轮 `thinking` 签名与 `redacted_thinking`、`conversation_id`、`tool_choice`、`sampling`、
//!   远程图片 URL 与 PDF 附件；
//! - 在借用端出站与出借端入站做双重隐私/身份清洗，剥除借用方本机密钥、代理头、工作区路径、Git 信息与
//!   客户端设备号（如 `metadata.user_id`、`x-stainless-*`、`x-codex-installation-id`）；
//! - 原样回传流式增量与出借端真实测量的 `Usage`（含输入、输出、缓存读写与推理 token），杜绝慢网丢字与估算失真。

use crate::error::{UpstreamError, UpstreamKind};
use crate::images::{GeneratedImage, ImageRequest};
use crate::inbound::Dialect;
use crate::lane::{Lane, Outcome};
use crate::ledger::{Ledger, LentOutcome};
use crate::normalized::{
    ChatRequest, Completion, Delta, FinishReason, ImageInput, InputBasis, Message, RawInbound,
    Reasoning, Role, Sampling, ToolCall, ToolChoice, ToolDef, ToolResult, Usage,
};
use crate::pricing;
use crate::upstream::{DeltaSink, Upstream};
use bytes::Bytes;
use nexus_mesh::tunnel::{BidiUpstreamResponse, ConsumerBidiEvent};
use nexus_mesh::MeshService;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::mpsc;

pub const PATH_MESH_STREAM: &str = "/v1/mesh/stream";
pub const PATH_MESH_COUNT_TOKENS: &str = "/v1/mesh/count_tokens";
pub const PATH_MESH_IMAGES: &str = "/v1/mesh/images";

const MAX_LENDER_ATTEMPTS: usize = 3;

/// 判断一条路径是否属于网关统一标准加密流端点。
pub fn is_gateway_mesh_path(path: &str) -> bool {
    let clean = path.split('?').next().unwrap_or(path).trim_end_matches('/');
    matches!(
        clean,
        PATH_MESH_STREAM | PATH_MESH_COUNT_TOKENS | PATH_MESH_IMAGES
    )
}

/// 判断对端返回的错误是否说明远端节点版本过低、尚未升级到统一加密流协议。
pub fn is_outdated_peer_error(code: &str, message: &str) -> bool {
    code == "OUTDATED_PEER"
        || code == "VERSION_TOO_OLD"
        || message.contains("不支持原生二进制全双工 RPC")
        || message.contains("未知的 Codex Mesh 端点")
        || message.contains("原生 RPC 中继尚未就绪")
        || message.contains("本机原生 RPC 钩子尚未就绪")
        || message.contains("用旧版本配对")
}

/// 生成提示用户升级远端设备的明确报错。
pub fn outdated_peer_upstream_error(peer_name: &str) -> UpstreamError {
    let name = peer_name.trim();
    let target = if name.is_empty() {
        "远端共享设备".to_string()
    } else {
        format!("远端设备「{name}」")
    };
    UpstreamError::new(
        UpstreamKind::Upstream,
        502,
        format!("{target}的 Nexus 版本过低，请将该设备升级到最新版后再使用共享通道。"),
    )
}

// ============================================================================
// 借用方隐私与身份痕迹双重清洗
// ============================================================================

fn is_stripped_header(key_lower: &str) -> bool {
    key_lower.starts_with("x-forwarded-")
        || key_lower.starts_with("cf-")
        || key_lower.starts_with("x-stainless-")
        || matches!(
            key_lower,
            "authorization"
                | "proxy-authorization"
                | "x-api-key"
                | "x-goog-api-key"
                | "cookie"
                | "set-cookie"
                | "host"
                | "content-length"
                | "transfer-encoding"
                | "connection"
                | "upgrade"
                | "user-agent"
                | "originator"
                | "version"
                | "chatgpt-account-id"
                | "x-codex-installation-id"
                | "x-codex-turn-state"
                | "x-real-ip"
                | "forwarded"
                | "via"
                | "x-request-id"
                | "x-amzn-trace-id"
                | "x-app"
                | "anthropic-dangerous-direct-browser-access"
                | "anthropic-dispatch-id"
        )
}

fn sanitize_header_pairs(headers: &[(String, String)]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (k, v) in headers {
        let kl = k.trim().to_ascii_lowercase();
        let vt = v.trim();
        if kl.is_empty() || vt.is_empty() || is_stripped_header(&kl) {
            continue;
        }
        if kl == "x-codex-turn-metadata" {
            if let Some(clean) = super::codex_bidi::sanitize_turn_metadata_json(vt) {
                out.push((kl, clean));
            }
            continue;
        }
        out.push((kl, vt.to_string()));
    }
    out
}

fn sanitize_header_map(headers: &HashMap<String, String>) -> HashMap<String, String> {
    let pairs: Vec<(String, String)> = headers
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    sanitize_header_pairs(&pairs).into_iter().collect()
}

/// 清洗原始请求 JSON 体中的借用方个人/机器标识，同时保留 `cache_control`、`thinking`、
/// `tools`、`system`、`generationConfig` 等全部业务与计费缓存字段。
pub fn sanitize_inbound_body(raw: &Value, effective_model: &str) -> Value {
    let (_, mut cleaned) = super::codex_bidi::sanitize_borrower_codex_request(&[], raw);
    if let Value::Object(ref mut root) = cleaned {
        if !effective_model.is_empty() {
            root.insert(
                "model".to_string(),
                Value::String(effective_model.to_string()),
            );
        }
        // 剥除 Claude Code / SDK 附带的借用方本机 device_id + account_uuid（`metadata.user_id`）。
        // 出借端若是 Claude OAuth 通道会按出借方账号重新派生 user_id；若是第三方供应商通道，剥除后可防借用方身份外泄。
        if let Some(Value::Object(meta)) = root.get_mut("metadata") {
            meta.remove("user_id");
            if meta.is_empty() {
                root.remove("metadata");
            }
        }
    }
    cleaned
}

fn filter_relayed_response_headers(headers: Vec<(String, String)>) -> Vec<(String, String)> {
    headers
        .into_iter()
        .filter(|(k, v)| {
            let kl = k.trim().to_ascii_lowercase();
            !v.trim().is_empty()
                && kl != crate::codex::protocol::TURN_STATE_HEADER
                && kl != "content-type"
                && kl != "content-length"
                && kl != "transfer-encoding"
                && kl != "set-cookie"
                && (kl.starts_with("x-codex-")
                    || kl.starts_with("anthropic-ratelimit-")
                    || kl == "retry-after")
        })
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect()
}

// ============================================================================
// 无损传输载荷定义（Wire DTO）
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum WireRole {
    System,
    User,
    Assistant,
    Tool,
}

impl From<Role> for WireRole {
    fn from(r: Role) -> Self {
        match r {
            Role::System => Self::System,
            Role::User => Self::User,
            Role::Assistant => Self::Assistant,
            Role::Tool => Self::Tool,
        }
    }
}

impl From<WireRole> for Role {
    fn from(r: WireRole) -> Self {
        match r {
            WireRole::System => Self::System,
            WireRole::User => Self::User,
            WireRole::Assistant => Self::Assistant,
            WireRole::Tool => Self::Tool,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WireImageInput {
    data: String,
    mime_type: String,
}

impl From<&ImageInput> for WireImageInput {
    fn from(i: &ImageInput) -> Self {
        Self {
            data: i.data.clone(),
            mime_type: i.mime_type.clone(),
        }
    }
}

impl From<WireImageInput> for ImageInput {
    fn from(i: WireImageInput) -> Self {
        Self {
            data: i.data,
            mime_type: i.mime_type,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WireToolCall {
    id: String,
    name: String,
    arguments: String,
}

impl From<&ToolCall> for WireToolCall {
    fn from(t: &ToolCall) -> Self {
        Self {
            id: t.id.clone(),
            name: t.name.clone(),
            arguments: t.arguments.clone(),
        }
    }
}

impl From<WireToolCall> for ToolCall {
    fn from(t: WireToolCall) -> Self {
        Self {
            id: t.id,
            name: t.name,
            arguments: t.arguments,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WireToolResult {
    tool_call_id: String,
    tool_name: String,
    text: String,
    #[serde(default)]
    is_error: bool,
    #[serde(default)]
    images: Vec<WireImageInput>,
}

impl From<&ToolResult> for WireToolResult {
    fn from(r: &ToolResult) -> Self {
        Self {
            tool_call_id: r.tool_call_id.clone(),
            tool_name: r.tool_name.clone(),
            text: r.text.clone(),
            is_error: r.is_error,
            images: r.images.iter().map(WireImageInput::from).collect(),
        }
    }
}

impl From<WireToolResult> for ToolResult {
    fn from(r: WireToolResult) -> Self {
        Self {
            tool_call_id: r.tool_call_id,
            tool_name: r.tool_name,
            text: r.text,
            is_error: r.is_error,
            images: r.images.into_iter().map(ImageInput::from).collect(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WireReasoning {
    text: String,
    #[serde(default)]
    signature: Option<String>,
    #[serde(default)]
    redacted: Option<String>,
}

impl From<&Reasoning> for WireReasoning {
    fn from(r: &Reasoning) -> Self {
        Self {
            text: r.text.clone(),
            signature: r.signature.clone(),
            redacted: r.redacted.clone(),
        }
    }
}

impl From<WireReasoning> for Reasoning {
    fn from(r: WireReasoning) -> Self {
        Self {
            text: r.text,
            signature: r.signature,
            redacted: r.redacted,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WireMessage {
    role: WireRole,
    text: String,
    #[serde(default)]
    images: Vec<WireImageInput>,
    #[serde(default)]
    tool_calls: Vec<WireToolCall>,
    #[serde(default)]
    tool_results: Vec<WireToolResult>,
    #[serde(default)]
    reasoning: Vec<WireReasoning>,
}

impl From<&Message> for WireMessage {
    fn from(m: &Message) -> Self {
        Self {
            role: m.role.into(),
            text: m.text.clone(),
            images: m.images.iter().map(WireImageInput::from).collect(),
            tool_calls: m.tool_calls.iter().map(WireToolCall::from).collect(),
            tool_results: m.tool_results.iter().map(WireToolResult::from).collect(),
            reasoning: m.reasoning.iter().map(WireReasoning::from).collect(),
        }
    }
}

impl From<WireMessage> for Message {
    fn from(m: WireMessage) -> Self {
        Self {
            role: m.role.into(),
            text: m.text,
            images: m.images.into_iter().map(ImageInput::from).collect(),
            tool_calls: m.tool_calls.into_iter().map(ToolCall::from).collect(),
            tool_results: m.tool_results.into_iter().map(ToolResult::from).collect(),
            reasoning: m.reasoning.into_iter().map(Reasoning::from).collect(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WireToolDef {
    name: String,
    description: String,
    parameters: Value,
    #[serde(default)]
    grammar: bool,
    #[serde(default)]
    namespace: Option<String>,
}

impl From<&ToolDef> for WireToolDef {
    fn from(t: &ToolDef) -> Self {
        Self {
            name: t.name.clone(),
            description: t.description.clone(),
            parameters: t.parameters.clone(),
            grammar: t.grammar,
            namespace: t.namespace.clone(),
        }
    }
}

impl From<WireToolDef> for ToolDef {
    fn from(t: WireToolDef) -> Self {
        Self {
            name: t.name,
            description: t.description,
            parameters: t.parameters,
            grammar: t.grammar,
            namespace: t.namespace,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(tag = "kind", content = "name", rename_all = "snake_case")]
enum WireToolChoice {
    #[default]
    Auto,
    None,
    Required,
    Tool(String),
}

impl From<&ToolChoice> for WireToolChoice {
    fn from(tc: &ToolChoice) -> Self {
        match tc {
            ToolChoice::Auto => Self::Auto,
            ToolChoice::None => Self::None,
            ToolChoice::Required => Self::Required,
            ToolChoice::Tool(s) => Self::Tool(s.clone()),
        }
    }
}

impl From<WireToolChoice> for ToolChoice {
    fn from(tc: WireToolChoice) -> Self {
        match tc {
            WireToolChoice::Auto => Self::Auto,
            WireToolChoice::None => Self::None,
            WireToolChoice::Required => Self::Required,
            WireToolChoice::Tool(s) => Self::Tool(s),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct WireSampling {
    #[serde(default)]
    max_output_tokens: Option<u32>,
    #[serde(default)]
    temperature: Option<f32>,
    #[serde(default)]
    top_p: Option<f32>,
    #[serde(default)]
    stop_sequences: Vec<String>,
}

impl From<&Sampling> for WireSampling {
    fn from(s: &Sampling) -> Self {
        Self {
            max_output_tokens: s.max_output_tokens,
            temperature: s.temperature,
            top_p: s.top_p,
            stop_sequences: s.stop_sequences.clone(),
        }
    }
}

impl From<WireSampling> for Sampling {
    fn from(s: WireSampling) -> Self {
        Self {
            max_output_tokens: s.max_output_tokens,
            temperature: s.temperature,
            top_p: s.top_p,
            stop_sequences: s.stop_sequences,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum WireDialect {
    OpenAiChat,
    AnthropicMessages,
    OpenAiResponses,
    GoogleGemini,
}

impl From<Dialect> for WireDialect {
    fn from(d: Dialect) -> Self {
        match d {
            Dialect::OpenAiChat => Self::OpenAiChat,
            Dialect::AnthropicMessages => Self::AnthropicMessages,
            Dialect::OpenAiResponses => Self::OpenAiResponses,
            Dialect::GoogleGemini => Self::GoogleGemini,
        }
    }
}

impl From<WireDialect> for Dialect {
    fn from(d: WireDialect) -> Self {
        match d {
            WireDialect::OpenAiChat => Self::OpenAiChat,
            WireDialect::AnthropicMessages => Self::AnthropicMessages,
            WireDialect::OpenAiResponses => Self::OpenAiResponses,
            WireDialect::GoogleGemini => Self::GoogleGemini,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WireRawInbound {
    dialect: WireDialect,
    body: Value,
    stream: bool,
    #[serde(default)]
    headers: Vec<(String, String)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireChatRequest {
    model: String,
    messages: Vec<WireMessage>,
    #[serde(default)]
    tools: Vec<WireToolDef>,
    #[serde(default)]
    tool_choice: WireToolChoice,
    #[serde(default)]
    sampling: WireSampling,
    #[serde(default)]
    conversation_id: Option<String>,
    #[serde(default)]
    client_headers: HashMap<String, String>,
    #[serde(default)]
    raw_inbound: Option<WireRawInbound>,
    #[serde(default)]
    raw_responses: Option<Value>,
}

impl WireChatRequest {
    pub fn from_chat_request(req: &ChatRequest, sub_model: &str) -> Self {
        let clean_client_headers = sanitize_header_map(&req.client_headers);
        let raw_inbound = req.raw_inbound.as_ref().map(|raw| WireRawInbound {
            dialect: raw.dialect.into(),
            body: sanitize_inbound_body(&raw.body, sub_model),
            stream: raw.stream,
            headers: sanitize_header_pairs(&raw.headers),
        });
        let raw_responses = req
            .raw_responses
            .as_ref()
            .map(|r| sanitize_inbound_body(r, sub_model));
        Self {
            model: sub_model.to_string(),
            messages: req.messages.iter().map(WireMessage::from).collect(),
            tools: req.tools.iter().map(WireToolDef::from).collect(),
            tool_choice: WireToolChoice::from(&req.tool_choice),
            sampling: WireSampling::from(&req.sampling),
            conversation_id: req.conversation_id.clone(),
            client_headers: clean_client_headers,
            raw_inbound,
            raw_responses,
        }
    }

    pub fn into_sanitized_chat_request(
        self,
        effective_model: &str,
        extra_headers: &[(String, String)],
    ) -> ChatRequest {
        let mut client_headers = sanitize_header_map(&self.client_headers);
        for (k, v) in sanitize_header_pairs(extra_headers) {
            client_headers.entry(k).or_insert(v);
        }
        let raw_inbound = self.raw_inbound.map(|raw| RawInbound {
            dialect: raw.dialect.into(),
            body: Arc::new(sanitize_inbound_body(&raw.body, effective_model)),
            stream: raw.stream,
            headers: sanitize_header_pairs(&raw.headers),
        });
        let raw_responses = self
            .raw_responses
            .map(|r| Arc::new(sanitize_inbound_body(&r, effective_model)));
        ChatRequest {
            model: effective_model.to_string(),
            messages: self.messages.into_iter().map(Message::from).collect(),
            tools: self.tools.into_iter().map(ToolDef::from).collect(),
            tool_choice: self.tool_choice.into(),
            sampling: self.sampling.into(),
            conversation_id: self.conversation_id,
            raw_responses,
            client_headers,
            raw_inbound,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
enum WireInputBasis {
    #[default]
    Unspecified,
    IncludesCache,
    ExcludesCache,
}

impl From<InputBasis> for WireInputBasis {
    fn from(b: InputBasis) -> Self {
        match b {
            InputBasis::Unspecified => Self::Unspecified,
            InputBasis::IncludesCache => Self::IncludesCache,
            InputBasis::ExcludesCache => Self::ExcludesCache,
        }
    }
}

impl From<WireInputBasis> for InputBasis {
    fn from(b: WireInputBasis) -> Self {
        match b {
            WireInputBasis::Unspecified => Self::Unspecified,
            WireInputBasis::IncludesCache => Self::IncludesCache,
            WireInputBasis::ExcludesCache => Self::ExcludesCache,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct WireUsage {
    input_tokens: u32,
    output_tokens: u32,
    #[serde(default)]
    cache_read_tokens: u32,
    #[serde(default)]
    cache_write_tokens: u32,
    #[serde(default)]
    reasoning_tokens: u32,
    #[serde(default)]
    input_basis: WireInputBasis,
}

impl From<Usage> for WireUsage {
    fn from(u: Usage) -> Self {
        Self {
            input_tokens: u.input_tokens,
            output_tokens: u.output_tokens,
            cache_read_tokens: u.cache_read_tokens,
            cache_write_tokens: u.cache_write_tokens,
            reasoning_tokens: u.reasoning_tokens,
            input_basis: u.input_basis.into(),
        }
    }
}

impl From<WireUsage> for Usage {
    fn from(u: WireUsage) -> Self {
        Self {
            input_tokens: u.input_tokens,
            output_tokens: u.output_tokens,
            cache_read_tokens: u.cache_read_tokens,
            cache_write_tokens: u.cache_write_tokens,
            reasoning_tokens: u.reasoning_tokens,
            input_basis: u.input_basis.into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
enum WireDelta {
    Text(String),
    Thinking(String),
    ToolStart {
        block_index: usize,
        id: String,
        name: String,
    },
    ToolArguments {
        block_index: usize,
        fragment: String,
    },
    Raw {
        event: String,
        data: String,
    },
    Headers(Vec<(String, String)>),
    ThinkingSignature(String),
    RedactedThinking(String),
}

impl From<Delta> for WireDelta {
    fn from(d: Delta) -> Self {
        match d {
            Delta::Text(s) => Self::Text(s),
            Delta::Thinking(s) => Self::Thinking(s),
            Delta::ToolStart {
                block_index,
                id,
                name,
            } => Self::ToolStart {
                block_index,
                id,
                name,
            },
            Delta::ToolArguments {
                block_index,
                fragment,
            } => Self::ToolArguments {
                block_index,
                fragment,
            },
            Delta::Raw { event, data } => Self::Raw { event, data },
            Delta::Headers(h) => Self::Headers(filter_relayed_response_headers(h)),
            Delta::ThinkingSignature(s) => Self::ThinkingSignature(s),
            Delta::RedactedThinking(s) => Self::RedactedThinking(s),
        }
    }
}

impl From<WireDelta> for Delta {
    fn from(d: WireDelta) -> Self {
        match d {
            WireDelta::Text(s) => Self::Text(s),
            WireDelta::Thinking(s) => Self::Thinking(s),
            WireDelta::ToolStart {
                block_index,
                id,
                name,
            } => Self::ToolStart {
                block_index,
                id,
                name,
            },
            WireDelta::ToolArguments {
                block_index,
                fragment,
            } => Self::ToolArguments {
                block_index,
                fragment,
            },
            WireDelta::Raw { event, data } => Self::Raw { event, data },
            WireDelta::Headers(h) => Self::Headers(h),
            WireDelta::ThinkingSignature(s) => Self::ThinkingSignature(s),
            WireDelta::RedactedThinking(s) => Self::RedactedThinking(s),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WireCompletion {
    text: String,
    thinking: String,
    #[serde(default)]
    tool_calls: Vec<WireToolCall>,
    finish_reason: String,
    usage: WireUsage,
    usage_measured: bool,
    #[serde(default)]
    routed_model: Option<String>,
    #[serde(default)]
    raw_response: Option<Value>,
    #[serde(default)]
    thinking_signature: Option<String>,
    #[serde(default)]
    redacted_thinking: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "frame", content = "payload", rename_all = "snake_case")]
enum WireStreamEvent {
    Delta(WireDelta),
    Done(Box<WireCompletion>),
    Error {
        status: u16,
        kind: String,
        message: String,
        #[serde(default)]
        reset_at_ms: Option<i64>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WireCountTokensResponse {
    input_tokens: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WireImageRequest {
    model: String,
    prompt: String,
    #[serde(default)]
    size: Option<String>,
    #[serde(default)]
    quality: Option<String>,
    #[serde(default)]
    background: Option<String>,
    #[serde(default)]
    output_format: Option<String>,
    #[serde(default)]
    references: Vec<String>,
    #[serde(default)]
    mask: Option<String>,
}

impl WireImageRequest {
    fn from_image_request(req: &ImageRequest, sub_model: &str) -> Self {
        Self {
            model: sub_model.to_string(),
            prompt: req.prompt.clone(),
            size: req.size.clone(),
            quality: req.quality.clone(),
            background: req.background.clone(),
            output_format: req.output_format.clone(),
            references: req.references.clone(),
            mask: req.mask.clone(),
        }
    }

    fn into_image_request(self, effective_model: &str) -> ImageRequest {
        ImageRequest {
            model: effective_model.to_string(),
            prompt: self.prompt,
            size: self.size,
            quality: self.quality,
            background: self.background,
            output_format: self.output_format,
            references: self.references,
            mask: self.mask,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WireGeneratedImage {
    b64: String,
    mime: String,
    #[serde(default)]
    size: Option<(u32, u32)>,
    #[serde(default)]
    revised_prompt: Option<String>,
}

impl From<GeneratedImage> for WireGeneratedImage {
    fn from(img: GeneratedImage) -> Self {
        Self {
            b64: img.b64,
            mime: img.mime,
            size: img.size,
            revised_prompt: img.revised_prompt,
        }
    }
}

impl From<WireGeneratedImage> for GeneratedImage {
    fn from(img: WireGeneratedImage) -> Self {
        Self {
            b64: img.b64,
            mime: img.mime,
            size: img.size,
            revised_prompt: img.revised_prompt,
        }
    }
}

// ============================================================================
// 出借方（Lender）侧执行器
// ============================================================================

fn error_bidi_response(e: &UpstreamError) -> BidiUpstreamResponse {
    let mut headers = vec![("content-type".to_string(), "application/json".to_string())];
    if let Some(secs) = e.retry_after_secs() {
        headers.push(("retry-after".to_string(), secs.to_string()));
    }
    let mut err_obj = Map::new();
    err_obj.insert("message".into(), Value::String(e.message.clone()));
    err_obj.insert("type".into(), Value::String(e.kind.as_str().to_string()));
    err_obj.insert("code".into(), Value::String(e.kind.as_str().to_string()));
    if let Some(reset_ms) = e.reset_at_ms {
        err_obj.insert("reset_at_ms".into(), serde_json::json!(reset_ms));
    }
    let payload = serde_json::json!({ "error": Value::Object(err_obj) });
    let (tx, rx) = mpsc::channel(1);
    let _ = tx.try_send(Ok(Bytes::from(payload.to_string())));
    BidiUpstreamResponse {
        status: e.status,
        headers,
        body_rx: rx,
    }
}

fn parse_finish_reason(s: &str) -> FinishReason {
    match s {
        "length" | "max_tokens" => FinishReason::Length,
        "tool_calls" | "tool_use" => FinishReason::ToolCalls,
        "content_filter" => FinishReason::ContentFilter,
        "error" => FinishReason::Error,
        _ => FinishReason::Stop,
    }
}

fn map_upstream_kind(kind_str: &str, status: u16) -> (UpstreamKind, u16) {
    // 出借方账号 401 / 403 不能原样冒泡成借用方的 401，防止借用方客户端误以为本机网关鉴权失效
    if status == 401 || status == 403 || kind_str == "auth" || kind_str == "forbidden" {
        (UpstreamKind::Upstream, 502)
    } else if status == 429 || kind_str == "rate_limit" {
        (UpstreamKind::RateLimit, 429)
    } else if status == 402 || kind_str == "quota" {
        (UpstreamKind::Quota, 402)
    } else if status == 404 || kind_str == "model_unsupported" {
        (UpstreamKind::ModelUnsupported, 404)
    } else if matches!(status, 400 | 413 | 422) || kind_str == "bad_request" {
        (UpstreamKind::BadRequest, status.clamp(400, 499))
    } else if status == 504 || kind_str == "timeout" {
        (UpstreamKind::Timeout, 504)
    } else if status == 499 || kind_str == "canceled" {
        (UpstreamKind::Canceled, 499)
    } else {
        (
            UpstreamKind::Upstream,
            if (400..600).contains(&status) {
                status
            } else {
                502
            },
        )
    }
}

fn parse_error_response(status: u16, headers: &[(String, String)], body: &[u8]) -> UpstreamError {
    let text = String::from_utf8_lossy(body);
    let parsed = serde_json::from_slice::<Value>(body).ok();
    let err_obj = parsed.as_ref().and_then(|v| v.get("error").or(Some(v)));
    let raw_msg = err_obj
        .and_then(|o| o.get("message"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                format!("Mesh 对端返回 HTTP {status}")
            } else {
                trimmed.chars().take(300).collect()
            }
        });
    let kind_str = err_obj
        .and_then(|o| o.get("type").or_else(|| o.get("code")))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let reset_at_ms = err_obj
        .and_then(|o| o.get("reset_at_ms"))
        .and_then(Value::as_i64)
        .or_else(|| {
            headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("retry-after"))
                .and_then(|(_, v)| v.trim().parse::<u64>().ok())
                .map(|secs| crate::ledger::now_ms() + (secs as i64) * 1000)
        });

    let (kind, out_status) = map_upstream_kind(&kind_str, status);
    let out_msg = if status == 401 || status == 403 || kind_str == "auth" || kind_str == "forbidden"
    {
        format!("Mesh 出借方账号不可用：{raw_msg}")
    } else {
        raw_msg
    };

    let mut err = UpstreamError::new(kind, out_status, out_msg);
    if let Some(reset) = reset_at_ms {
        err = err.with_reset_at_ms(reset);
    }
    err
}

async fn read_bounded_body(req_rx: &mut mpsc::Receiver<Bytes>) -> Result<Vec<u8>, UpstreamError> {
    let mut raw_bytes = Vec::new();
    while let Some(chunk) = req_rx.recv().await {
        if raw_bytes.len().saturating_add(chunk.len()) > crate::server::MAX_BODY_BYTES {
            return Err(UpstreamError::new(
                UpstreamKind::BadRequest,
                413,
                format!(
                    "请求体超过最大安全上限（{} MiB）",
                    crate::server::MAX_BODY_BYTES / 1024 / 1024
                ),
            ));
        }
        raw_bytes.extend_from_slice(&chunk);
    }
    Ok(raw_bytes)
}

/// 出借方统一处理 `/v1/mesh/stream`、`/v1/mesh/count_tokens` 与 `/v1/mesh/images`。
#[allow(clippy::too_many_arguments)]
pub async fn serve_lender_gateway_bidi(
    channel_id: String,
    effective_model: String,
    chat_unavailable_reason: Option<&'static str>,
    media_ready: bool,
    lane: Arc<dyn Lane>,
    upstream: Arc<dyn Upstream>,
    ledger: Option<Arc<Ledger>>,
    path: String,
    headers: Vec<(String, String)>,
    mut req_rx: mpsc::Receiver<Bytes>,
) -> Result<BidiUpstreamResponse, String> {
    let raw_bytes = match read_bounded_body(&mut req_rx).await {
        Ok(b) => b,
        Err(err) => return Ok(error_bidi_response(&err)),
    };

    let clean_path = path
        .split('?')
        .next()
        .unwrap_or(&path)
        .trim_end_matches('/');

    match clean_path {
        PATH_MESH_STREAM => {
            if let Some(reason) = chat_unavailable_reason {
                let err = UpstreamError::new(UpstreamKind::Upstream, 503, reason);
                return Ok(error_bidi_response(&err));
            }
            let wire_req: WireChatRequest = match serde_json::from_slice(&raw_bytes) {
                Ok(v) => v,
                Err(e) => {
                    let err = UpstreamError::new(
                        UpstreamKind::BadRequest,
                        400,
                        format!("无效的聊天请求体：{e}"),
                    );
                    return Ok(error_bidi_response(&err));
                }
            };
            let model_name = if effective_model.trim().is_empty() || effective_model.trim() == "*" {
                wire_req.model.trim().to_string()
            } else {
                effective_model
            };
            let chat_req = wire_req.into_sanitized_chat_request(&model_name, &headers);
            serve_lender_chat_stream(channel_id, model_name, lane, upstream, ledger, chat_req).await
        }
        PATH_MESH_COUNT_TOKENS => {
            if let Some(reason) = chat_unavailable_reason {
                let err = UpstreamError::new(UpstreamKind::Upstream, 503, reason);
                return Ok(error_bidi_response(&err));
            }
            let wire_req: WireChatRequest = match serde_json::from_slice(&raw_bytes) {
                Ok(v) => v,
                Err(e) => {
                    let err = UpstreamError::new(
                        UpstreamKind::BadRequest,
                        400,
                        format!("无效的 count_tokens 请求体：{e}"),
                    );
                    return Ok(error_bidi_response(&err));
                }
            };
            let model_name = if effective_model.trim().is_empty() || effective_model.trim() == "*" {
                wire_req.model.trim().to_string()
            } else {
                effective_model
            };
            let chat_req = wire_req.into_sanitized_chat_request(&model_name, &headers);
            serve_lender_count_tokens(model_name, lane, upstream, chat_req).await
        }
        PATH_MESH_IMAGES => {
            if !media_ready {
                let err = UpstreamError::new(
                    UpstreamKind::BadRequest,
                    400,
                    format!("出借方通道 [{channel_id}] 当前没有可用于生图的账号"),
                );
                return Ok(error_bidi_response(&err));
            }
            let wire_req: WireImageRequest = match serde_json::from_slice(&raw_bytes) {
                Ok(v) => v,
                Err(e) => {
                    let err = UpstreamError::new(
                        UpstreamKind::BadRequest,
                        400,
                        format!("无效的生图请求体：{e}"),
                    );
                    return Ok(error_bidi_response(&err));
                }
            };
            let model_name = if effective_model.trim().is_empty() || effective_model.trim() == "*" {
                wire_req.model.trim().to_string()
            } else {
                effective_model
            };
            let img_req = wire_req.into_image_request(&model_name);
            serve_lender_image(channel_id, model_name, lane, upstream, ledger, img_req).await
        }
        _ => {
            let err = UpstreamError::new(
                UpstreamKind::BadRequest,
                404,
                format!("未知的 Mesh 网关端点：{path}"),
            );
            Ok(error_bidi_response(&err))
        }
    }
}

async fn serve_lender_chat_stream(
    channel_id: String,
    effective_model: String,
    lane: Arc<dyn Lane>,
    upstream: Arc<dyn Upstream>,
    ledger: Option<Arc<Ledger>>,
    chat_req: ChatRequest,
) -> Result<BidiUpstreamResponse, String> {
    let (head_tx, head_rx) = tokio::sync::oneshot::channel::<BidiUpstreamResponse>();

    tokio::spawn(async move {
        let mut head_tx = Some(head_tx);
        let mut last_err: Option<UpstreamError> = None;
        let mut tried: Vec<String> = Vec::new();
        let switch_on_upstream = lane.switch_helps_on_upstream_error();

        for attempt in 1..=MAX_LENDER_ATTEMPTS {
            let cred = match lane.acquire(&effective_model).await {
                Ok(c) => c,
                Err(e) => {
                    let final_err = last_err.unwrap_or(e);
                    if let Some(tx) = head_tx.take() {
                        let _ = tx.send(error_bidi_response(&final_err));
                    }
                    return;
                }
            };
            if let (Some(prev), true) = (&last_err, tried.contains(&cred.label)) {
                if let Some(tx) = head_tx.take() {
                    let _ = tx.send(error_bidi_response(prev));
                }
                return;
            }
            tried.push(cred.label.clone());

            let (unb_tx, mut unb_rx) = mpsc::unbounded_channel::<Result<Bytes, String>>();
            let (body_tx, body_rx) = mpsc::channel::<Result<Bytes, String>>(256);
            let mut body_rx_slot = Some(body_rx);
            let mut pending_headers: Vec<(String, String)> = Vec::new();
            let mut head_sent = false;
            let mut content_emitted = false;

            let body_tx_for_disconnect = body_tx.clone();
            let pump_handle = tokio::spawn(async move {
                while let Some(item) = unb_rx.recv().await {
                    if body_tx.send(item).await.is_err() {
                        break;
                    }
                }
            });

            let started = Instant::now();
            let stream_res = {
                let mut sink = |d: Delta| {
                    if matches!(d, Delta::Headers(_)) {
                        if let Delta::Headers(h) = d {
                            let filtered = filter_relayed_response_headers(h);
                            if !head_sent {
                                pending_headers = filtered.clone();
                            }
                            if !filtered.is_empty() {
                                if let Ok(mut line) = serde_json::to_vec(&WireStreamEvent::Delta(
                                    WireDelta::Headers(filtered),
                                )) {
                                    line.push(b'\n');
                                    let _ = unb_tx.send(Ok(Bytes::from(line)));
                                }
                            }
                        }
                        return;
                    }

                    if !matches!(d, Delta::ThinkingSignature(_)) {
                        content_emitted = true;
                    }

                    if !head_sent {
                        head_sent = true;
                        if let (Some(tx), Some(rx)) = (head_tx.take(), body_rx_slot.take()) {
                            let mut hdrs = vec![
                                (
                                    "content-type".to_string(),
                                    "application/x-ndjson".to_string(),
                                ),
                                ("cache-control".to_string(), "no-cache".to_string()),
                            ];
                            hdrs.append(&mut pending_headers);
                            let _ = tx.send(BidiUpstreamResponse {
                                status: 200,
                                headers: hdrs,
                                body_rx: rx,
                            });
                        }
                    }

                    if let Ok(mut line) =
                        serde_json::to_vec(&WireStreamEvent::Delta(WireDelta::from(d)))
                    {
                        line.push(b'\n');
                        let _ = unb_tx.send(Ok(Bytes::from(line)));
                    }
                };

                tokio::select! {
                    r = upstream.stream(&cred, &chat_req, &mut sink) => Some(r),
                    _ = body_tx_for_disconnect.closed() => None,
                }
            };

            let Some(result) = stream_res else {
                let cancel_err =
                    UpstreamError::new(UpstreamKind::Canceled, 499, "Mesh 借用方中途断开连接");
                lane.report(&cred, &effective_model, Outcome::Err(&cancel_err));
                if let Some(ref l) = ledger {
                    l.record_lent(
                        &channel_id,
                        &cred.label,
                        &effective_model,
                        LentOutcome::Failed(&cancel_err),
                        started.elapsed().as_millis() as u64,
                    );
                }
                drop(unb_tx);
                let _ = pump_handle.await;
                return;
            };

            let turn_ms = started.elapsed().as_millis() as u64;
            if let Some(ref l) = ledger {
                l.record_lent(
                    &channel_id,
                    &cred.label,
                    &effective_model,
                    match &result {
                        Ok(done) => LentOutcome::Served(done),
                        Err(e) => LentOutcome::Failed(e),
                    },
                    turn_ms,
                );
            }

            match result {
                Ok(done) => {
                    lane.report(&cred, &effective_model, Outcome::Ok(&done.usage));
                    if !head_sent {
                        if let (Some(tx), Some(rx)) = (head_tx.take(), body_rx_slot.take()) {
                            let mut hdrs = vec![
                                (
                                    "content-type".to_string(),
                                    "application/x-ndjson".to_string(),
                                ),
                                ("cache-control".to_string(), "no-cache".to_string()),
                            ];
                            hdrs.append(&mut pending_headers);
                            let _ = tx.send(BidiUpstreamResponse {
                                status: 200,
                                headers: hdrs,
                                body_rx: rx,
                            });
                        }
                    }
                    let wire_done = WireCompletion {
                        text: done.text,
                        thinking: done.thinking,
                        tool_calls: done.tool_calls.iter().map(WireToolCall::from).collect(),
                        finish_reason: done.finish_reason.as_str().to_string(),
                        usage: WireUsage::from(done.usage),
                        usage_measured: done.usage_measured,
                        routed_model: done.routed_model,
                        raw_response: done.raw_response,
                        thinking_signature: done.thinking_signature,
                        redacted_thinking: done.redacted_thinking,
                    };
                    if let Ok(mut line) =
                        serde_json::to_vec(&WireStreamEvent::Done(Box::new(wire_done)))
                    {
                        line.push(b'\n');
                        let _ = unb_tx.send(Ok(Bytes::from(line)));
                    }
                    drop(unb_tx);
                    let _ = pump_handle.await;
                    return;
                }
                Err(e) => {
                    lane.report(&cred, &effective_model, Outcome::Err(&e));
                    if !content_emitted
                        && !head_sent
                        && attempt < MAX_LENDER_ATTEMPTS
                        && (e.kind.blames_account()
                            || (switch_on_upstream
                                && matches!(
                                    e.kind,
                                    UpstreamKind::Upstream | UpstreamKind::Timeout
                                )))
                    {
                        drop(unb_tx);
                        pump_handle.abort();
                        last_err = Some(e);
                        continue;
                    }
                    if !head_sent {
                        drop(unb_tx);
                        pump_handle.abort();
                        if let Some(tx) = head_tx.take() {
                            let _ = tx.send(error_bidi_response(&e));
                        }
                        return;
                    }
                    let ev = WireStreamEvent::Error {
                        status: e.status,
                        kind: e.kind.as_str().to_string(),
                        message: e.message,
                        reset_at_ms: e.reset_at_ms,
                    };
                    if let Ok(mut line) = serde_json::to_vec(&ev) {
                        line.push(b'\n');
                        let _ = unb_tx.send(Ok(Bytes::from(line)));
                    }
                    drop(unb_tx);
                    let _ = pump_handle.await;
                    return;
                }
            }
        }

        if let Some(tx) = head_tx.take() {
            let final_err = last_err.unwrap_or_else(|| {
                UpstreamError::new(UpstreamKind::Upstream, 502, "出借方所有账号重试均失败")
            });
            let _ = tx.send(error_bidi_response(&final_err));
        }
    });

    head_rx
        .await
        .map_err(|_| "出借方响应任务意外中止".to_string())
}

async fn serve_lender_count_tokens(
    effective_model: String,
    lane: Arc<dyn Lane>,
    upstream: Arc<dyn Upstream>,
    chat_req: ChatRequest,
) -> Result<BidiUpstreamResponse, String> {
    let mut last_err: Option<UpstreamError> = None;
    let mut tried: Vec<String> = Vec::new();

    for _ in 1..=MAX_LENDER_ATTEMPTS {
        let cred = match lane.acquire(&effective_model).await {
            Ok(c) => c,
            Err(e) => return Ok(error_bidi_response(&last_err.unwrap_or(e))),
        };
        if let (Some(prev), true) = (&last_err, tried.contains(&cred.label)) {
            return Ok(error_bidi_response(prev));
        }
        tried.push(cred.label.clone());

        match upstream.count_tokens(&cred, &chat_req).await {
            Ok(n) => {
                let payload = serde_json::to_vec(&WireCountTokensResponse { input_tokens: n })
                    .map_err(|e| format!("序列化 count_tokens 响应失败：{e}"))?;
                let (tx, rx) = mpsc::channel(1);
                let _ = tx.try_send(Ok(Bytes::from(payload)));
                return Ok(BidiUpstreamResponse {
                    status: 200,
                    headers: vec![("content-type".to_string(), "application/json".to_string())],
                    body_rx: rx,
                });
            }
            Err(e) if e.kind.blames_account() => {
                lane.report(&cred, &effective_model, Outcome::Err(&e));
                last_err = Some(e);
            }
            Err(e) => return Ok(error_bidi_response(&e)),
        }
    }

    let err = last_err.unwrap_or_else(|| {
        UpstreamError::new(UpstreamKind::Upstream, 502, "出借方 count_tokens 重试失败")
    });
    Ok(error_bidi_response(&err))
}

async fn serve_lender_image(
    channel_id: String,
    effective_model: String,
    lane: Arc<dyn Lane>,
    upstream: Arc<dyn Upstream>,
    ledger: Option<Arc<Ledger>>,
    img_req: ImageRequest,
) -> Result<BidiUpstreamResponse, String> {
    let mut last_err: Option<UpstreamError> = None;
    let mut tried: Vec<String> = Vec::new();
    let qualified = crate::channel::qualify(&channel_id, &effective_model);
    let cost_micros = pricing::image_cost_micros(&qualified, 1, img_req.size.as_deref());

    for _ in 1..=MAX_LENDER_ATTEMPTS {
        let cred = match lane.acquire(&effective_model).await {
            Ok(c) => c,
            Err(e) => return Ok(error_bidi_response(&last_err.unwrap_or(e))),
        };
        if let (Some(prev), true) = (&last_err, tried.contains(&cred.label)) {
            return Ok(error_bidi_response(prev));
        }
        tried.push(cred.label.clone());

        let started = Instant::now();
        let result = upstream.image(&cred, &img_req).await;
        let turn_ms = started.elapsed().as_millis() as u64;

        match result {
            Ok(img) => {
                lane.report(&cred, &effective_model, Outcome::Ok(&Usage::default()));
                if let Some(ref l) = ledger {
                    let done = Completion {
                        text: format!("[image: {}]", img.mime),
                        thinking: String::new(),
                        tool_calls: Vec::new(),
                        finish_reason: FinishReason::Stop,
                        usage: Usage::default(),
                        usage_measured: false,
                        routed_model: Some(effective_model.clone()),
                        ttft_ms: Some(turn_ms),
                        turn_ms,
                        raw_response: None,
                        thinking_signature: None,
                        redacted_thinking: None,
                    };
                    l.record_lent(
                        &channel_id,
                        &cred.label,
                        &effective_model,
                        LentOutcome::Served(&done),
                        turn_ms,
                    );
                    let _ = cost_micros;
                }
                let payload = serde_json::to_vec(&WireGeneratedImage::from(img))
                    .map_err(|e| format!("序列化生图响应失败：{e}"))?;
                let (tx, rx) = mpsc::channel(1);
                let _ = tx.try_send(Ok(Bytes::from(payload)));
                return Ok(BidiUpstreamResponse {
                    status: 200,
                    headers: vec![("content-type".to_string(), "application/json".to_string())],
                    body_rx: rx,
                });
            }
            Err(e) => {
                lane.report(&cred, &effective_model, Outcome::Err(&e));
                if let Some(ref l) = ledger {
                    l.record_lent(
                        &channel_id,
                        &cred.label,
                        &effective_model,
                        LentOutcome::Failed(&e),
                        turn_ms,
                    );
                }
                if e.kind.blames_account() {
                    last_err = Some(e);
                    continue;
                }
                return Ok(error_bidi_response(&e));
            }
        }
    }

    let err = last_err.unwrap_or_else(|| {
        UpstreamError::new(UpstreamKind::Upstream, 502, "出借方所有账号生图重试均失败")
    });
    Ok(error_bidi_response(&err))
}

// ============================================================================
// 借用方（Borrower / MeshUpstream）侧调用端
// ============================================================================

fn map_open_error(peer_name: &str, err_msg: &str) -> UpstreamError {
    if is_outdated_peer_error("", err_msg) {
        return outdated_peer_upstream_error(peer_name);
    }
    super::invoke_error(err_msg)
}

fn map_event_error(peer_name: &str, code: &str, message: &str) -> UpstreamError {
    if is_outdated_peer_error(code, message) {
        return outdated_peer_upstream_error(peer_name);
    }
    super::remote_error(code, message)
}

async fn collect_error_body(
    peer_name: &str,
    status: u16,
    resp_headers: &[(String, String)],
    resp_rx: &mut mpsc::Receiver<ConsumerBidiEvent>,
) -> UpstreamError {
    let mut err_buf = Vec::new();
    while let Some(ev) = resp_rx.recv().await {
        match ev {
            ConsumerBidiEvent::Chunk(c) => {
                if err_buf.len().saturating_add(c.len()) <= 256 * 1024 {
                    err_buf.extend_from_slice(&c);
                }
            }
            ConsumerBidiEvent::Error { code, message } => {
                return map_event_error(peer_name, &code, &message);
            }
            ConsumerBidiEvent::Eof | ConsumerBidiEvent::ResponseHead { .. } => break,
        }
    }
    let parsed = parse_error_response(status, resp_headers, &err_buf);
    if is_outdated_peer_error("", &parsed.message) {
        return outdated_peer_upstream_error(peer_name);
    }
    parsed
}

/// 借用方经统一加密流执行全平台无损 `Upstream::stream`。
#[allow(clippy::too_many_arguments)]
pub async fn stream_gateway_via_bidi(
    service: &MeshService,
    peer_node_id: &str,
    peer_name: &str,
    channel_id: &str,
    sub_model: &str,
    routed_label: &str,
    request: &ChatRequest,
    started: Instant,
    on_delta: DeltaSink<'_>,
) -> Result<Completion, UpstreamError> {
    let wire_req = WireChatRequest::from_chat_request(request, sub_model);
    let payload = serde_json::to_vec(&wire_req).map_err(|e| {
        UpstreamError::new(
            UpstreamKind::BadRequest,
            400,
            format!("序列化 Mesh 请求失败：{e}"),
        )
    })?;
    let forward_headers: Vec<(String, String)> = wire_req
        .client_headers
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    let mut bidi = service
        .open_bidi_remote(
            peer_node_id,
            channel_id,
            sub_model,
            PATH_MESH_STREAM,
            forward_headers,
        )
        .await
        .map_err(|e| map_open_error(peer_name, &e))?;

    let _ = bidi.req_tx.send(Bytes::from(payload)).await;
    drop(bidi.req_tx);

    let (status, resp_headers) = match bidi.resp_rx.recv().await {
        Some(ConsumerBidiEvent::ResponseHead { status, headers }) => (status, headers),
        Some(ConsumerBidiEvent::Error { code, message }) => {
            return Err(map_event_error(peer_name, &code, &message));
        }
        _ => {
            return Err(UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                "Mesh 出借节点在返回响应头前断开了连接",
            ));
        }
    };

    if !(200..300).contains(&status) {
        return Err(collect_error_body(peer_name, status, &resp_headers, &mut bidi.resp_rx).await);
    }

    let mut headers_forwarded = false;
    let head_relayed = filter_relayed_response_headers(resp_headers);
    if !head_relayed.is_empty() {
        headers_forwarded = true;
        on_delta(Delta::Headers(head_relayed));
    }

    let mut line_buf: Vec<u8> = Vec::new();
    let mut ttft_ms: Option<u64> = None;
    let mut done_completion: Option<WireCompletion> = None;

    let mut handle_line = |line: &[u8]| -> Result<Option<WireCompletion>, UpstreamError> {
        let trimmed = line.trim_ascii();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let ev: WireStreamEvent = serde_json::from_slice(trimmed).map_err(|e| {
            UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                format!("解析 Mesh 流事件失败：{e}"),
            )
        })?;
        match ev {
            WireStreamEvent::Delta(wd) => {
                let d = Delta::from(wd);
                if let Delta::Headers(h) = d {
                    if !headers_forwarded && !h.is_empty() {
                        headers_forwarded = true;
                        on_delta(Delta::Headers(h));
                    }
                    return Ok(None);
                }
                if ttft_ms.is_none() && !matches!(d, Delta::ThinkingSignature(_)) {
                    ttft_ms = Some(started.elapsed().as_millis() as u64);
                }
                on_delta(d);
                Ok(None)
            }
            WireStreamEvent::Done(done) => Ok(Some(*done)),
            WireStreamEvent::Error {
                status,
                kind,
                message,
                reset_at_ms,
            } => {
                let (mapped_kind, mapped_status) = map_upstream_kind(&kind, status);
                let mut err = UpstreamError::new(mapped_kind, mapped_status, message);
                if let Some(reset) = reset_at_ms {
                    err = err.with_reset_at_ms(reset);
                }
                Err(err)
            }
        }
    };

    while let Some(ev) = bidi.resp_rx.recv().await {
        match ev {
            ConsumerBidiEvent::Chunk(chunk) => {
                line_buf.extend_from_slice(&chunk);
                while let Some(nl) = line_buf.iter().position(|&b| b == b'\n') {
                    let line: Vec<u8> = line_buf.drain(..=nl).collect();
                    if let Some(done) = handle_line(&line)? {
                        done_completion = Some(done);
                    }
                }
                if done_completion.is_some() {
                    break;
                }
            }
            ConsumerBidiEvent::Error { code, message } => {
                return Err(map_event_error(peer_name, &code, &message));
            }
            ConsumerBidiEvent::Eof | ConsumerBidiEvent::ResponseHead { .. } => break,
        }
    }

    if !line_buf.is_empty() && done_completion.is_none() {
        done_completion = handle_line(&line_buf)?;
    }

    let Some(done) = done_completion else {
        return Err(UpstreamError::new(
            UpstreamKind::Upstream,
            502,
            "Mesh 对端连接中断，回复不完整",
        ));
    };

    let tool_calls: Vec<ToolCall> = done.tool_calls.into_iter().map(ToolCall::from).collect();
    let finish_reason = if !tool_calls.is_empty() && done.finish_reason == "stop" {
        FinishReason::ToolCalls
    } else {
        parse_finish_reason(&done.finish_reason)
    };

    Ok(Completion {
        text: done.text,
        thinking: done.thinking,
        tool_calls,
        finish_reason,
        usage: Usage::from(done.usage),
        usage_measured: done.usage_measured,
        routed_model: Some(routed_label.to_string()),
        ttft_ms,
        turn_ms: started.elapsed().as_millis() as u64,
        raw_response: done.raw_response,
        thinking_signature: done.thinking_signature,
        redacted_thinking: done.redacted_thinking,
    })
}

/// 借用方经统一加密流调用远端 `count_tokens`。
pub async fn count_tokens_via_bidi(
    service: &MeshService,
    peer_node_id: &str,
    peer_name: &str,
    channel_id: &str,
    sub_model: &str,
    request: &ChatRequest,
) -> Result<u64, UpstreamError> {
    let wire_req = WireChatRequest::from_chat_request(request, sub_model);
    let payload = serde_json::to_vec(&wire_req).map_err(|e| {
        UpstreamError::new(
            UpstreamKind::BadRequest,
            400,
            format!("序列化 count_tokens 请求失败：{e}"),
        )
    })?;
    let forward_headers: Vec<(String, String)> = wire_req
        .client_headers
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    let mut bidi = service
        .open_bidi_remote(
            peer_node_id,
            channel_id,
            sub_model,
            PATH_MESH_COUNT_TOKENS,
            forward_headers,
        )
        .await
        .map_err(|e| map_open_error(peer_name, &e))?;

    let _ = bidi.req_tx.send(Bytes::from(payload)).await;
    drop(bidi.req_tx);

    let (status, resp_headers) = match bidi.resp_rx.recv().await {
        Some(ConsumerBidiEvent::ResponseHead { status, headers }) => (status, headers),
        Some(ConsumerBidiEvent::Error { code, message }) => {
            return Err(map_event_error(peer_name, &code, &message));
        }
        _ => {
            return Err(UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                "Mesh 出借节点在返回 count_tokens 响应头前断开了连接",
            ));
        }
    };

    if !(200..300).contains(&status) {
        return Err(collect_error_body(peer_name, status, &resp_headers, &mut bidi.resp_rx).await);
    }

    let mut buf = Vec::new();
    while let Some(ev) = bidi.resp_rx.recv().await {
        match ev {
            ConsumerBidiEvent::Chunk(c) => {
                if buf.len().saturating_add(c.len()) > 1024 * 1024 {
                    return Err(UpstreamError::new(
                        UpstreamKind::Upstream,
                        502,
                        "Mesh 对端 count_tokens 响应过大",
                    ));
                }
                buf.extend_from_slice(&c);
            }
            ConsumerBidiEvent::Error { code, message } => {
                return Err(map_event_error(peer_name, &code, &message));
            }
            ConsumerBidiEvent::Eof | ConsumerBidiEvent::ResponseHead { .. } => break,
        }
    }

    let parsed: WireCountTokensResponse = serde_json::from_slice(&buf).map_err(|_| {
        UpstreamError::new(
            UpstreamKind::Upstream,
            502,
            "Mesh 对端 count_tokens 返回了非 JSON 响应",
        )
    })?;
    Ok(parsed.input_tokens)
}

/// 借用方经统一加密流调用远端生图。
pub async fn image_via_bidi(
    service: &MeshService,
    peer_node_id: &str,
    peer_name: &str,
    channel_id: &str,
    sub_model: &str,
    request: &ImageRequest,
) -> Result<GeneratedImage, UpstreamError> {
    let wire_req = WireImageRequest::from_image_request(request, sub_model);
    let payload = serde_json::to_vec(&wire_req).map_err(|e| {
        UpstreamError::new(
            UpstreamKind::BadRequest,
            400,
            format!("序列化生图请求失败：{e}"),
        )
    })?;

    let mut bidi = service
        .open_bidi_remote(
            peer_node_id,
            channel_id,
            sub_model,
            PATH_MESH_IMAGES,
            Vec::new(),
        )
        .await
        .map_err(|e| map_open_error(peer_name, &e))?;

    let _ = bidi.req_tx.send(Bytes::from(payload)).await;
    drop(bidi.req_tx);

    let (status, resp_headers) = match bidi.resp_rx.recv().await {
        Some(ConsumerBidiEvent::ResponseHead { status, headers }) => (status, headers),
        Some(ConsumerBidiEvent::Error { code, message }) => {
            return Err(map_event_error(peer_name, &code, &message));
        }
        _ => {
            return Err(UpstreamError::new(
                UpstreamKind::Upstream,
                502,
                "Mesh 出借节点在返回生图响应头前断开了连接",
            ));
        }
    };

    if !(200..300).contains(&status) {
        return Err(collect_error_body(peer_name, status, &resp_headers, &mut bidi.resp_rx).await);
    }

    let mut buf = Vec::new();
    while let Some(ev) = bidi.resp_rx.recv().await {
        match ev {
            ConsumerBidiEvent::Chunk(c) => {
                if buf.len().saturating_add(c.len()) > crate::server::MAX_BODY_BYTES {
                    return Err(UpstreamError::new(
                        UpstreamKind::Upstream,
                        502,
                        "Mesh 对端生图响应超过安全上限",
                    ));
                }
                buf.extend_from_slice(&c);
            }
            ConsumerBidiEvent::Error { code, message } => {
                return Err(map_event_error(peer_name, &code, &message));
            }
            ConsumerBidiEvent::Eof | ConsumerBidiEvent::ResponseHead { .. } => break,
        }
    }

    let parsed: WireGeneratedImage = serde_json::from_slice(&buf).map_err(|_| {
        UpstreamError::new(
            UpstreamKind::Upstream,
            502,
            "Mesh 对端生图返回了非 JSON 响应",
        )
    })?;
    Ok(GeneratedImage::from(parsed))
}
