//! 跨平台统一 JSON 账号凭证包（导入 / 导出 / 自动嗅探分拣 / 自动入通道）与本机局域网 IP 探测。
//!
//! 设计目标：
//! 1. **免选平台、全生态通吃导入**：自动识别 `nexus-accounts` 原生包、`sub2api-data` / `sub2api-bundle`、
//!    `CLIProxyAPI` (`auth-dir/*.json`)、官方客户端原生登录文件（`~/.codex/auth.json`、`~/.claude/.credentials.json`）、
//!    JSON 数组、NDJSON 以及多行混合文本；
//! 2. **全平台对称导出**：支持把本地已登录的 ChatGPT / Claude / Antigravity / Kiro / Grok / Qoder /
//!    ZCode / Gemini-Web / 豆包 / WorkBuddy / Cursor / API 供应商一键导出为 `nexus-accounts`、
//!    `sub2api-data` 或 `CLIProxyAPI` (`auth-dir/*.json`) 凭证格式；
//! 3. **导完即用**：开启 `auto_channel`（默认 `true`）时，自动为新导入账号所属平台创建或并入同名通道、
//!    修正未就绪的默认通道，并立即热重建网关内存路由表。

use crate::service::{ChannelInput, ChannelPatch, GatewayService};
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use nexus_accounts::NewAccount;
use nexus_core::{now_iso, AppError, Result};
use nexus_qoder::QoderBackend;
use nexus_store::key_providers::{self, ApiFormat, AuthField, KeyProviderInput};
use nexus_store::keys::{
    account_secret, antigravity_secret, chatgpt_secret, claude_secret, grok_secret,
    key_provider_secret, kiro_secret, qoder_secret, zcode_secret, AccountSecret, AntigravitySecret,
    ChatGptSecret, ClaudeSecret, GrokSecret, KiroSecret, QoderSecret, ZcodeSecret,
};
use nexus_zcode::ZcodeProvider;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

pub const NEXUS_BUNDLE_TYPE: &str = "nexus-accounts";
pub const SUB2API_BUNDLE_TYPE: &str = "sub2api-data";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum BundleFormat {
    #[default]
    Nexus,
    Sub2api,
    Cpa,
}

impl BundleFormat {
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("sub2api" | "sub2api-data" | "sub2api_data") => Self::Sub2api,
            Some("cpa" | "cliproxyapi" | "cli-proxy-api" | "cli_proxy_api") => Self::Cpa,
            _ => Self::Nexus,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BundleExportOptions {
    #[serde(default)]
    pub format: BundleFormat,
    /// 可选平台过滤（如 `["chatgpt", "claude"]`）；为空则导出全部平台。
    #[serde(default)]
    pub platforms: Vec<String>,
    /// 可选账号 ID 过滤；为空则导出所选平台全部账号。
    #[serde(default)]
    pub ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BundleExportFile {
    pub filename: String,
    pub json: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BundleExportResult {
    pub format: BundleFormat,
    pub total: usize,
    pub by_platform: BTreeMap<String, usize>,
    /// 因所选导出格式不支持而跳过的账号数（如 sub2api 不支持 Kiro / Cursor，CPA 凭证文件不含静态 API Key）。
    #[serde(default)]
    pub skipped: usize,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub skipped_by_platform: BTreeMap<String, usize>,
    /// 是否包含单次轮换（Single-Use Rotation）的 ChatGPT OAuth `refresh_token`。
    pub has_single_use_refresh: bool,
    /// 格式化后的 JSON 字符串（可直接写入 `.json` 文件或经管道传输）。
    pub json: String,
    /// 单账号拆分文件列表（仅 `format == Cpa` 时生成，可直接放入 CLIProxyAPI `auth-dir/`）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<BundleExportFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BundleImportOptions {
    pub text: String,
    /// 可选平台提示（如 `"chatgpt"`）；留空或 `"auto"` 则按内容自动嗅探分拣。
    #[serde(default)]
    pub platform: Option<String>,
    #[serde(default)]
    pub note: Option<String>,
    /// 导入成功后是否自动创建/并入对应平台通道并热刷新网关（默认 `true`）。
    #[serde(default = "default_true")]
    pub auto_channel: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlatformImportStats {
    pub accepted: usize,
    pub failed: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BundleImportResult {
    pub accepted: usize,
    pub failed: usize,
    pub by_platform: BTreeMap<String, PlatformImportStats>,
    pub ensured_channels: Vec<String>,
    pub default_channel: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

/// 探测本机可用于局域网设备访问的 IPv4 地址（不发送任何实际网络包）。
pub fn local_lan_ipv4s() -> Vec<String> {
    let mut found = BTreeSet::new();
    for probe in ["198.18.0.1:80", "8.8.8.8:80", "114.114.114.114:80"] {
        if let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0") {
            if sock.connect(probe).is_ok() {
                if let Ok(std::net::SocketAddr::V4(v4)) = sock.local_addr() {
                    let ip = v4.ip();
                    if !ip.is_loopback() && !ip.is_unspecified() && !ip.is_link_local() {
                        found.insert(ip.to_string());
                    }
                }
            }
        }
    }
    found.into_iter().collect()
}

fn canonical_platform_name(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "auto" | "all" => None,
        "chatgpt" | "codex" | "openai-oauth" | "openai_oauth" => Some("chatgpt"),
        "claude" | "claude-code" | "claude_code" | "anthropic-oauth" => Some("claude"),
        "antigravity" | "google-antigravity" | "ag" => Some("antigravity"),
        "kiro" | "amazon-q" | "amazon_q" | "codewhisperer" => Some("kiro"),
        "grok" | "xai" | "grok-cli" | "grok_cli" | "grok-build-cli" | "grok_build_cli" => {
            Some("grok")
        }
        "qoder" | "qoder-cn" | "cosy" => Some("qoder"),
        "zcode" | "zai" | "bigmodel" => Some("zcode"),
        "gemini-web" | "gemini_web" | "geminiweb" => Some("gemini-web"),
        "doubao" | "doubao-work" | "doubao_work" => Some("doubao"),
        "workbuddy" | "codebuddy" | "tencent-codebuddy" | "tencent_codebuddy" => Some("workbuddy"),
        "copilot" | "github-copilot" | "github_copilot" => Some("copilot"),
        "trae" | "trae-cn" | "trae_cn" | "trae-global" | "trae_global" => Some("trae"),
        "tabbit" | "tabbit-browser" => Some("tabbit"),
        "quick" | "aws-quick" | "aws_quick" | "amazon-quick" => Some("quick"),
        "kimi-work" | "kimi_work" => Some("kimi-work"),
        "minimax-code" | "minimax_code" | "minimax-code-global" | "mcode" => Some("minimax-code"),
        "stepcode" | "stepfun" => Some("stepcode"),
        "catpaw" | "meituan-catpaw" => Some("catpaw"),
        "cursor" | "grok-build" | "grok_build" | "grokbuild" | "grok-build-desktop"
        | "grok_build_desktop" | "spacexsi" => Some("cursor"),
        "provider" | "key_provider" | "apikey" | "api_key" => Some("provider"),
        "openai" => Some("openai_ambiguous"),
        "anthropic" => Some("anthropic_ambiguous"),
        _ => None,
    }
}

fn str_field<'a>(obj: &'a Value, keys: &[&str]) -> Option<&'a str> {
    for k in keys {
        if let Some(s) = obj.get(*k).and_then(Value::as_str) {
            let t = s.trim();
            if !t.is_empty() {
                return Some(t);
            }
        }
    }
    None
}

fn decode_jwt_payload(token: &str) -> Option<Value> {
    let mut parts = token.trim().split('.');
    let _head = parts.next()?;
    let body = parts.next()?;
    let _sig = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD
        .decode(body)
        .or_else(|_| {
            let padded = format!("{body}{}", "=".repeat((4 - body.len() % 4) % 4));
            STANDARD.decode(padded)
        })
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn detect_jwt_platform(jwt: &str) -> Option<&'static str> {
    let claims = decode_jwt_payload(jwt)?;
    if claims.get("https://api.openai.com/auth").is_some()
        || claims.get("https://api.openai.com/profile").is_some()
    {
        return Some("chatgpt");
    }
    let iss = claims
        .get("iss")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    if iss.contains("openai.com") {
        return Some("chatgpt");
    }
    let jwt_type = claims.get("type").and_then(Value::as_str);
    if iss.contains("cursor")
        || iss.contains("workos")
        || iss.contains("spacexsi")
        || claims.get("workosUserId").is_some()
        || claims.get("workos_user_id").is_some()
        || matches!(jwt_type, Some("session" | "web"))
    {
        return Some("cursor");
    }
    if iss.contains("x.ai") || iss.contains("grok.com") {
        return Some("grok");
    }
    if iss.contains("z.ai") || iss.contains("bigmodel") || iss.contains("zhipu") {
        return Some("zcode");
    }
    None
}

fn truncate_s2a_name(raw: &str, fallback: &str) -> String {
    let trimmed = raw.trim();
    let src = if trimmed.is_empty() {
        fallback
    } else {
        trimmed
    };
    src.chars().take(100).collect()
}

fn short_sha256_hex(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    format!(
        "{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3]
    )
}

fn sanitize_filename_part(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '@') {
                c
            } else {
                '_'
            }
        })
        .take(48)
        .collect();
    cleaned.trim_matches(['_', '.']).to_string()
}

fn ensure_unique_filename(stem: &str, used: &mut BTreeSet<String>) -> String {
    let candidate = format!("{stem}.json");
    if used.insert(candidate.clone()) {
        return candidate;
    }
    for idx in 2..=9999 {
        let alt = format!("{stem}-{idx}.json");
        if used.insert(alt.clone()) {
            return alt;
        }
    }
    format!("{stem}-dup.json")
}

fn claude_org_type_from_plan(plan: Option<&str>) -> Option<&'static str> {
    match plan.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("max" | "claude_max") => Some("claude_max"),
        Some("pro" | "claude_pro") => Some("claude_pro"),
        Some("team" | "claude_team") => Some("claude_team"),
        Some("enterprise" | "claude_enterprise") => Some("claude_enterprise"),
        _ => None,
    }
}

fn builtin_provider_preset(raw_plat: &str, creds: &Value) -> Option<(&'static str, ApiFormat)> {
    let proto_hint = str_field(
        creds,
        &["api_format", "apiFormat", "api_protocol", "apiProtocol"],
    )
    .unwrap_or("")
    .to_ascii_lowercase();
    match raw_plat.trim().to_ascii_lowercase().as_str() {
        "gemini" | "google" | "google_gemini" | "aistudio" | "ai_studio" => Some((
            "https://generativelanguage.googleapis.com",
            ApiFormat::Gemini,
        )),
        "deepseek" => Some(("https://api.deepseek.com/v1", ApiFormat::OpenaiChat)),
        "kimi" | "moonshot" => {
            if str_field(creds, &["account_mode"]).is_some_and(|m| m.eq_ignore_ascii_case("coding"))
            {
                Some(("https://api.kimi.com/coding/v1", ApiFormat::Anthropic))
            } else {
                Some(("https://api.moonshot.cn/v1", ApiFormat::OpenaiChat))
            }
        }
        "zhipu" | "glm" => {
            let is_coding = str_field(creds, &["account_mode"])
                .is_some_and(|m| m.eq_ignore_ascii_case("coding"));
            if proto_hint.contains("anthropic") {
                Some((
                    "https://open.bigmodel.cn/api/anthropic",
                    ApiFormat::Anthropic,
                ))
            } else if is_coding {
                Some((
                    "https://open.bigmodel.cn/api/coding/paas/v4",
                    ApiFormat::OpenaiChat,
                ))
            } else {
                Some((
                    "https://open.bigmodel.cn/api/paas/v4",
                    ApiFormat::OpenaiChat,
                ))
            }
        }
        "iflow" => Some(("https://apis.iflow.cn/v1", ApiFormat::OpenaiChat)),
        "minimax" => Some(("https://api.minimax.chat/v1", ApiFormat::OpenaiChat)),
        "opencode_go" | "opencode-go" => {
            Some(("https://opencode.ai/zen/v1", ApiFormat::OpenaiChat))
        }
        "ollama_cloud" | "ollama-cloud" | "ollama" => {
            Some(("https://ollama.com/v1", ApiFormat::OpenaiChat))
        }
        "typesafe" => Some(("https://api.anthropic.com", ApiFormat::Anthropic)),
        "anthropic" | "anthropic_ambiguous" => {
            Some(("https://api.anthropic.com", ApiFormat::Anthropic))
        }
        "openai" | "openai_ambiguous" => Some(("https://api.openai.com/v1", ApiFormat::OpenaiChat)),
        _ => None,
    }
}

fn unsupported_external_reason(item: &Value) -> Option<(&'static str, String)> {
    let creds = item
        .get("credentials")
        .or_else(|| item.get("tokens"))
        .or_else(|| item.get("token"))
        .filter(|v| v.is_object())
        .unwrap_or(item);
    let raw_plat = str_field(item, &["platform", "vendor"])
        .unwrap_or("")
        .to_ascii_lowercase();
    let item_type = str_field(
        item,
        &["type", "auth_mode", "authMode", "auth_kind", "authKind"],
    )
    .unwrap_or("")
    .to_ascii_lowercase();
    let has_api_key = str_field(creds, &["api_key", "apiKey"]).is_some()
        || str_field(item, &["api_key", "apiKey"]).is_some();

    for tag in [raw_plat.as_str(), item_type.as_str()] {
        match tag {
            "devin" => {
                return Some(("devin", "暂不支持导入 Devin 凭证".to_string()));
            }
            "meta" | "llama" => {
                return Some(("meta", "暂不支持导入 Meta 凭证".to_string()));
            }
            "vertex" | "vertex-ai" | "vertex_ai" | "service_account" | "service-account" => {
                return Some((
                    "vertex",
                    "暂不支持导入 Google Cloud 服务账号 (Vertex AI) 凭证".to_string(),
                ));
            }
            "bedrock" | "aws-bedrock" | "aws_bedrock" => {
                return Some((
                    "bedrock",
                    "暂不支持导入 AWS Bedrock (AK/SK) 凭证".to_string(),
                ));
            }
            "codex-agent" | "agent_identity" | "agentidentity" => {
                return Some((
                    "chatgpt",
                    "暂不支持导入 Codex Agent Identity 凭证".to_string(),
                ));
            }
            "gemini-cli" | "gemini_cli" if !has_api_key => {
                return Some((
                    "gemini-cli",
                    "暂不支持导入 Gemini CLI 个人免费 OAuth 凭证（可改用反重力账号或 Google Gemini API Key）"
                        .to_string(),
                ));
            }
            "qwen" | "qwen-code" | "qwen_code" if !has_api_key => {
                return Some((
                    "qwen",
                    "通义千问个人免费 OAuth 已下线，请改用阿里云百炼编码套餐或 API Key".to_string(),
                ));
            }
            "iflow" if !has_api_key => {
                return Some((
                    "iflow",
                    "心流 iFlow 网页 Cookie 凭证暂不支持，请在「账号 → 供应商」选用「阿里心流 iFlow」预设并填入 API Key"
                        .to_string(),
                ));
            }
            "aistudio" | "ai-studio" | "ai_studio" if !has_api_key => {
                return Some((
                    "aistudio",
                    "暂不支持导入 AI Studio 网页中继凭证，请使用 Google Gemini API Key".to_string(),
                ));
            }
            _ => {}
        }
    }
    if item_type == "gemini" && !has_api_key {
        return Some((
            "gemini-cli",
            "暂不支持导入 Gemini CLI 个人免费 OAuth 凭证（可改用反重力账号或 Google Gemini API Key）"
                .to_string(),
        ));
    }
    if str_field(creds, &["client_id", "clientId"])
        .or_else(|| str_field(item, &["client_id", "clientId"]))
        .is_some_and(|cid| cid.starts_with("681255809395-"))
    {
        return Some((
            "gemini-cli",
            "暂不支持导入 Gemini CLI 个人免费 OAuth 凭证（可改用反重力账号或 Google Gemini API Key）"
                .to_string(),
        ));
    }
    if str_field(creds, &["private_key", "privateKey"]).is_some()
        && str_field(creds, &["client_email", "clientEmail"]).is_some()
    {
        return Some((
            "vertex",
            "暂不支持导入 Google Cloud 服务账号 (Vertex AI) 凭证".to_string(),
        ));
    }
    if str_field(creds, &["aws_access_key_id", "accessKeyId"]).is_some() {
        return Some((
            "bedrock",
            "暂不支持导入 AWS Bedrock (AK/SK) 凭证".to_string(),
        ));
    }
    if matches!(raw_plat.as_str(), "kimi" | "moonshot")
        && item_type == "oauth"
        && str_field(creds, &["api_key", "apiKey"]).is_none()
        && str_field(item, &["api_key", "apiKey"]).is_none()
    {
        return Some((
            "kimi",
            "暂不支持导入 Kimi OAuth 订阅凭证（仅支持 Kimi API Key）".to_string(),
        ));
    }
    None
}

fn classify_json_item(item: &Value, explicit_hint: Option<&str>) -> Option<&'static str> {
    if unsupported_external_reason(item).is_some() {
        return None;
    }

    if let Some(h) = explicit_hint.and_then(canonical_platform_name) {
        if h != "openai_ambiguous" && h != "anthropic_ambiguous" {
            return Some(h);
        }
    }

    let creds = item
        .get("credentials")
        .or_else(|| item.get("tokens"))
        .or_else(|| item.get("token"))
        .filter(|v| v.is_object())
        .unwrap_or(item);

    let base_url_opt = str_field(creds, &["base_url", "baseUrl"])
        .or_else(|| str_field(item, &["base_url", "baseUrl"]));
    let has_base_url = base_url_opt.is_some();
    let api_key_opt = str_field(creds, &["api_key", "apiKey"])
        .or_else(|| str_field(item, &["api_key", "apiKey"]));
    let item_type = str_field(
        item,
        &["type", "auth_mode", "authMode", "auth_kind", "authKind"],
    )
    .unwrap_or("")
    .to_ascii_lowercase();

    if let Some(raw_plat) = str_field(item, &["platform", "vendor"]) {
        let lower_plat = raw_plat.trim().to_ascii_lowercase();
        if lower_plat == "zhipu" || lower_plat == "glm" {
            let is_coding = str_field(creds, &["account_mode"])
                .is_some_and(|m| m.eq_ignore_ascii_case("coding"))
                || base_url_opt.is_some_and(|u| u.contains("/api/anthropic"));
            if is_coding
                && api_key_opt
                    .is_some_and(|k| k.split('.').count() == 2 && !k.contains(char::is_whitespace))
            {
                return Some("zcode");
            }
            if api_key_opt.is_some() || has_base_url {
                return Some("provider");
            }
        }
        if matches!(
            lower_plat.as_str(),
            "gemini"
                | "deepseek"
                | "kimi"
                | "moonshot"
                | "iflow"
                | "minimax"
                | "opencode_go"
                | "opencode-go"
                | "ollama_cloud"
                | "ollama-cloud"
                | "typesafe"
                | "command_code"
                | "cline"
        ) && (api_key_opt.is_some() || has_base_url)
        {
            return Some("provider");
        }
        if let Some(mapped) = canonical_platform_name(raw_plat) {
            return match mapped {
                "openai_ambiguous" => {
                    if has_base_url
                        || matches!(item_type.as_str(), "apikey" | "api_key" | "upstream")
                    {
                        Some("provider")
                    } else {
                        Some("chatgpt")
                    }
                }
                "anthropic_ambiguous" => {
                    let is_official_ant_key = api_key_opt.is_some_and(|k| k.starts_with("sk-ant-"));
                    if (has_base_url && !is_official_ant_key)
                        || item_type == "upstream"
                        || (matches!(item_type.as_str(), "apikey" | "api_key")
                            && !is_official_ant_key)
                    {
                        Some("provider")
                    } else {
                        Some("claude")
                    }
                }
                "grok" => {
                    if item_type == "upstream"
                        || (has_base_url
                            && matches!(item_type.as_str(), "apikey" | "api_key")
                            && api_key_opt.is_some_and(|k| !k.starts_with("xai-")))
                    {
                        Some("provider")
                    } else {
                        Some("grok")
                    }
                }
                other => Some(other),
            };
        }
        if item_type == "upstream" && (api_key_opt.is_some() || has_base_url) {
            return Some("provider");
        }
    }

    // CLIProxyAPI auth-dir/*.json 用顶层 `type: "codex" | "claude" | "antigravity" | "xai" | "kiro"`
    if !item_type.is_empty() {
        if let Some(mapped) = canonical_platform_name(&item_type) {
            if mapped != "provider"
                && mapped != "openai_ambiguous"
                && mapped != "anthropic_ambiguous"
            {
                return Some(mapped);
            }
        }
    }

    if has_base_url && api_key_opt.is_some() {
        return Some("provider");
    }

    if item.get("claudeAiOauth").is_some()
        || str_field(creds, &["accountUuid", "account_uuid"]).is_some()
    {
        return Some("claude");
    }

    // 官方 Grok Build CLI (`~/.grok/auth.json`) 是按 scope 映射的 `AuthStore`
    if let Some(map) = item.as_object() {
        let is_grok_auth_store = map.iter().any(|(scope, entry)| {
            entry.is_object()
                && (scope == nexus_grok::service::DEFAULT_AUTH_SCOPE
                    || scope == nexus_grok::service::API_KEY_AUTH_SCOPE
                    || (scope.contains("::")
                        && entry.get("auth_mode").is_some()
                        && (entry.get("key").is_some() || entry.get("refresh_token").is_some())))
        });
        if is_grok_auth_store {
            return Some("grok");
        }
    }

    let access = str_field(creds, &["access_token", "accessToken", "token"])
        .or_else(|| str_field(item, &["access_token", "accessToken"]));
    let refresh = str_field(creds, &["refresh_token", "refreshToken"])
        .or_else(|| str_field(item, &["refresh_token", "refreshToken"]));
    let id_tok = str_field(creds, &["id_token", "idToken"])
        .or_else(|| str_field(item, &["id_token", "idToken"]));
    let api_key = str_field(creds, &["api_key", "apiKey", "setup_token", "setupToken"])
        .or_else(|| str_field(item, &["api_key", "apiKey", "setup_token", "setupToken"]));

    if let Some(cookie) = str_field(creds, &["cookie"]).or_else(|| str_field(item, &["cookie"])) {
        if cookie.contains("__Secure-1PSID=") {
            return Some("gemini-web");
        }
        if cookie.contains("managed=tab_browser") {
            return Some("tabbit");
        }
        if cookie.contains("sessionid=")
            || cookie.contains("sessionid_ss=")
            || cookie.contains("sid_tt=")
        {
            return Some("doubao");
        }
    }

    if str_field(item, &["oauth_token"])
        .or_else(|| str_field(creds, &["oauth_token"]))
        .is_some()
        || str_field(item, &["githubHost", "github_host", "enterpriseUrl"]).is_some()
    {
        return Some("copilot");
    }

    if str_field(item, &["ws_host", "wsHost", "actor_arn", "actorArn"]).is_some()
        || str_field(creds, &["ws_host", "wsHost", "actor_arn", "actorArn"]).is_some()
        || str_field(item, &["tenant_url", "tenantUrl"])
            .or_else(|| str_field(creds, &["tenant_url", "tenantUrl"]))
            .is_some_and(|u| u.contains("plato.ai.aws.dev") || u.contains("quicksuite"))
    {
        return Some("quick");
    }

    if item
        .pointer("/credentials/kimiCode/baseUrl")
        .and_then(Value::as_str)
        .is_some_and(|u| u.contains("agent-gw.kimi.com/coding/v1"))
        || str_field(creds, &["workToken", "work_token"]).is_some()
    {
        return Some("kimi-work");
    }

    if item.get("step").is_some_and(Value::is_object) {
        return Some("stepcode");
    }

    if item.pointer("/auth/accessToken").is_some() && item.pointer("/account/uid").is_some() {
        return Some("catpaw");
    }

    if str_field(item, &["authHost", "auth_host"])
        .is_some_and(|h| h.contains("trae.cn") || h.contains("trae.ai"))
        || str_field(item, &["endpoint"]).is_some_and(|e| {
            e.contains("trae.cn") || e.contains("trae.ai") || e.contains("mchost.guru")
        })
    {
        return Some("trae");
    }

    if item.get("auth").is_some_and(Value::is_object)
        && (str_field(item, &["backend"]).is_some_and(|b| {
            b.eq_ignore_ascii_case("domestic") || b.eq_ignore_ascii_case("global")
        }) || str_field(item, &["endpoint"]).is_some_and(|e| {
            e.contains("copilot.tencent.com")
                || e.contains("workbuddy.ai")
                || e.contains("codebuddy")
        }))
    {
        return Some("workbuddy");
    }

    if let Some(pat) = str_field(creds, &["pat"]).or_else(|| str_field(item, &["pat"])) {
        if pat.starts_with("pt-") {
            return Some("qoder");
        }
    }

    if let Some(k) = api_key.or(access) {
        if k.starts_with("sk-ant-") {
            return Some("claude");
        }
        if k.starts_with("xai-") {
            return Some("grok");
        }
        if k.starts_with("crsr_") {
            return Some("cursor");
        }
        if k.starts_with("pt-") {
            return Some("qoder");
        }
        if k.starts_with("aoa") {
            return Some("kiro");
        }
        if k.starts_with("ya29.") {
            return Some("antigravity");
        }
    }

    if let Some(rt) = refresh {
        if rt.starts_with("aor") {
            return Some("kiro");
        }
        if rt.starts_with("1//") {
            return Some("antigravity");
        }
        if rt.starts_with("sk-ant-ort") {
            return Some("claude");
        }
        if rt.starts_with("rt_") {
            // Codex OAuth refresh_token 常见 `rt_...`；若有 profileArn / clientId 则为 Kiro
            if str_field(
                creds,
                &["profileArn", "profile_arn", "clientId", "client_id"],
            )
            .is_some()
                || str_field(
                    item,
                    &["profileArn", "profile_arn", "clientId", "client_id"],
                )
                .is_some()
            {
                return Some("kiro");
            }
            return Some("chatgpt");
        }
    }

    if str_field(creds, &["profileArn", "profile_arn"]).is_some()
        || str_field(item, &["profileArn", "profile_arn"]).is_some()
    {
        return Some("kiro");
    }

    if str_field(creds, &["project_id", "projectId"]).is_some()
        || str_field(item, &["project_id", "projectId"]).is_some()
    {
        return Some("antigravity");
    }

    for tok in [access, id_tok].into_iter().flatten() {
        if let Some(p) = detect_jwt_platform(tok) {
            return Some(p);
        }
    }

    if str_field(creds, &["chatgpt_account_id", "chatgptAccountId"]).is_some()
        || item.get("tokens").is_some_and(Value::is_object)
    {
        return Some("chatgpt");
    }

    if let Some(k) = api_key {
        // ZCode 智谱/Z.AI 编码套餐 key 形如 `<id>.<secret>`（两段，非三段 JWT）
        if k.split('.').count() == 2 && !k.contains(char::is_whitespace) {
            return Some("zcode");
        }
    }

    if str_field(
        creds,
        &[
            "cursor_password",
            "cursorPassword",
            "workos_cursor_session_token",
        ],
    )
    .is_some()
    {
        return Some("cursor");
    }

    None
}

fn classify_plain_line(line: &str, explicit_hint: Option<&str>) -> Option<&'static str> {
    if let Some(h) = explicit_hint.and_then(canonical_platform_name) {
        if h != "openai_ambiguous" && h != "anthropic_ambiguous" {
            return Some(h);
        }
    }
    let t = line.trim();
    if t.is_empty() || t.starts_with('#') {
        return None;
    }
    if t.contains("__Secure-1PSID=") {
        return Some("gemini-web");
    }
    if t.contains("sessionid=") || t.contains("sessionid_ss=") || t.contains("sid_tt=") {
        return Some("doubao");
    }
    if t.starts_with("sk-ant-") {
        return Some("claude");
    }
    if t.starts_with("xai-") {
        return Some("grok");
    }
    if t.starts_with("pt-") || t.starts_with("cn pt-") || t.starts_with("global pt-") {
        return Some("qoder");
    }
    if t.contains("1//") {
        return Some("antigravity");
    }
    if t.starts_with("aoa") || t.starts_with("aor") {
        return Some("kiro");
    }
    if t.starts_with("crsr_") || t.contains("::eyJ") {
        return Some("cursor");
    }
    for seg in t.split("----").map(str::trim) {
        if seg.starts_with("eyJ") {
            if let Some(p) = detect_jwt_platform(seg) {
                return Some(p);
            }
        }
    }
    if t.contains('@') && t.contains("----") {
        return Some("cursor");
    }
    if t.starts_with("rt_") {
        return Some("chatgpt");
    }
    None
}

fn flatten_json_entries(val: Value, out: &mut Vec<Value>) {
    match val {
        Value::Array(arr) => {
            for v in arr {
                flatten_json_entries(v, out);
            }
        }
        Value::Object(ref map) => {
            // `sub2api` 的 `DataImportRequest` 允许外包一层 `{"data": {"accounts": [...]}}`
            if let Some(inner_data) = map.get("data") {
                if inner_data.is_object() || inner_data.is_array() {
                    let before = out.len();
                    flatten_json_entries(inner_data.clone(), out);
                    if out.len() > before {
                        return;
                    }
                }
            }
            for key in ["accounts", "items", "contents"] {
                if let Some(Value::Array(arr)) = map.get(key) {
                    for v in arr {
                        flatten_json_entries(v.clone(), out);
                    }
                    return;
                }
            }
            out.push(val);
        }
        _ => {}
    }
}

impl GatewayService {
    /// 导出跨平台明文 JSON 凭证包（支持 `nexus-accounts`、`sub2api-data` 或 `CLIProxyAPI` 凭证格式）。
    pub fn export_bundle(&self, opts: BundleExportOptions) -> Result<BundleExportResult> {
        let want_platform = |p: &str| -> bool {
            opts.platforms.is_empty()
                || opts
                    .platforms
                    .iter()
                    .any(|w| canonical_platform_name(w).unwrap_or(w.trim()) == p)
        };
        let want_id =
            |id: &str| -> bool { opts.ids.is_empty() || opts.ids.iter().any(|w| w.trim() == id) };

        let mut accounts_json: Vec<Value> = Vec::new();
        let mut by_platform: BTreeMap<String, usize> = BTreeMap::new();
        let mut skipped = 0usize;
        let mut skipped_by_platform: BTreeMap<String, usize> = BTreeMap::new();
        let mut files: Vec<BundleExportFile> = Vec::new();
        let mut used_filenames: BTreeSet<String> = BTreeSet::new();
        let mut has_single_use_refresh = false;

        let mut push_acct = |plat: &str, entry: Value| {
            *by_platform.entry(plat.to_string()).or_insert(0) += 1;
            accounts_json.push(entry);
        };
        let mut skip_acct = |plat: &str| {
            skipped += 1;
            *skipped_by_platform.entry(plat.to_string()).or_insert(0) += 1;
        };
        let mut make_cpa_file = |stem: &str, entry: Value| -> Result<Value> {
            let filename = ensure_unique_filename(stem, &mut used_filenames);
            let file_json = serde_json::to_string_pretty(&entry)
                .map_err(|e| AppError::internal(format!("序列化导出 JSON 失败：{e}")))?;
            files.push(BundleExportFile {
                filename,
                json: file_json,
            });
            Ok(entry)
        };

        // 1. ChatGPT
        if want_platform("chatgpt") {
            for a in self.chatgpt.list()? {
                if !want_id(a.id.as_str()) {
                    continue;
                }
                let access = self
                    .secrets
                    .get(&chatgpt_secret(&a.id, ChatGptSecret::Access))?
                    .map(|s| s.expose().to_string());
                let refresh = self
                    .secrets
                    .get(&chatgpt_secret(&a.id, ChatGptSecret::Refresh))?
                    .map(|s| s.expose().to_string());
                let id_token = self
                    .secrets
                    .get(&chatgpt_secret(&a.id, ChatGptSecret::IdToken))?
                    .map(|s| s.expose().to_string());
                if access.is_none() && refresh.is_none() {
                    continue;
                }
                if refresh.is_some() {
                    has_single_use_refresh = true;
                }
                let name = a.email.clone().unwrap_or_else(|| a.account_ref.clone());
                match opts.format {
                    BundleFormat::Cpa => {
                        let mut cpa = Map::new();
                        cpa.insert("type".into(), Value::String("codex".into()));
                        cpa.insert("account_id".into(), Value::String(a.account_ref.clone()));
                        if let Some(ref em) = a.email {
                            cpa.insert("email".into(), Value::String(em.clone()));
                        }
                        if let Some(ref pt) = a.plan_type {
                            cpa.insert("plan_type".into(), Value::String(pt.clone()));
                        }
                        if let Some(v) = access {
                            cpa.insert("access_token".into(), Value::String(v));
                        }
                        if let Some(v) = refresh {
                            cpa.insert("refresh_token".into(), Value::String(v));
                        }
                        if let Some(v) = id_token {
                            cpa.insert("id_token".into(), Value::String(v));
                        }
                        if let Some(ref exp) = a.access_expires_at {
                            cpa.insert("expired".into(), Value::String(exp.clone()));
                        }
                        let hash8 = short_sha256_hex(&a.account_ref);
                        let who =
                            sanitize_filename_part(a.email.as_deref().unwrap_or(&a.account_ref));
                        let plan = sanitize_filename_part(a.plan_type.as_deref().unwrap_or(""));
                        let stem = if plan.is_empty() {
                            format!("codex-{hash8}-{who}")
                        } else {
                            format!("codex-{hash8}-{who}-{plan}")
                        };
                        push_acct("chatgpt", make_cpa_file(&stem, Value::Object(cpa))?);
                    }
                    BundleFormat::Sub2api => {
                        let mut creds = Map::new();
                        creds.insert("token_type".into(), Value::String("Bearer".into()));
                        if let Some(v) = access {
                            creds.insert("access_token".into(), Value::String(v));
                        }
                        if let Some(v) = refresh {
                            creds.insert("refresh_token".into(), Value::String(v));
                        }
                        if let Some(v) = id_token {
                            creds.insert("id_token".into(), Value::String(v));
                        }
                        creds.insert(
                            "chatgpt_account_id".into(),
                            Value::String(a.account_ref.clone()),
                        );
                        if let Some(ref em) = a.email {
                            creds.insert("email".into(), Value::String(em.clone()));
                        }
                        if let Some(ref pt) = a.plan_type {
                            creds.insert("plan_type".into(), Value::String(pt.clone()));
                        }
                        if let Some(ref exp) = a.access_expires_at {
                            creds.insert("expires_at".into(), Value::String(exp.clone()));
                        }
                        push_acct(
                            "chatgpt",
                            json!({
                                "name": truncate_s2a_name(&name, "chatgpt"),
                                "notes": a.note,
                                "platform": "openai",
                                "type": "oauth",
                                "credentials": creds,
                                "extra": { "email": a.email, "plan_type": a.plan_type },
                                "concurrency": 3,
                                "priority": 1,
                            }),
                        );
                    }
                    BundleFormat::Nexus => {
                        let mut creds = Map::new();
                        if let Some(v) = access {
                            creds.insert("access_token".into(), Value::String(v));
                        }
                        if let Some(v) = refresh {
                            creds.insert("refresh_token".into(), Value::String(v));
                        }
                        if let Some(v) = id_token {
                            creds.insert("id_token".into(), Value::String(v));
                        }
                        creds.insert(
                            "chatgpt_account_id".into(),
                            Value::String(a.account_ref.clone()),
                        );
                        if let Some(ref exp) = a.access_expires_at {
                            creds.insert("expires_at".into(), Value::String(exp.clone()));
                        }
                        push_acct(
                            "chatgpt",
                            json!({
                                "platform": "chatgpt",
                                "type": "oauth",
                                "name": name,
                                "email": a.email,
                                "plan": a.plan_type,
                                "enabled": a.enabled,
                                "note": a.note,
                                "credentials": creds,
                            }),
                        );
                    }
                }
            }
        }

        // 2. Claude
        if want_platform("claude") {
            for a in self.claude.list()? {
                if !want_id(a.id.as_str()) {
                    continue;
                }
                let access = self
                    .secrets
                    .get(&claude_secret(&a.id, ClaudeSecret::Access))?
                    .map(|s| s.expose().to_string());
                let refresh = self
                    .secrets
                    .get(&claude_secret(&a.id, ClaudeSecret::Refresh))?
                    .map(|s| s.expose().to_string());
                let api_key = self
                    .secrets
                    .get(&claude_secret(&a.id, ClaudeSecret::ApiKey))?
                    .map(|s| s.expose().to_string());
                if access.is_none() && refresh.is_none() && api_key.is_none() {
                    continue;
                }
                let expires_at = self.claude.access_expires_at(&a.id).ok().flatten();
                let mode = a.auth_mode.as_str();
                match opts.format {
                    BundleFormat::Cpa => {
                        if mode == "api_key" || (access.is_none() && refresh.is_none()) {
                            skip_acct("claude");
                            continue;
                        }
                        let mut cpa = Map::new();
                        cpa.insert("type".into(), Value::String("claude".into()));
                        cpa.insert("account_uuid".into(), Value::String(a.account_ref.clone()));
                        if let Some(ref em) = a.email {
                            cpa.insert("email".into(), Value::String(em.clone()));
                        }
                        if let Some(v) = access {
                            cpa.insert("access_token".into(), Value::String(v));
                        }
                        if let Some(v) = refresh {
                            cpa.insert("refresh_token".into(), Value::String(v));
                        }
                        if let Some(ref exp) = expires_at {
                            cpa.insert("expired".into(), Value::String(exp.clone()));
                        }
                        if let Some(org_type) = claude_org_type_from_plan(a.plan_type.as_deref()) {
                            cpa.insert("organization_type".into(), Value::String(org_type.into()));
                        }
                        if mode == "setup_token" {
                            cpa.insert("is_setup_token".into(), Value::Bool(true));
                            cpa.insert("scope".into(), Value::String("user:inference".into()));
                        }
                        let hash8 = short_sha256_hex(&a.account_ref);
                        let who = sanitize_filename_part(a.email.as_deref().unwrap_or(&a.label));
                        let stem = if who.is_empty() {
                            format!("claude-{hash8}")
                        } else {
                            format!("claude-{hash8}-{who}")
                        };
                        push_acct("claude", make_cpa_file(&stem, Value::Object(cpa))?);
                    }
                    BundleFormat::Sub2api => {
                        let mut creds = Map::new();
                        if mode == "api_key" {
                            if let Some(v) = api_key {
                                creds.insert("api_key".into(), Value::String(v));
                            }
                            creds.insert(
                                "base_url".into(),
                                Value::String("https://api.anthropic.com".into()),
                            );
                        } else {
                            creds.insert("token_type".into(), Value::String("Bearer".into()));
                            if let Some(v) = access {
                                creds.insert("access_token".into(), Value::String(v));
                            }
                            if let Some(v) = refresh {
                                creds.insert("refresh_token".into(), Value::String(v));
                            }
                            creds.insert(
                                "account_uuid".into(),
                                Value::String(a.account_ref.clone()),
                            );
                            if let Some(ref em) = a.email {
                                creds.insert("email_address".into(), Value::String(em.clone()));
                                creds.insert("email".into(), Value::String(em.clone()));
                            }
                            if let Some(ref exp) = expires_at {
                                creds.insert("expires_at".into(), Value::String(exp.clone()));
                            }
                            if mode == "setup_token" {
                                creds
                                    .insert("scope".into(), Value::String("user:inference".into()));
                            }
                        }
                        let s2a_type = match mode {
                            "setup_token" => "setup-token",
                            "api_key" => "apikey",
                            _ => "oauth",
                        };
                        push_acct(
                            "claude",
                            json!({
                                "name": truncate_s2a_name(&a.label, "claude"),
                                "notes": a.note,
                                "platform": "anthropic",
                                "type": s2a_type,
                                "credentials": creds,
                                "extra": { "email": a.email, "plan": a.plan_type },
                                "concurrency": if mode == "api_key" { 5 } else { 3 },
                                "priority": 1,
                            }),
                        );
                    }
                    BundleFormat::Nexus => {
                        let mut creds = Map::new();
                        if let Some(v) = access {
                            creds.insert("access_token".into(), Value::String(v));
                        }
                        if let Some(v) = refresh {
                            creds.insert("refresh_token".into(), Value::String(v));
                        }
                        if let Some(v) = api_key {
                            creds.insert("api_key".into(), Value::String(v));
                        }
                        creds.insert("account_uuid".into(), Value::String(a.account_ref.clone()));
                        if let Some(ref em) = a.email {
                            creds.insert("email".into(), Value::String(em.clone()));
                        }
                        if let Some(ref exp) = expires_at {
                            creds.insert("expires_at".into(), Value::String(exp.clone()));
                        }
                        push_acct(
                            "claude",
                            json!({
                                "platform": "claude",
                                "type": mode,
                                "name": a.label,
                                "email": a.email,
                                "plan": a.plan_type,
                                "enabled": a.enabled,
                                "note": a.note,
                                "credentials": creds,
                            }),
                        );
                    }
                }
            }
        }

        // 3. Antigravity
        if want_platform("antigravity") {
            for a in self.antigravity.list()? {
                if !want_id(a.id.as_str()) {
                    continue;
                }
                let access = self
                    .secrets
                    .get(&antigravity_secret(&a.id, AntigravitySecret::Access))?
                    .map(|s| s.expose().to_string());
                let refresh = self
                    .secrets
                    .get(&antigravity_secret(&a.id, AntigravitySecret::Refresh))?
                    .map(|s| s.expose().to_string());
                if access.is_none() && refresh.is_none() {
                    continue;
                }
                match opts.format {
                    BundleFormat::Cpa => {
                        let mut cpa = Map::new();
                        cpa.insert("type".into(), Value::String("antigravity".into()));
                        if let Some(ref em) = a.email {
                            cpa.insert("email".into(), Value::String(em.clone()));
                        }
                        if let Some(ref pid) = a.project_id {
                            cpa.insert("project_id".into(), Value::String(pid.clone()));
                        }
                        if let Some(ref tier) = a.tier {
                            cpa.insert("paid_tier".into(), Value::String(tier.clone()));
                        }
                        if let Some(v) = access {
                            cpa.insert("access_token".into(), Value::String(v));
                        }
                        if let Some(v) = refresh {
                            cpa.insert("refresh_token".into(), Value::String(v));
                        }
                        if let Some(ref exp) = a.access_expires_at {
                            cpa.insert("expired".into(), Value::String(exp.clone()));
                        }
                        let who = sanitize_filename_part(a.email.as_deref().unwrap_or(&a.label));
                        let stem = if who.is_empty() {
                            format!("antigravity-{}", short_sha256_hex(&a.account_ref))
                        } else {
                            format!("antigravity-{who}")
                        };
                        push_acct("antigravity", make_cpa_file(&stem, Value::Object(cpa))?);
                    }
                    BundleFormat::Sub2api => {
                        let mut creds = Map::new();
                        creds.insert("token_type".into(), Value::String("Bearer".into()));
                        if let Some(v) = access {
                            creds.insert("access_token".into(), Value::String(v));
                        }
                        if let Some(v) = refresh {
                            creds.insert("refresh_token".into(), Value::String(v));
                        }
                        if let Some(ref pid) = a.project_id {
                            creds.insert("project_id".into(), Value::String(pid.clone()));
                        }
                        if let Some(ref em) = a.email {
                            creds.insert("email".into(), Value::String(em.clone()));
                        }
                        if let Some(ref exp) = a.access_expires_at {
                            creds.insert("expires_at".into(), Value::String(exp.clone()));
                        }
                        push_acct(
                            "antigravity",
                            json!({
                                "name": truncate_s2a_name(&a.label, "antigravity"),
                                "notes": a.note,
                                "platform": "antigravity",
                                "type": "oauth",
                                "credentials": creds,
                                "extra": { "email": a.email, "project_id": a.project_id, "tier": a.tier },
                                "concurrency": 3,
                                "priority": 1,
                            }),
                        );
                    }
                    BundleFormat::Nexus => {
                        let mut creds = Map::new();
                        if let Some(v) = access {
                            creds.insert("access_token".into(), Value::String(v));
                        }
                        if let Some(v) = refresh {
                            creds.insert("refresh_token".into(), Value::String(v));
                        }
                        if let Some(ref pid) = a.project_id {
                            creds.insert("project_id".into(), Value::String(pid.clone()));
                        }
                        if let Some(ref em) = a.email {
                            creds.insert("email".into(), Value::String(em.clone()));
                        }
                        if let Some(ref exp) = a.access_expires_at {
                            creds.insert("expires_at".into(), Value::String(exp.clone()));
                        }
                        push_acct(
                            "antigravity",
                            json!({
                                "platform": "antigravity",
                                "type": "oauth",
                                "name": a.label,
                                "email": a.email,
                                "project_id": a.project_id,
                                "tier": a.tier,
                                "enabled": a.enabled,
                                "note": a.note,
                                "credentials": creds,
                            }),
                        );
                    }
                }
            }
        }

        // 4. Kiro
        if want_platform("kiro") {
            for a in self.kiro.list()? {
                if !want_id(a.id.as_str()) {
                    continue;
                }
                let access = self
                    .secrets
                    .get(&kiro_secret(&a.id, KiroSecret::Access))?
                    .map(|s| s.expose().to_string());
                let refresh = self
                    .secrets
                    .get(&kiro_secret(&a.id, KiroSecret::Refresh))?
                    .map(|s| s.expose().to_string());
                let client_id = self
                    .secrets
                    .get(&kiro_secret(&a.id, KiroSecret::ClientId))?
                    .map(|s| s.expose().to_string());
                let client_secret = self
                    .secrets
                    .get(&kiro_secret(&a.id, KiroSecret::ClientSecret))?
                    .map(|s| s.expose().to_string());
                if access.is_none() && refresh.is_none() {
                    continue;
                }
                match opts.format {
                    BundleFormat::Sub2api => {
                        skip_acct("kiro");
                    }
                    BundleFormat::Cpa => {
                        let mut cpa = Map::new();
                        cpa.insert("type".into(), Value::String("kiro".into()));
                        if let Some(ref em) = a.email {
                            cpa.insert("email".into(), Value::String(em.clone()));
                        }
                        if let Some(v) = access {
                            cpa.insert("access_token".into(), Value::String(v));
                        }
                        if let Some(v) = refresh {
                            cpa.insert("refresh_token".into(), Value::String(v));
                        }
                        if let Some(v) = client_id {
                            cpa.insert("client_id".into(), Value::String(v));
                        }
                        if let Some(v) = client_secret {
                            cpa.insert("client_secret".into(), Value::String(v));
                        }
                        if let Some(ref arn) = a.stored_profile_arn() {
                            cpa.insert("profile_arn".into(), Value::String(arn.clone()));
                        }
                        if let Some(ref m) = a.auth_method {
                            cpa.insert("auth_method".into(), Value::String(m.clone()));
                        }
                        if let Some(ref exp) = a.access_expires_at {
                            cpa.insert("expired".into(), Value::String(exp.clone()));
                        }
                        let hash8 = short_sha256_hex(&a.account_ref);
                        let who = sanitize_filename_part(a.email.as_deref().unwrap_or(&a.label));
                        let stem = if who.is_empty() {
                            format!("kiro-{hash8}")
                        } else {
                            format!("kiro-{hash8}-{who}")
                        };
                        push_acct("kiro", make_cpa_file(&stem, Value::Object(cpa))?);
                    }
                    BundleFormat::Nexus => {
                        let mut creds = Map::new();
                        if let Some(v) = access {
                            creds.insert("access_token".into(), Value::String(v));
                        }
                        if let Some(v) = refresh {
                            creds.insert("refresh_token".into(), Value::String(v));
                        }
                        if let Some(v) = client_id {
                            creds.insert("client_id".into(), Value::String(v));
                        }
                        if let Some(v) = client_secret {
                            creds.insert("client_secret".into(), Value::String(v));
                        }
                        if let Some(ref arn) = a.stored_profile_arn() {
                            creds.insert("profileArn".into(), Value::String(arn.clone()));
                        }
                        if let Some(ref m) = a.auth_method {
                            creds.insert("authMethod".into(), Value::String(m.clone()));
                        }
                        if let Some(ref em) = a.email {
                            creds.insert("email".into(), Value::String(em.clone()));
                        }
                        if let Some(ref exp) = a.access_expires_at {
                            creds.insert("expiresAt".into(), Value::String(exp.clone()));
                        }
                        push_acct(
                            "kiro",
                            json!({
                                "platform": "kiro",
                                "type": "oauth",
                                "name": a.label,
                                "email": a.email,
                                "enabled": a.enabled,
                                "note": a.note,
                                "notes": a.note,
                                "credentials": creds,
                            }),
                        );
                    }
                }
            }
        }

        // 5. Grok
        if want_platform("grok") {
            for a in self.grok.list()? {
                if !want_id(a.id.as_str()) {
                    continue;
                }
                let access = self
                    .secrets
                    .get(&grok_secret(&a.id, GrokSecret::Access))?
                    .map(|s| s.expose().to_string());
                let refresh = self
                    .secrets
                    .get(&grok_secret(&a.id, GrokSecret::Refresh))?
                    .map(|s| s.expose().to_string());
                let id_token = self
                    .secrets
                    .get(&grok_secret(&a.id, GrokSecret::IdToken))?
                    .map(|s| s.expose().to_string());
                let api_key = self
                    .secrets
                    .get(&grok_secret(&a.id, GrokSecret::ApiKey))?
                    .map(|s| s.expose().to_string());
                if access.is_none() && refresh.is_none() && api_key.is_none() {
                    continue;
                }
                let is_api_key = a.auth_kind.as_str() == "api_key";
                match opts.format {
                    BundleFormat::Cpa => {
                        if is_api_key || (access.is_none() && refresh.is_none()) {
                            skip_acct("grok");
                            continue;
                        }
                        let mut cpa = Map::new();
                        cpa.insert("type".into(), Value::String("xai".into()));
                        cpa.insert("auth_kind".into(), Value::String("oauth".into()));
                        cpa.insert("sub".into(), Value::String(a.account_ref.clone()));
                        if let Some(ref em) = a.email {
                            cpa.insert("email".into(), Value::String(em.clone()));
                        }
                        if let Some(v) = access {
                            cpa.insert("access_token".into(), Value::String(v));
                        }
                        if let Some(v) = refresh {
                            cpa.insert("refresh_token".into(), Value::String(v));
                        }
                        if let Some(v) = id_token {
                            cpa.insert("id_token".into(), Value::String(v));
                        }
                        if let Some(ref exp) = a.access_expires_at {
                            cpa.insert("expired".into(), Value::String(exp.clone()));
                        }
                        let id_seed = a.email.as_deref().unwrap_or(&a.account_ref);
                        let hash8 = short_sha256_hex(id_seed);
                        let who = sanitize_filename_part(id_seed);
                        let stem = if who.is_empty() {
                            format!("xai-{hash8}")
                        } else {
                            format!("xai-{who}-{hash8}")
                        };
                        push_acct("grok", make_cpa_file(&stem, Value::Object(cpa))?);
                    }
                    BundleFormat::Sub2api => {
                        let mut creds = Map::new();
                        if is_api_key {
                            if let Some(v) = api_key {
                                creds.insert("api_key".into(), Value::String(v));
                            }
                            creds.insert(
                                "base_url".into(),
                                Value::String("https://api.x.ai/v1".into()),
                            );
                        } else {
                            creds.insert("token_type".into(), Value::String("Bearer".into()));
                            creds.insert("sub".into(), Value::String(a.account_ref.clone()));
                            if let Some(ref em) = a.email {
                                creds.insert("email".into(), Value::String(em.clone()));
                            }
                            if let Some(v) = access {
                                creds.insert("access_token".into(), Value::String(v));
                            }
                            if let Some(v) = refresh {
                                creds.insert("refresh_token".into(), Value::String(v));
                            }
                            if let Some(v) = id_token {
                                creds.insert("id_token".into(), Value::String(v));
                            }
                            if let Some(ref exp) = a.access_expires_at {
                                creds.insert("expires_at".into(), Value::String(exp.clone()));
                            }
                        }
                        push_acct(
                            "grok",
                            json!({
                                "name": truncate_s2a_name(&a.label(), "grok"),
                                "notes": a.note,
                                "platform": "grok",
                                "type": if is_api_key { "apikey" } else { "oauth" },
                                "credentials": creds,
                                "extra": {
                                    "email": a.email,
                                    "plan_type": a.subscription_tier.as_ref().or(a.plan_type.as_ref()),
                                },
                                "concurrency": if is_api_key { 3 } else { 1 },
                                "priority": 1,
                            }),
                        );
                    }
                    BundleFormat::Nexus => {
                        let mut creds = Map::new();
                        if let Some(v) = access {
                            creds.insert("access_token".into(), Value::String(v));
                        }
                        if let Some(v) = refresh {
                            creds.insert("refresh_token".into(), Value::String(v));
                        }
                        if let Some(v) = id_token {
                            creds.insert("id_token".into(), Value::String(v));
                        }
                        if let Some(v) = api_key {
                            creds.insert("api_key".into(), Value::String(v));
                        }
                        if let Some(ref exp) = a.access_expires_at {
                            creds.insert("expires_at".into(), Value::String(exp.clone()));
                        }
                        push_acct(
                            "grok",
                            json!({
                                "platform": "grok",
                                "type": if is_api_key { "apikey" } else { "oauth" },
                                "name": a.label(),
                                "email": a.email,
                                "enabled": a.enabled,
                                "note": a.note,
                                "notes": a.note,
                                "credentials": creds,
                            }),
                        );
                    }
                }
            }
        }

        // 6. Qoder
        if want_platform("qoder") {
            for a in self.qoder.list()? {
                if !want_id(a.id.as_str()) {
                    continue;
                }
                let pat = self
                    .secrets
                    .get(&qoder_secret(&a.id, QoderSecret::Pat))?
                    .map(|s| s.expose().to_string());
                let Some(pat) = pat else { continue };
                if opts.format != BundleFormat::Nexus {
                    skip_acct("qoder");
                    continue;
                }
                push_acct(
                    "qoder",
                    json!({
                        "platform": "qoder",
                        "type": "pat",
                        "name": a.label,
                        "email": a.email,
                        "backend": a.backend.as_str(),
                        "enabled": a.enabled,
                        "note": a.note,
                        "credentials": {
                            "pat": pat,
                            "backend": a.backend.as_str(),
                        },
                    }),
                );
            }
        }

        // 7. ZCode
        if want_platform("zcode") {
            for a in self.zcode.list()? {
                if !want_id(a.id.as_str()) {
                    continue;
                }
                let api_key = self
                    .secrets
                    .get(&zcode_secret(&a.id, ZcodeSecret::ApiKey))?
                    .map(|s| s.expose().to_string());
                let jwt = self
                    .secrets
                    .get(&zcode_secret(&a.id, ZcodeSecret::Jwt))?
                    .map(|s| s.expose().to_string());
                if api_key.is_none() && jwt.is_none() {
                    continue;
                }
                match opts.format {
                    BundleFormat::Cpa => {
                        skip_acct("zcode");
                    }
                    BundleFormat::Sub2api => {
                        let Some(ak) = api_key else {
                            skip_acct("zcode");
                            continue;
                        };
                        let base_url = match a.provider {
                            ZcodeProvider::Bigmodel => "https://open.bigmodel.cn/api/anthropic",
                            ZcodeProvider::Zai => "https://api.z.ai/api/anthropic",
                        };
                        push_acct(
                            "zcode",
                            json!({
                                "name": truncate_s2a_name(&a.label, "zcode"),
                                "notes": a.note,
                                "platform": "zhipu",
                                "type": "apikey",
                                "credentials": {
                                    "api_key": ak,
                                    "base_url": base_url,
                                    "account_mode": "coding",
                                    "provider": a.provider.as_str(),
                                },
                                "concurrency": 3,
                                "priority": 1,
                            }),
                        );
                    }
                    BundleFormat::Nexus => {
                        let mut creds = Map::new();
                        if let Some(v) = api_key {
                            creds.insert("api_key".into(), Value::String(v));
                        }
                        if let Some(v) = jwt {
                            creds.insert("access_token".into(), Value::String(v));
                        }
                        creds.insert("provider".into(), Value::String(a.provider.as_str().into()));
                        push_acct(
                            "zcode",
                            json!({
                                "platform": "zcode",
                                "type": a.plan.as_str(),
                                "name": a.label,
                                "provider": a.provider.as_str(),
                                "enabled": a.enabled,
                                "note": a.note,
                                "credentials": creds,
                            }),
                        );
                    }
                }
            }
        }

        // 8. Gemini Web
        if want_platform("gemini-web") {
            for a in self.gemini_web.list()? {
                if !want_id(a.id.as_str()) {
                    continue;
                }
                let Ok(cookie) = self.gemini_web.cookie(a.id.as_str()) else {
                    continue;
                };
                if opts.format != BundleFormat::Nexus {
                    skip_acct("gemini-web");
                    continue;
                }
                push_acct(
                    "gemini-web",
                    json!({
                        "platform": "gemini-web",
                        "type": "cookie",
                        "name": a.label,
                        "email": a.email,
                        "enabled": a.enabled,
                        "note": a.note,
                        "credentials": {
                            "cookie": cookie.expose(),
                        },
                    }),
                );
            }
        }

        // 8b. 豆包工作
        if want_platform("doubao") {
            for a in self.doubao.list()? {
                if !want_id(a.id.as_str()) {
                    continue;
                }
                let Ok(cookie) = self.doubao.cookie(a.id.as_str()) else {
                    continue;
                };
                if opts.format != BundleFormat::Nexus {
                    skip_acct("doubao");
                    continue;
                }
                push_acct(
                    "doubao",
                    json!({
                        "platform": "doubao",
                        "type": "cookie",
                        "name": a.display_name.unwrap_or(a.label),
                        "enabled": a.enabled,
                        "note": a.note,
                        "credentials": {
                            "cookie": cookie.expose(),
                            "device_id": a.device_id,
                            "web_id": a.web_id,
                        },
                    }),
                );
            }
        }

        // 8c. WorkBuddy
        if want_platform("workbuddy") {
            for a in self.workbuddy.list()? {
                if !want_id(a.id.as_str()) {
                    continue;
                }
                let Some(access) = self.workbuddy.access_secret(a.id.as_str()) else {
                    continue;
                };
                if opts.format != BundleFormat::Nexus {
                    skip_acct("workbuddy");
                    continue;
                }
                let refresh = self.workbuddy.refresh_secret(a.id.as_str());
                push_acct(
                    "workbuddy",
                    json!({
                        "platform": "workbuddy",
                        "type": "oauth",
                        "backend": a.backend.as_str(),
                        "endpoint": a.endpoint,
                        "machineId": a.machine_id,
                        "name": a.nickname.clone().unwrap_or(a.label),
                        "email": a.email,
                        "enabled": a.enabled,
                        "note": a.note,
                        "account": {
                            "uid": a.uid,
                            "nickname": a.nickname,
                            "email": a.email,
                            "enterpriseId": a.enterprise_id,
                        },
                        "credentials": {
                            "accessToken": access.expose(),
                            "refreshToken": refresh.as_ref().map(|s| s.expose()),
                            "domain": a.domain,
                            "expiresAt": a.access_expires_at,
                        },
                    }),
                );
            }
        }

        // 8d. GitHub Copilot
        if want_platform("copilot") {
            for a in self.copilot.list()? {
                if !want_id(a.id.as_str()) {
                    continue;
                }
                let Ok(raw) = self.copilot.export_token_json(a.id.as_str()) else {
                    continue;
                };
                let Ok(mut v) = serde_json::from_str::<Value>(&raw) else {
                    continue;
                };
                match opts.format {
                    BundleFormat::Sub2api => {
                        skip_acct("copilot");
                    }
                    BundleFormat::Cpa => {
                        let Some(oauth_tok) = str_field(&v, &["oauth_token"]).map(str::to_string)
                        else {
                            skip_acct("copilot");
                            continue;
                        };
                        let mut cpa = Map::new();
                        cpa.insert("type".into(), Value::String("github-copilot".into()));
                        cpa.insert("access_token".into(), Value::String(oauth_tok.clone()));
                        cpa.insert("refresh_token".into(), Value::String(oauth_tok));
                        if let Some(ref login) = a.login {
                            cpa.insert("login".into(), Value::String(login.clone()));
                        }
                        if !a.github_host.trim().is_empty() {
                            cpa.insert("githubHost".into(), Value::String(a.github_host.clone()));
                        }
                        let who = sanitize_filename_part(a.login.as_deref().unwrap_or(&a.label));
                        let stem = if who.is_empty() {
                            format!("github-copilot-{}", short_sha256_hex(a.id.as_str()))
                        } else {
                            format!("github-copilot-{who}")
                        };
                        push_acct("copilot", make_cpa_file(&stem, Value::Object(cpa))?);
                    }
                    BundleFormat::Nexus => {
                        if let Some(obj) = v.as_object_mut() {
                            obj.insert("enabled".into(), Value::Bool(a.enabled));
                        }
                        push_acct("copilot", v);
                    }
                }
            }
        }

        // 8e. Trae
        if want_platform("trae") {
            for a in self.trae.list()? {
                if !want_id(a.id.as_str()) {
                    continue;
                }
                let Ok(raw) = self.trae.export_json(a.id.as_str()) else {
                    continue;
                };
                if opts.format != BundleFormat::Nexus {
                    skip_acct("trae");
                    continue;
                }
                if let Ok(mut v) = serde_json::from_str::<Value>(&raw) {
                    if let Some(obj) = v.as_object_mut() {
                        obj.insert("enabled".into(), Value::Bool(a.enabled));
                    }
                    push_acct("trae", v);
                }
            }
        }

        // 8f. Tabbit
        if want_platform("tabbit") {
            for a in self.tabbit.list()? {
                if !want_id(a.id.as_str()) {
                    continue;
                }
                let Ok(raw) = self.tabbit.export_json(a.id.as_str()) else {
                    continue;
                };
                if opts.format != BundleFormat::Nexus {
                    skip_acct("tabbit");
                    continue;
                }
                if let Ok(mut v) = serde_json::from_str::<Value>(&raw) {
                    if let Some(obj) = v.as_object_mut() {
                        obj.insert("enabled".into(), Value::Bool(a.enabled));
                    }
                    push_acct("tabbit", v);
                }
            }
        }

        // 8g. Amazon Quick
        if want_platform("quick") {
            for a in self.quick.list()? {
                if !want_id(a.id.as_str()) {
                    continue;
                }
                let Ok(raw) = self.quick.export_json(a.id.as_str()) else {
                    continue;
                };
                if opts.format != BundleFormat::Nexus {
                    skip_acct("quick");
                    continue;
                }
                if let Ok(mut v) = serde_json::from_str::<Value>(&raw) {
                    if let Some(obj) = v.as_object_mut() {
                        obj.insert("enabled".into(), Value::Bool(a.enabled));
                    }
                    push_acct("quick", v);
                }
            }
        }

        // 8h. Kimi Work
        if want_platform("kimi-work") {
            for a in self.kimi_work.list()? {
                if !want_id(a.id.as_str()) {
                    continue;
                }
                let Ok(raw) = self.kimi_work.export_json(a.id.as_str()) else {
                    continue;
                };
                if opts.format != BundleFormat::Nexus {
                    skip_acct("kimi-work");
                    continue;
                }
                if let Ok(mut v) = serde_json::from_str::<Value>(&raw) {
                    if let Some(obj) = v.as_object_mut() {
                        obj.insert("enabled".into(), Value::Bool(a.enabled));
                    }
                    push_acct("kimi-work", v);
                }
            }
        }

        // 8i. MiniMax Code
        if want_platform("minimax-code") {
            for a in self.minimax.list()? {
                if !want_id(a.id.as_str()) {
                    continue;
                }
                let Ok(raw) = self.minimax.export_json(a.id.as_str()) else {
                    continue;
                };
                if opts.format != BundleFormat::Nexus {
                    skip_acct("minimax-code");
                    continue;
                }
                if let Ok(mut v) = serde_json::from_str::<Value>(&raw) {
                    if let Some(obj) = v.as_object_mut() {
                        obj.insert("enabled".into(), Value::Bool(a.enabled));
                    }
                    push_acct("minimax-code", v);
                }
            }
        }

        // 8j. StepCode
        if want_platform("stepcode") {
            for a in self.stepcode.list()? {
                if !want_id(a.id.as_str()) {
                    continue;
                }
                let Ok(raw) = self.stepcode.export_json(a.id.as_str()) else {
                    continue;
                };
                if opts.format != BundleFormat::Nexus {
                    skip_acct("stepcode");
                    continue;
                }
                if let Ok(mut v) = serde_json::from_str::<Value>(&raw) {
                    if let Some(obj) = v.as_object_mut() {
                        obj.insert("enabled".into(), Value::Bool(a.enabled));
                    }
                    push_acct("stepcode", v);
                }
            }
        }

        // 8k. CatPaw
        if want_platform("catpaw") {
            for a in self.catpaw.list()? {
                if !want_id(a.id.as_str()) {
                    continue;
                }
                let Ok(raw) = self.catpaw.export_json(a.id.as_str()) else {
                    continue;
                };
                if opts.format != BundleFormat::Nexus {
                    skip_acct("catpaw");
                    continue;
                }
                if let Ok(mut v) = serde_json::from_str::<Value>(&raw) {
                    if let Some(obj) = v.as_object_mut() {
                        obj.insert("enabled".into(), Value::Bool(a.enabled));
                    }
                    push_acct("catpaw", v);
                }
            }
        }

        // 9. Cursor
        if want_platform("cursor") {
            for a in self.accounts.repo.list()? {
                if !want_id(a.id.as_str()) {
                    continue;
                }
                let refresh = self
                    .secrets
                    .get(&account_secret(&a.id, AccountSecret::Refresh))?
                    .map(|s| s.expose().to_string());
                let access = self
                    .secrets
                    .get(&account_secret(&a.id, AccountSecret::Access))?
                    .map(|s| s.expose().to_string());
                let api_key = self
                    .secrets
                    .get(&account_secret(&a.id, AccountSecret::ApiKey))?
                    .map(|s| s.expose().to_string());
                let cursor_pw = self
                    .secrets
                    .get(&account_secret(&a.id, AccountSecret::CursorPassword))?
                    .map(|s| s.expose().to_string());
                if refresh.is_none() && access.is_none() && api_key.is_none() {
                    continue;
                }
                if opts.format != BundleFormat::Nexus {
                    skip_acct("cursor");
                    continue;
                }
                let mut creds = Map::new();
                if let Some(v) = access {
                    creds.insert("access_token".into(), Value::String(v));
                }
                if let Some(v) = refresh {
                    creds.insert("refresh_token".into(), Value::String(v));
                }
                if let Some(v) = api_key {
                    creds.insert("api_key".into(), Value::String(v));
                }
                if let Some(v) = cursor_pw {
                    creds.insert("cursor_password".into(), Value::String(v));
                }
                push_acct(
                    "cursor",
                    json!({
                        "platform": "cursor",
                        "type": "oauth",
                        "name": a.email,
                        "email": a.email,
                        "note": a.note,
                        "credentials": creds,
                    }),
                );
            }
        }

        // 10. API Key Providers
        if want_platform("provider") {
            for p in key_providers::list(&self.db)? {
                if !want_id(&p.id) {
                    continue;
                }
                let Some(secret) = self.secrets.get(&key_provider_secret(&p.id))? else {
                    continue;
                };
                match opts.format {
                    BundleFormat::Cpa => {
                        skip_acct("provider");
                    }
                    BundleFormat::Sub2api => {
                        let url_lower = p.base_url.to_ascii_lowercase();
                        let s2a_plat = if p.api_format == ApiFormat::Gemini {
                            "gemini"
                        } else if p.api_format == ApiFormat::Anthropic {
                            "anthropic"
                        } else if url_lower.contains("deepseek.com") {
                            "deepseek"
                        } else if url_lower.contains("moonshot.cn")
                            || url_lower.contains("kimi.com")
                        {
                            "kimi"
                        } else if url_lower.contains("bigmodel.cn") {
                            "zhipu"
                        } else if url_lower.contains("minimax") {
                            "minimax"
                        } else if url_lower.contains("ollama.com") {
                            "ollama_cloud"
                        } else {
                            "openai"
                        };
                        let mut model_mapping = Map::new();
                        for m in &p.models {
                            model_mapping.insert(m.clone(), Value::String(m.clone()));
                        }
                        let creds = json!({
                            "api_key": secret.expose(),
                            "base_url": p.base_url,
                            "api_format": p.api_format.as_str(),
                            "auth_field": p.auth_field.as_str(),
                            "models": p.models,
                            "model_mapping": model_mapping,
                            "website": p.website,
                        });
                        push_acct(
                            "provider",
                            json!({
                                "name": truncate_s2a_name(&p.name, "provider"),
                                "platform": s2a_plat,
                                "type": "apikey",
                                "credentials": creds,
                                "extra": { "allowed_models": p.models },
                                "concurrency": 5,
                                "priority": 1,
                            }),
                        );
                    }
                    BundleFormat::Nexus => {
                        let creds = json!({
                            "api_key": secret.expose(),
                            "base_url": p.base_url,
                            "api_format": p.api_format.as_str(),
                            "auth_field": p.auth_field.as_str(),
                            "models": p.models,
                            "website": p.website,
                        });
                        push_acct(
                            "provider",
                            json!({
                                "platform": "provider",
                                "type": "apikey",
                                "id": p.id,
                                "name": p.name,
                                "enabled": p.enabled,
                                "credentials": creds,
                            }),
                        );
                    }
                }
            }
        }

        let total = accounts_json.len();
        let rendered = match opts.format {
            BundleFormat::Cpa => {
                if files.len() == 1 {
                    files[0].json.clone()
                } else {
                    serde_json::to_string_pretty(&accounts_json)
                        .map_err(|e| AppError::internal(format!("序列化导出 JSON 失败：{e}")))?
                }
            }
            BundleFormat::Sub2api => {
                let envelope = json!({
                    "type": SUB2API_BUNDLE_TYPE,
                    "version": 1,
                    "exported_at": now_iso(),
                    "proxies": [],
                    "accounts": accounts_json,
                });
                serde_json::to_string_pretty(&envelope)
                    .map_err(|e| AppError::internal(format!("序列化导出 JSON 失败：{e}")))?
            }
            BundleFormat::Nexus => {
                let envelope = json!({
                    "type": NEXUS_BUNDLE_TYPE,
                    "version": 1,
                    "exported_at": now_iso(),
                    "accounts": accounts_json,
                });
                serde_json::to_string_pretty(&envelope)
                    .map_err(|e| AppError::internal(format!("序列化导出 JSON 失败：{e}")))?
            }
        };

        Ok(BundleExportResult {
            format: opts.format,
            total,
            by_platform,
            skipped,
            skipped_by_platform,
            has_single_use_refresh,
            json: rendered,
            files,
        })
    }

    /// 跨平台万能导入：自动嗅探 JSON 包、单文件、数组、多行文本并落库，可选自动创建/并入通道。
    pub async fn import_bundle(&self, opts: BundleImportOptions) -> Result<BundleImportResult> {
        let raw = opts.text.trim();
        if raw.is_empty() {
            return Err(AppError::invalid("导入内容为空。"));
        }
        let hint = opts
            .platform
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"));
        let global_note = opts
            .note
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let mut result = BundleImportResult::default();
        let mut touched_platforms: BTreeSet<String> = BTreeSet::new();
        let mut newly_imported_ids: BTreeMap<String, Vec<String>> = BTreeMap::new();

        // 先尝试按 JSON 流解析（兼容整包 JSON、JSON 数组、NDJSON、多个 JSON 文件直接拼接）
        let mut json_items: Vec<Value> = Vec::new();
        let mut parsed_any_json = false;
        if raw.starts_with('{') || raw.starts_with('[') {
            let stream = serde_json::Deserializer::from_str(raw).into_iter::<Value>();
            for item in stream {
                match item {
                    Ok(v) => {
                        parsed_any_json = true;
                        flatten_json_entries(v, &mut json_items);
                    }
                    Err(_) => break,
                }
            }
        }

        if parsed_any_json {
            for item in json_items {
                let Some(plat) = classify_json_item(&item, hint) else {
                    if let Some((unsupported_plat, reason)) = unsupported_external_reason(&item) {
                        Self::record_import_err(&mut result, unsupported_plat, reason);
                    } else {
                        Self::record_import_err(
                            &mut result,
                            "unknown",
                            "有一条 JSON 记录无法识别所属平台（缺少特征凭证字段）".to_string(),
                        );
                    }
                    continue;
                };
                let item_note = global_note
                    .map(str::to_string)
                    .or_else(|| str_field(&item, &["note", "notes"]).map(str::to_string));
                let before_ids = self.snapshot_platform_ids(plat);
                match self
                    .import_one_json_item(plat, &item, item_note.as_deref())
                    .await
                {
                    Ok(n) if n > 0 => {
                        let added = self.diff_and_apply_item_enabled(plat, &before_ids, &item);
                        newly_imported_ids
                            .entry(plat.to_string())
                            .or_default()
                            .extend(added);
                        Self::record_import_ok(&mut result, plat, n);
                        touched_platforms.insert(plat.to_string());
                    }
                    Ok(_) => {}
                    Err(e) => {
                        Self::record_import_err(&mut result, plat, e.message);
                    }
                }
            }
        } else {
            for line in raw.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                if trimmed.starts_with('{') || trimmed.starts_with('[') {
                    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                        let mut sub = Vec::new();
                        flatten_json_entries(v, &mut sub);
                        for item in sub {
                            if let Some(plat) = classify_json_item(&item, hint) {
                                let before_ids = self.snapshot_platform_ids(plat);
                                match self.import_one_json_item(plat, &item, global_note).await {
                                    Ok(n) if n > 0 => {
                                        let added = self.diff_and_apply_item_enabled(
                                            plat,
                                            &before_ids,
                                            &item,
                                        );
                                        newly_imported_ids
                                            .entry(plat.to_string())
                                            .or_default()
                                            .extend(added);
                                        Self::record_import_ok(&mut result, plat, n);
                                        touched_platforms.insert(plat.to_string());
                                    }
                                    Ok(_) => {}
                                    Err(e) => Self::record_import_err(&mut result, plat, e.message),
                                }
                            } else if let Some((unsupported_plat, reason)) =
                                unsupported_external_reason(&item)
                            {
                                Self::record_import_err(&mut result, unsupported_plat, reason);
                            } else {
                                Self::record_import_err(
                                    &mut result,
                                    "unknown",
                                    "有一条 JSON 记录无法识别所属平台（缺少特征凭证字段）"
                                        .to_string(),
                                );
                            }
                        }
                        continue;
                    }
                }
                let Some(plat) = classify_plain_line(trimmed, hint) else {
                    Self::record_import_err(
                        &mut result,
                        hint.unwrap_or("unknown"),
                        format!(
                            "无法识别该行凭证格式：{}",
                            trimmed.chars().take(28).collect::<String>()
                        ),
                    );
                    continue;
                };
                let before_ids = self.snapshot_platform_ids(plat);
                match self.import_one_plain_line(plat, trimmed, global_note).await {
                    Ok(n) if n > 0 => {
                        let after_ids = self.snapshot_platform_ids(plat);
                        newly_imported_ids
                            .entry(plat.to_string())
                            .or_default()
                            .extend(after_ids.difference(&before_ids).cloned());
                        Self::record_import_ok(&mut result, plat, n);
                        touched_platforms.insert(plat.to_string());
                    }
                    Ok(_) => {}
                    Err(e) => Self::record_import_err(&mut result, plat, e.message),
                }
            }
        }

        if result.accepted == 0 {
            let first = result
                .errors
                .first()
                .cloned()
                .unwrap_or_else(|| "未发现有效账号凭证。".to_string());
            return Err(AppError::invalid(format!("未能导入任何账号：{first}")).with_hint(
                "支持 nexus-accounts / sub2api-data 整包 JSON、CLIProxyAPI JSON、~/.codex/auth.json、~/.claude/.credentials.json 或批量凭证行。",
            ));
        }

        if opts.auto_channel {
            for plat in &touched_platforms {
                let added = newly_imported_ids.get(plat).cloned().unwrap_or_default();
                let ensured = if !added.is_empty() {
                    self.ensure_accounts_in_default_channel(plat, &added)
                } else if self.store.list().into_iter().all(|c| c.platform != *plat) {
                    // 原地覆盖已有账号且该平台尚未建立任何通道时，仍为其建立初始通道。
                    self.ensure_platform_channel_enrolled(plat)
                } else {
                    Ok(None)
                };
                if let Ok(Some(ch_id)) = ensured {
                    if !result.ensured_channels.contains(&ch_id) {
                        result.ensured_channels.push(ch_id);
                    }
                }
            }
            self.rebuild();
        }

        result.default_channel = self.settings().default_channel;
        Ok(result)
    }

    fn snapshot_platform_ids(&self, plat: &str) -> BTreeSet<String> {
        if plat == "cursor" {
            return self
                .accounts
                .repo
                .list()
                .unwrap_or_default()
                .into_iter()
                .map(|a| a.id.as_str().to_string())
                .collect();
        }
        self.channel_accounts(plat)
            .unwrap_or_default()
            .into_iter()
            .map(|a| a.id)
            .collect()
    }

    fn item_explicit_disabled(item: &Value) -> bool {
        if item.get("enabled").and_then(Value::as_bool) == Some(false) {
            return true;
        }
        if item.get("disabled").and_then(Value::as_bool) == Some(true) {
            return true;
        }
        str_field(item, &["status"]).is_some_and(|s| {
            s.eq_ignore_ascii_case("disabled") || s.eq_ignore_ascii_case("inactive")
        })
    }

    fn set_platform_account_enabled(&self, plat: &str, id: &str, enabled: bool) {
        match plat {
            "chatgpt" => {
                let _ = self.chatgpt.set_enabled(
                    &nexus_core::ChatGptAccountId::from_raw(id.to_string()),
                    enabled,
                );
            }
            "claude" => {
                let _ = self.claude.set_enabled(
                    &nexus_core::ClaudeAccountId::from_raw(id.to_string()),
                    enabled,
                );
            }
            "antigravity" => {
                let _ = self.antigravity.set_enabled(id, enabled);
            }
            "kiro" => {
                let _ = self.kiro.set_enabled(
                    &nexus_core::KiroAccountId::from_raw(id.to_string()),
                    enabled,
                );
            }
            "grok" => {
                let _ = self.grok.set_enabled(
                    &nexus_core::GrokAccountId::from_raw(id.to_string()),
                    enabled,
                );
            }
            "qoder" => {
                let _ = self.qoder.set_enabled(
                    &nexus_core::QoderAccountId::from_raw(id.to_string()),
                    enabled,
                );
            }
            "zcode" => {
                let _ = self.zcode.set_enabled(
                    &nexus_core::ZcodeAccountId::from_raw(id.to_string()),
                    enabled,
                );
            }
            "gemini-web" => {
                let _ = self.gemini_web.set_enabled(id, enabled);
            }
            "doubao" => {
                let _ = self.doubao.set_enabled(id, enabled);
            }
            "workbuddy" => {
                let _ = self.workbuddy.set_enabled(id, enabled);
            }
            "copilot" => {
                let _ = self.copilot.set_enabled(id, enabled);
            }
            "trae" => {
                let _ = self.trae.set_enabled(id, enabled);
            }
            "tabbit" => {
                let _ = self.tabbit.set_enabled(id, enabled);
            }
            "quick" => {
                let _ = self.quick.set_enabled(id, enabled);
            }
            "kimi-work" => {
                let _ = self.kimi_work.set_enabled(
                    &nexus_core::KimiWorkAccountId::from_raw(id.to_string()),
                    enabled,
                );
            }
            "minimax-code" => {
                let _ = self.minimax.set_enabled(
                    &nexus_core::MinimaxAccountId::from_raw(id.to_string()),
                    enabled,
                );
            }
            "stepcode" => {
                let _ = self.stepcode.set_enabled(
                    &nexus_core::StepcodeAccountId::from_raw(id.to_string()),
                    enabled,
                );
            }
            "catpaw" => {
                let _ = self.catpaw.set_enabled(
                    &nexus_core::CatpawAccountId::from_raw(id.to_string()),
                    enabled,
                );
            }
            "provider" => {
                let _ = key_providers::set_enabled(&self.db, id, enabled);
            }
            _ => {}
        }
    }

    fn diff_and_apply_item_enabled(
        &self,
        plat: &str,
        before_ids: &BTreeSet<String>,
        item: &Value,
    ) -> Vec<String> {
        let after_ids = self.snapshot_platform_ids(plat);
        let added: Vec<String> = after_ids.difference(before_ids).cloned().collect();
        if Self::item_explicit_disabled(item) {
            for id in &added {
                self.set_platform_account_enabled(plat, id, false);
            }
        }
        added
    }

    fn record_import_ok(res: &mut BundleImportResult, plat: &str, count: usize) {
        res.accepted += count;
        res.by_platform
            .entry(plat.to_string())
            .or_default()
            .accepted += count;
    }

    fn record_import_err(res: &mut BundleImportResult, plat: &str, msg: String) {
        res.failed += 1;
        let entry = res.by_platform.entry(plat.to_string()).or_default();
        entry.failed += 1;
        if entry.errors.len() < 5 {
            entry.errors.push(msg.clone());
        }
        if res.errors.len() < 10 {
            res.errors.push(format!("[{plat}] {msg}"));
        }
    }

    async fn import_one_json_item(
        &self,
        plat: &str,
        item: &Value,
        note: Option<&str>,
    ) -> Result<usize> {
        let creds = item
            .get("credentials")
            .filter(|v| v.is_object())
            .unwrap_or(item);
        let serialized = serde_json::to_string(item)
            .map_err(|e| AppError::internal(format!("序列化条目失败：{e}")))?;

        match plat {
            "chatgpt" => {
                let outcome = self.chatgpt.import_dump(&serialized, note).await?;
                Ok((outcome.created + outcome.updated) as usize)
            }
            "claude" => {
                let report = self.claude.import_text(&serialized, note).await?;
                Ok(report.accounts.len())
            }
            "antigravity" => {
                let _acct = self
                    .antigravity
                    .import_text(&serialized, note.map(str::to_string))
                    .await?;
                Ok(1)
            }
            "kiro" => {
                let report = self.kiro.import_dump(&serialized, note).await?;
                Ok(report.accepted as usize)
            }
            "grok" => {
                if let Some(api_key) =
                    str_field(creds, &["api_key", "apiKey"]).filter(|k| k.starts_with("xai-"))
                {
                    self.grok.import_text(api_key, note).await?;
                } else if let Some(store_key) = item
                    .get(nexus_grok::service::API_KEY_AUTH_SCOPE)
                    .and_then(|e| e.get("key"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|k| k.starts_with("xai-"))
                {
                    if nexus_grok::parse_import_text(&serialized).is_none() {
                        self.grok.import_text(store_key, note).await?;
                    } else {
                        self.grok.import_text(&serialized, note).await?;
                    }
                } else {
                    let target = if item.get("credentials").is_some() {
                        serde_json::to_string(creds).unwrap_or(serialized)
                    } else {
                        serialized
                    };
                    self.grok.import_text(&target, note).await?;
                }
                Ok(1)
            }
            "qoder" => {
                let pat = str_field(creds, &["pat", "token", "api_key"])
                    .ok_or_else(|| AppError::invalid("Qoder JSON 缺少 `pat` 字段"))?;
                let backend_str = str_field(creds, &["backend"])
                    .or_else(|| str_field(item, &["backend"]))
                    .unwrap_or("global");
                let report = self
                    .qoder
                    .import_text(pat, QoderBackend::parse(backend_str), note)
                    .await?;
                Ok(report.accounts.len())
            }
            "zcode" => {
                let token = str_field(
                    creds,
                    &["api_key", "apiKey", "access_token", "jwt", "token"],
                )
                .ok_or_else(|| AppError::invalid("ZCode JSON 缺少 `api_key` 或 `jwt` 字段"))?;
                let base_url_hint = str_field(creds, &["base_url", "baseUrl"])
                    .or_else(|| str_field(item, &["base_url", "baseUrl"]))
                    .unwrap_or("");
                let prov_str = str_field(creds, &["provider"])
                    .or_else(|| str_field(item, &["provider"]))
                    .unwrap_or_else(|| {
                        if base_url_hint.to_ascii_lowercase().contains("bigmodel.cn") {
                            "bigmodel"
                        } else {
                            "zai"
                        }
                    });
                let report = self
                    .zcode
                    .import_text(token, ZcodeProvider::parse(prov_str), note)?;
                Ok(report.created + report.updated)
            }
            "gemini-web" => {
                let cookie = str_field(creds, &["cookie"])
                    .ok_or_else(|| AppError::invalid("Gemini-Web JSON 缺少 `cookie` 字段"))?;
                let email = str_field(item, &["email"])
                    .or_else(|| str_field(creds, &["email"]))
                    .map(str::to_string);
                self.gemini_web
                    .import_cookie(cookie, email, note.map(str::to_string))?;
                Ok(1)
            }
            "doubao" => {
                let raw_json = item.to_string();
                let cookie_src = str_field(creds, &["cookie"])
                    .or_else(|| str_field(item, &["cookie"]))
                    .map(|_| raw_json.as_str())
                    .ok_or_else(|| AppError::invalid("豆包工作 JSON 缺少 `cookie` 字段"))?;
                let name = str_field(item, &["name", "displayName"])
                    .or_else(|| str_field(creds, &["name"]))
                    .map(str::to_string);
                self.doubao
                    .import_cookie(cookie_src, name, note.map(str::to_string))?;
                Ok(1)
            }
            "workbuddy" => {
                let backend = str_field(item, &["backend"])
                    .or_else(|| str_field(creds, &["backend"]))
                    .map(nexus_workbuddy::WorkbuddyBackend::parse);
                self.workbuddy
                    .import_json(&item.to_string(), backend, note.map(str::to_string))?;
                Ok(1)
            }
            "copilot" => {
                let tok = str_field(
                    creds,
                    &[
                        "oauth_token",
                        "github_token",
                        "githubToken",
                        "refresh_token",
                        "access_token",
                        "token",
                    ],
                );
                let host = str_field(item, &["githubHost", "github_host", "enterpriseUrl"])
                    .or_else(|| str_field(creds, &["githubHost", "github_host", "enterpriseUrl"]));
                let label = str_field(item, &["login", "name"]).map(str::to_string);
                if let Some(t) = tok {
                    self.copilot
                        .import_token_or_json(t, host, label, note.map(str::to_string))
                        .await?;
                } else {
                    self.copilot
                        .import_token_or_json(
                            &item.to_string(),
                            host,
                            label,
                            note.map(str::to_string),
                        )
                        .await?;
                }
                Ok(1)
            }
            "trae" => {
                let backend = str_field(item, &["backend"])
                    .or_else(|| str_field(creds, &["backend"]))
                    .map(nexus_trae::TraeBackend::from_raw);
                self.trae
                    .import_json(&item.to_string(), backend, note.map(str::to_string))
                    .await?;
                Ok(1)
            }
            "tabbit" => {
                let site = str_field(item, &["site"]).or_else(|| str_field(creds, &["site"]));
                self.tabbit
                    .import_cookie_or_json(&item.to_string(), site, None, note.map(str::to_string))
                    .await?;
                Ok(1)
            }
            "quick" => {
                self.quick
                    .import_json(&item.to_string(), note.map(str::to_string))
                    .await?;
                Ok(1)
            }
            "kimi-work" => {
                let rep = self.kimi_work.import_text(&item.to_string(), note).await?;
                Ok(rep.accounts.len().max(1))
            }
            "minimax-code" => {
                let region = str_field(item, &["region"])
                    .or_else(|| str_field(creds, &["region"]))
                    .map(nexus_minimax::MinimaxRegion::parse)
                    .unwrap_or(nexus_minimax::MinimaxRegion::Cn);
                self.minimax
                    .import_text(&item.to_string(), region, note)
                    .await?;
                Ok(1)
            }
            "stepcode" => {
                let backend = str_field(item, &["backend"])
                    .or_else(|| str_field(creds, &["profile", "backend"]))
                    .map(nexus_stepcode::StepcodeBackend::parse);
                let rep = self
                    .stepcode
                    .import_text(&item.to_string(), backend, note)
                    .await?;
                Ok(rep.accounts.len().max(1))
            }
            "catpaw" => {
                let rep = self.catpaw.import_text(&item.to_string(), note).await?;
                Ok(rep.accounts.len().max(1))
            }
            "cursor" => {
                let email = str_field(item, &["email", "name"])
                    .or_else(|| str_field(creds, &["email"]))
                    .unwrap_or("");
                let token = str_field(
                    creds,
                    &[
                        "refresh_token",
                        "refreshToken",
                        "access_token",
                        "accessToken",
                        "api_key",
                        "apiKey",
                    ],
                )
                .ok_or_else(|| AppError::invalid("Cursor JSON 缺少 token 字段"))?;
                let pw = str_field(creds, &["cursor_password", "cursorPassword"]);
                let line = match (email.is_empty(), pw) {
                    (false, Some(p)) => format!("{email}----{p}----{token}"),
                    (false, None) => format!("{email}----{token}"),
                    (true, _) => token.to_string(),
                };
                self.import_cursor_lines(&line, note)
            }
            "provider" => {
                let raw_plat = str_field(item, &["platform", "vendor"]).unwrap_or("");
                let preset = builtin_provider_preset(raw_plat, creds);
                let name = str_field(item, &["name", "prefix"])
                    .or_else(|| str_field(creds, &["name"]))
                    .unwrap_or_else(|| {
                        if !raw_plat.is_empty() && !raw_plat.eq_ignore_ascii_case("provider") {
                            raw_plat
                        } else {
                            "导入供应商"
                        }
                    })
                    .to_string();
                let base_url = str_field(creds, &["base_url", "baseUrl"])
                    .or_else(|| str_field(item, &["base_url", "baseUrl"]))
                    .or_else(|| preset.map(|(u, _)| u))
                    .ok_or_else(|| AppError::invalid("API 供应商缺少 `base_url`"))?
                    .to_string();
                let api_key = str_field(creds, &["api_key", "apiKey"])
                    .or_else(|| str_field(item, &["api_key", "apiKey"]))
                    .ok_or_else(|| AppError::invalid("API 供应商缺少 `api_key`"))?
                    .to_string();
                let api_format = if let Some(explicit_fmt) = str_field(
                    creds,
                    &["api_format", "apiFormat", "api_protocol", "apiProtocol"],
                )
                .or_else(|| {
                    str_field(
                        item,
                        &["api_format", "apiFormat", "api_protocol", "apiProtocol"],
                    )
                }) {
                    match explicit_fmt.to_ascii_lowercase().as_str() {
                        "anthropic" | "anthropic_messages" | "messages" => ApiFormat::Anthropic,
                        "openai_responses" | "responses" => ApiFormat::OpenaiResponses,
                        "gemini" | "google" | "google_gemini" => ApiFormat::Gemini,
                        _ => ApiFormat::OpenaiChat,
                    }
                } else if let Some((_, preset_fmt)) = preset {
                    preset_fmt
                } else {
                    match raw_plat.to_ascii_lowercase().as_str() {
                        "anthropic" | "typesafe" => ApiFormat::Anthropic,
                        "openai_responses" | "responses" => ApiFormat::OpenaiResponses,
                        "gemini" | "google" | "google_gemini" => ApiFormat::Gemini,
                        _ => ApiFormat::OpenaiChat,
                    }
                };
                let auth_raw =
                    str_field(creds, &["auth_field", "authField"]).unwrap_or("auth_token");
                let auth_field = if auth_raw.eq_ignore_ascii_case("api_key")
                    || auth_raw.eq_ignore_ascii_case("x-api-key")
                    || auth_raw.eq_ignore_ascii_case("x-goog-api-key")
                {
                    AuthField::ApiKey
                } else {
                    AuthField::AuthToken
                };
                let mut models: Vec<String> = Vec::new();
                fn push_unique_model(models: &mut Vec<String>, m: &str) {
                    let t = m.trim();
                    if !t.is_empty() && !models.iter().any(|existing| existing == t) {
                        models.push(t.to_string());
                    }
                }
                for arr_opt in [
                    creds.get("models"),
                    item.get("models"),
                    item.get("extra").and_then(|e| e.get("allowed_models")),
                    creds.get("allowed_models"),
                ] {
                    if let Some(arr) = arr_opt.and_then(Value::as_array) {
                        for entry in arr {
                            if let Some(s) = entry.as_str() {
                                push_unique_model(&mut models, s);
                            } else if let Some(s) = str_field(entry, &["name", "id", "alias"]) {
                                push_unique_model(&mut models, s);
                            }
                        }
                    }
                }
                if models.is_empty() {
                    for map_opt in [
                        creds.get("model_mapping"),
                        creds.get("model_aliases"),
                        item.get("model_aliases"),
                    ] {
                        if let Some(mapping) = map_opt.and_then(Value::as_object) {
                            for k in mapping.keys() {
                                push_unique_model(&mut models, k);
                            }
                        }
                    }
                }
                if models.is_empty() {
                    models.push(match api_format {
                        ApiFormat::Anthropic => "claude-sonnet-4-5".to_string(),
                        ApiFormat::Gemini => "gemini-2.5-pro".to_string(),
                        _ => "gpt-4.1".to_string(),
                    });
                }
                let website = str_field(creds, &["website"])
                    .or_else(|| str_field(item, &["website"]))
                    .map(str::to_string);
                let existing_id = str_field(item, &["id"])
                    .and_then(|id| key_providers::get(&self.db, id).ok().map(|p| p.id))
                    .or_else(|| {
                        key_providers::find_by_name(&self.db, &name)
                            .ok()
                            .flatten()
                            .map(|p| p.id)
                    });
                key_providers::save(
                    &self.db,
                    self.secrets.as_ref(),
                    KeyProviderInput {
                        id: existing_id,
                        name,
                        website,
                        base_url,
                        api_format,
                        auth_field,
                        models,
                        enabled: item.get("enabled").and_then(Value::as_bool),
                        api_key: Some(api_key),
                    },
                )?;
                Ok(1)
            }
            other => Err(AppError::invalid(format!("不支持导入平台 `{other}`"))),
        }
    }

    async fn import_one_plain_line(
        &self,
        plat: &str,
        line: &str,
        note: Option<&str>,
    ) -> Result<usize> {
        match plat {
            "chatgpt" => {
                let out = self.chatgpt.import_dump(line, note).await?;
                Ok((out.created + out.updated) as usize)
            }
            "claude" => {
                let rep = self.claude.import_text(line, note).await?;
                Ok(rep.accounts.len())
            }
            "antigravity" => {
                self.antigravity
                    .import_text(line, note.map(str::to_string))
                    .await?;
                Ok(1)
            }
            "kiro" => {
                let rep = self.kiro.import_dump(line, note).await?;
                Ok(rep.accepted as usize)
            }
            "grok" => {
                self.grok.import_text(line, note).await?;
                Ok(1)
            }
            "qoder" => {
                let rep = self
                    .qoder
                    .import_text(line, QoderBackend::Global, note)
                    .await?;
                Ok(rep.accounts.len())
            }
            "zcode" => {
                let rep = self.zcode.import_text(line, ZcodeProvider::Zai, note)?;
                Ok(rep.created + rep.updated)
            }
            "gemini-web" => {
                self.gemini_web
                    .import_cookie(line, None, note.map(str::to_string))?;
                Ok(1)
            }
            "doubao" => {
                self.doubao
                    .import_cookie(line, None, note.map(str::to_string))?;
                Ok(1)
            }
            "workbuddy" => {
                self.workbuddy
                    .import_json(line, None, note.map(str::to_string))?;
                Ok(1)
            }
            "copilot" => {
                self.copilot
                    .import_token_or_json(line, None, None, note.map(str::to_string))
                    .await?;
                Ok(1)
            }
            "trae" => {
                self.trae
                    .import_json(line, None, note.map(str::to_string))
                    .await?;
                Ok(1)
            }
            "tabbit" => {
                self.tabbit
                    .import_cookie_or_json(line, None, None, note.map(str::to_string))
                    .await?;
                Ok(1)
            }
            "quick" => {
                self.quick
                    .import_json(line, note.map(str::to_string))
                    .await?;
                Ok(1)
            }
            "kimi-work" => {
                let rep = self.kimi_work.import_text(line, note).await?;
                Ok(rep.accounts.len().max(1))
            }
            "minimax-code" => {
                self.minimax
                    .import_text(line, nexus_minimax::MinimaxRegion::Cn, note)
                    .await?;
                Ok(1)
            }
            "stepcode" => {
                let rep = self.stepcode.import_text(line, None, note).await?;
                Ok(rep.accounts.len().max(1))
            }
            "catpaw" => {
                let rep = self.catpaw.import_text(line, note).await?;
                Ok(rep.accounts.len().max(1))
            }
            "cursor" => self.import_cursor_lines(line, note),
            other => Err(AppError::invalid(format!(
                "纯文本行暂不支持直接导入 `{other}`"
            ))),
        }
    }

    fn import_cursor_lines(&self, text: &str, note: Option<&str>) -> Result<usize> {
        let (accepted, _) = nexus_accounts::preview_import(text);
        if accepted.is_empty() {
            return Err(AppError::invalid("未能解析出有效的 Cursor 账号凭证。"));
        }
        let mut count = 0usize;
        for parsed in accepted {
            let mut new_acct: NewAccount = parsed.into();
            if let Some(n) = note {
                new_acct.note = Some(n.to_string());
            }
            self.accounts.repo.upsert(new_acct)?;
            count += 1;
        }
        Ok(count)
    }

    /// 确保 `platform_id` 拥有一条默认就绪通道，并把指定的 `account_ids`（仅已启用且尚未加入该平台任何通道的号）放进去；
    /// 不会把用户之前主动从通道移出的老号重新塞回。若全局 `default_channel` 未就绪，顺手切到刚就绪的通道。
    pub fn ensure_accounts_in_default_channel(
        &self,
        platform_id: &str,
        account_ids: &[String],
    ) -> Result<Option<String>> {
        if account_ids.is_empty() {
            return Ok(None);
        }
        if platform_id == "cursor" {
            let emails: Vec<String> = self
                .accounts
                .repo
                .list()?
                .into_iter()
                .filter(|a| {
                    a.archived_at.is_none()
                        && account_ids
                            .iter()
                            .any(|id| id == a.id.as_str() || id.eq_ignore_ascii_case(&a.email))
                })
                .map(|a| a.email)
                .collect();
            if !emails.is_empty() {
                let _ = self.enroll(&emails);
                return Ok(Some(crate::channel::CURSOR.to_string()));
            }
            return Ok(None);
        }

        let Some(_info) = crate::platform::platform(platform_id) else {
            return Ok(None);
        };
        let wanted: BTreeSet<&str> = account_ids.iter().map(String::as_str).collect();
        let enabled_ids: Vec<String> = self
            .channel_accounts(platform_id)?
            .into_iter()
            .filter(|a| a.enabled && wanted.contains(a.id.as_str()))
            .map(|a| a.id)
            .collect();
        if enabled_ids.is_empty() {
            return Ok(None);
        }

        self.place_enabled_into_default_channel(platform_id, enabled_ids)
    }

    /// 确保 `platform_id` 拥有一条就绪通道并把全部已启用的账号纳管进去；
    /// 若当前 `default_channel` 未就绪（如初始 `cursor` 或悬空通道），顺手切到这条新就绪的通道。
    pub fn ensure_platform_channel_enrolled(&self, platform_id: &str) -> Result<Option<String>> {
        if platform_id == "cursor" {
            let emails: Vec<String> = self
                .accounts
                .repo
                .list()?
                .into_iter()
                .filter(|a| a.archived_at.is_none())
                .map(|a| a.email)
                .collect();
            if !emails.is_empty() {
                let _ = self.enroll(&emails);
            }
            return Ok(None);
        }

        let Some(_info) = crate::platform::platform(platform_id) else {
            return Ok(None);
        };
        let enabled_ids: Vec<String> = self
            .channel_accounts(platform_id)?
            .into_iter()
            .filter(|a| a.enabled)
            .map(|a| a.id)
            .collect();
        if enabled_ids.is_empty() {
            return Ok(None);
        }

        self.place_enabled_into_default_channel(platform_id, enabled_ids)
    }

    fn place_enabled_into_default_channel(
        &self,
        platform_id: &str,
        enabled_ids: Vec<String>,
    ) -> Result<Option<String>> {
        let existing_for_plat: Vec<_> = self
            .store
            .list()
            .into_iter()
            .filter(|c| c.platform == platform_id)
            .collect();

        let target_channel_id = if existing_for_plat.is_empty() {
            let st = self.create_channel(ChannelInput {
                platform: platform_id.to_string(),
                id: None,
                label: None,
                members: enabled_ids,
                multiplier_bps: 10_000,
            })?;
            st.channels
                .last()
                .map(|c| c.id.to_string())
                .unwrap_or_else(|| platform_id.to_string())
        } else {
            let primary = existing_for_plat
                .iter()
                .find(|c| c.id == platform_id)
                .unwrap_or(&existing_for_plat[0]);
            let already_assigned: BTreeSet<String> = existing_for_plat
                .iter()
                .flat_map(|c| c.members.list().into_iter().map(|m| m.id))
                .collect();
            let mut next_members: Vec<String> =
                primary.members.list().into_iter().map(|m| m.id).collect();
            let mut changed = false;
            for id in enabled_ids {
                if !already_assigned.contains(&id) && !next_members.contains(&id) {
                    next_members.push(id);
                    changed = true;
                }
            }
            let pid = primary.id.clone();
            if changed {
                self.update_channel(
                    &pid,
                    ChannelPatch {
                        label: None,
                        members: Some(next_members),
                        multiplier_bps: None,
                    },
                )?;
            }
            pid
        };

        // 如果当前默认通道不可用（如出厂 `cursor` 尚无就绪号，或成员为 0 的空通道），自动切到刚就绪的通道。
        let st = self.status()?;
        let cur_def = st.settings.default_channel.trim();
        let def_ready = (cur_def == crate::channel::CURSOR && !st.lane.candidates.is_empty())
            || st
                .channels
                .iter()
                .find(|c| c.id == cur_def)
                .is_some_and(|c| c.ready);
        if !def_ready && cur_def != crate::channel::MESH {
            let _ = self.update_settings(crate::service::SettingsPatch {
                default_channel: Some(target_channel_id.clone()),
                ..Default::default()
            });
        }

        Ok(Some(target_channel_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::SubscriptionServices;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use nexus_accounts::AccountsService;
    use nexus_antigravity::AntigravityService;
    use nexus_chatgpt::ChatGptService;
    use nexus_claude::ClaudeService;
    use nexus_cursor::Cursor;
    use nexus_doubao::DoubaoService;
    use nexus_gemini_web::GeminiWebService;
    use nexus_grok::GrokService;
    use nexus_kiro::KiroService;
    use nexus_mesh::{MeshConfig, MeshService};
    use nexus_qoder::QoderService;
    use nexus_store::{Db, SecretStore, SqliteSecrets};
    use nexus_workbuddy::WorkbuddyService;
    use nexus_zcode::ZcodeService;
    use std::sync::Arc;

    fn make_fake_jwt(payload: Value) -> String {
        let head = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
        let body = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap());
        format!("{head}.{body}.fakesig")
    }

    fn test_gateway() -> Arc<GatewayService> {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Db::open(dir.path().join("test.db")).unwrap());
        let secrets: Arc<dyn SecretStore> = Arc::new(SqliteSecrets::new(db.clone()));
        let cursor = Arc::new(Cursor::at(dir.path().join("cursor")));
        let accounts = Arc::new(AccountsService::new(db.clone(), secrets.clone()));
        let subs = SubscriptionServices {
            chatgpt: Arc::new(ChatGptService::new(db.clone(), secrets.clone())),
            grok: Arc::new(GrokService::new(db.clone(), secrets.clone())),
            kiro: Arc::new(KiroService::new(db.clone(), secrets.clone())),
            zcode: Arc::new(ZcodeService::new(db.clone(), secrets.clone())),
            qoder: Arc::new(QoderService::new(db.clone(), secrets.clone())),
            claude: Arc::new(ClaudeService::new(db.clone(), secrets.clone())),
            antigravity: Arc::new(AntigravityService::new(db.clone(), secrets.clone())),
            gemini_web: Arc::new(GeminiWebService::new(db.clone(), secrets.clone())),
            doubao: Arc::new(DoubaoService::new(db.clone(), secrets.clone())),
            workbuddy: Arc::new(WorkbuddyService::new(db.clone(), secrets.clone())),
            copilot: Arc::new(nexus_copilot::CopilotService::new(
                db.clone(),
                secrets.clone(),
            )),
            trae: Arc::new(nexus_trae::TraeService::new(db.clone(), secrets.clone())),
            tabbit: Arc::new(nexus_tabbit::TabbitService::new(
                db.clone(),
                secrets.clone(),
            )),
            quick: Arc::new(nexus_quick::QuickService::new(db.clone(), secrets.clone())),
            kimi_work: Arc::new(nexus_kimi_work::KimiWorkService::new(
                db.clone(),
                secrets.clone(),
            )),
            minimax: Arc::new(nexus_minimax::MinimaxService::new(
                db.clone(),
                secrets.clone(),
            )),
            stepcode: Arc::new(nexus_stepcode::StepcodeService::new(
                db.clone(),
                secrets.clone(),
            )),
            catpaw: Arc::new(nexus_catpaw::CatpawService::new(
                db.clone(),
                secrets.clone(),
            )),
            mesh: Arc::new(MeshService::new(MeshConfig::default())),
        };
        // Keep TempDir path open in SQLite (already opened file handle)
        std::mem::forget(dir);
        Arc::new(GatewayService::with_services(
            db, secrets, cursor, accounts, subs,
        ))
    }

    #[tokio::test]
    async fn sub2api_bundle_mixed_import_and_nexus_roundtrip() {
        let gw1 = test_gateway();
        let cg_jwt = make_fake_jwt(json!({
            "exp": 1999999999i64,
            "https://api.openai.com/profile": { "email": "alice@openai.test" },
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acct_alice_001",
                "chatgpt_plan_type": "pro"
            }
        }));

        let s2a_bundle = json!({
            "type": "sub2api-data",
            "version": 1,
            "accounts": [
                {
                    "name": "Alice Pro",
                    "notes": "主力号",
                    "platform": "openai",
                    "type": "oauth",
                    "credentials": {
                        "access_token": cg_jwt,
                        "refresh_token": "rt_alice_secret_refresh_token_12345"
                    }
                },
                {
                    "name": "Bob Claude",
                    "notes": "Claude Max",
                    "platform": "anthropic",
                    "type": "oauth",
                    "credentials": {
                        "access_token": "oat_bob_claude_access_123456",
                        "refresh_token": "sk-ant-ort01-bob_refresh_123456",
                        "account_uuid": "uuid-bob-001"
                    },
                    "extra": {
                        "email": "bob@claude.test",
                        "plan": "Max"
                    }
                },
                {
                    "name": "Carol Antigravity",
                    "platform": "antigravity",
                    "type": "oauth",
                    "credentials": {
                        "access_token": "ya29.carol_ag_token_123456",
                        "refresh_token": "1//0g_carol_offline_refresh_token",
                        "project_id": "cloudaicompanion-carol",
                        "email": "carol@google.test"
                    }
                },
                {
                    "name": "DeepSeek API",
                    "platform": "openai",
                    "type": "apikey",
                    "credentials": {
                        "api_key": "sk-ds-1234567890",
                        "base_url": "https://api.deepseek.com/v1",
                        "models": ["deepseek-chat", "deepseek-reasoner"]
                    }
                }
            ]
        });

        let imp = gw1
            .import_bundle(BundleImportOptions {
                text: s2a_bundle.to_string(),
                platform: None,
                note: None,
                auto_channel: true,
            })
            .await
            .expect("sub2api mixed bundle should import cleanly");

        assert_eq!(imp.accepted, 4);
        assert_eq!(imp.failed, 0);
        assert_eq!(imp.ensured_channels.len(), 4);
        assert_ne!(imp.default_channel, "cursor");

        // Export in Nexus format and import into a brand-new GatewayService!
        let exported = gw1
            .export_bundle(BundleExportOptions {
                format: BundleFormat::Nexus,
                platforms: Vec::new(),
                ids: Vec::new(),
            })
            .expect("export_bundle should succeed");
        assert_eq!(exported.total, 4);
        assert!(exported.has_single_use_refresh);

        let gw2 = test_gateway();
        let imp2 = gw2
            .import_bundle(BundleImportOptions {
                text: exported.json.clone(),
                platform: None,
                note: None,
                auto_channel: true,
            })
            .await
            .expect("re-importing nexus-accounts bundle should succeed");
        assert_eq!(imp2.accepted, 4);
        assert_eq!(imp2.failed, 0);
        assert_eq!(gw2.chatgpt.list().unwrap().len(), 1);
        assert_eq!(gw2.claude.list().unwrap().len(), 1);
        assert_eq!(gw2.antigravity.list().unwrap().len(), 1);
        assert_eq!(key_providers::list(&gw2.db).unwrap().len(), 1);

        // Idempotent re-import into the same instance updates existing rows without duplicates
        let imp3 = gw2
            .import_bundle(BundleImportOptions {
                text: exported.json,
                platform: None,
                note: None,
                auto_channel: true,
            })
            .await
            .expect("idempotent re-import should succeed");
        assert_eq!(imp3.accepted, 4);
        assert_eq!(imp3.failed, 0);
        assert_eq!(key_providers::list(&gw2.db).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn cpa_type_tagged_json_array_auto_classifies() {
        let gw = test_gateway();
        let cg_jwt = make_fake_jwt(json!({
            "exp": 1999999999i64,
            "https://api.openai.com/profile": { "email": "dev@openai.test" },
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acct_dev_002",
                "chatgpt_plan_type": "plus"
            }
        }));
        let cpa_files = json!([
            {
                "type": "codex",
                "access_token": cg_jwt,
                "refresh_token": "rt_dev_refresh_99999"
            },
            {
                "type": "claude",
                "accessToken": "oat_cpa_claude_999",
                "refreshToken": "sk-ant-ort01-cpa_999",
                "email": "cpa@claude.test"
            }
        ]);

        let imp = gw
            .import_bundle(BundleImportOptions {
                text: cpa_files.to_string(),
                platform: None,
                note: Some("来自 CPA".into()),
                auto_channel: true,
            })
            .await
            .unwrap();
        assert_eq!(imp.accepted, 2);
        assert_eq!(imp.by_platform["chatgpt"].accepted, 1);
        assert_eq!(imp.by_platform["claude"].accepted, 1);
    }

    #[tokio::test]
    async fn grok_build_desktop_spacexsi_and_cli_auth_store_auto_classify() {
        let gw = test_gateway();
        let spacexsi_jwt = make_fake_jwt(json!({
            "iss": "https://accounts.spacexsi.com",
            "sub": "11111111-2222-3333-4444-555555555555",
            "type": "session",
            "exp": 4102444800i64
        }));
        let grok_cli_jwt = make_fake_jwt(json!({
            "iss": "https://auth.x.ai",
            "sub": "grok-cli-user-01",
            "email": "cli@x.ai",
            "exp": 4102444800i64
        }));

        assert_eq!(canonical_platform_name("grok-build"), Some("cursor"));
        assert_eq!(canonical_platform_name("grok-build-cli"), Some("grok"));
        assert_eq!(detect_jwt_platform(&spacexsi_jwt), Some("cursor"));
        assert_eq!(detect_jwt_platform(&grok_cli_jwt), Some("grok"));

        let auth_store = json!({
            nexus_grok::service::DEFAULT_AUTH_SCOPE: {
                "key": grok_cli_jwt,
                "auth_mode": "oidc",
                "user_id": "grok-cli-user-01",
                "email": "cli@x.ai",
                "refresh_token": "rt_grok_cli_store_token_123456"
            }
        });
        let imp = gw
            .import_bundle(BundleImportOptions {
                text: auth_store.to_string(),
                platform: None,
                note: Some("来自本机 auth.json".into()),
                auto_channel: true,
            })
            .await
            .unwrap();
        assert_eq!(imp.accepted, 1);
        assert_eq!(imp.by_platform["grok"].accepted, 1);
        assert_eq!(gw.grok.list().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn ensure_accounts_in_default_channel_creates_and_respects_removed_members() {
        let gw = test_gateway();
        let a1 = gw
            .claude
            .import_text("sk-ant-api03-test-key-one-1234567890", Some("一号"))
            .await
            .unwrap()
            .accounts
            .remove(0);
        let a2 = gw
            .claude
            .import_text("sk-ant-api03-test-key-two-1234567890", Some("二号"))
            .await
            .unwrap()
            .accounts
            .remove(0);

        // 首次加一号：自动创建 claude 默认通道并切换全局默认通道。
        let ch = gw
            .ensure_accounts_in_default_channel("claude", &[a1.id.as_str().to_string()])
            .unwrap();
        assert_eq!(ch.as_deref(), Some("claude"));
        assert_eq!(gw.settings().default_channel, "claude");

        // 用户手动把一号从 claude 通道移出。
        gw.set_account_channels("claude", a1.id.as_str(), &[])
            .unwrap();
        let st_after_remove = gw.status().unwrap();
        assert!(st_after_remove.channels[0].members.is_empty());

        // 后续新增二号：只把二号放入默认通道，不把之前手动移出的一号重新塞回。
        gw.ensure_accounts_in_default_channel("claude", &[a2.id.as_str().to_string()])
            .unwrap();
        let st_final = gw.status().unwrap();
        let member_ids: Vec<&str> = st_final.channels[0]
            .members
            .iter()
            .map(|m| m.id.as_str())
            .collect();
        assert_eq!(member_ids, vec![a2.id.as_str()]);
    }

    #[tokio::test]
    async fn sub2api_export_validates_strict_schema_and_roundtrips() {
        let gw1 = test_gateway();
        let cg_jwt = make_fake_jwt(json!({
            "exp": 1999999999i64,
            "https://api.openai.com/profile": { "email": "s2a@openai.test" },
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acct_s2a_100",
                "chatgpt_plan_type": "pro"
            }
        }));
        let grok_jwt = make_fake_jwt(json!({
            "iss": "https://auth.x.ai",
            "sub": "grok-sub-100",
            "email": "grok@x.ai",
            "exp": 1999999999i64
        }));
        let cursor_jwt = make_fake_jwt(json!({
            "iss": "https://authentication.cursor.sh",
            "sub": "auth0|user_cursor_01",
            "type": "session",
            "exp": 1999999999i64
        }));

        let input = json!({
            "type": "sub2api-data",
            "version": 1,
            "accounts": [
                {
                    "name": "ChatGPT Pro",
                    "platform": "openai",
                    "type": "oauth",
                    "credentials": {
                        "access_token": cg_jwt,
                        "refresh_token": "rt_s2a_cg_token_123456"
                    }
                },
                {
                    "name": "Claude Setup",
                    "platform": "anthropic",
                    "type": "setup-token",
                    "credentials": {
                        "access_token": "sk-ant-oat01-setup-s2a-token-123456"
                    }
                },
                {
                    "name": "Grok OAuth",
                    "platform": "grok",
                    "type": "oauth",
                    "credentials": {
                        "access_token": grok_jwt,
                        "refresh_token": "rt_grok_s2a_refresh_123456"
                    }
                },
                {
                    "name": "Gemini Studio",
                    "platform": "gemini",
                    "type": "apikey",
                    "credentials": {
                        "api_key": "AIzaSyTestGeminiKey123456"
                    },
                    "extra": {
                        "allowed_models": ["gemini-2.5-pro", "gemini-2.5-flash"]
                    }
                },
                {
                    "name": "Zhipu Coding",
                    "platform": "zhipu",
                    "type": "apikey",
                    "credentials": {
                        "api_key": "1234567890abcdef.secretpart987654",
                        "base_url": "https://open.bigmodel.cn/api/anthropic",
                        "account_mode": "coding"
                    }
                },
                {
                    "platform": "cursor",
                    "email": "cursor@user.test",
                    "credentials": {
                        "access_token": cursor_jwt
                    }
                }
            ]
        });

        let imp = gw1
            .import_bundle(BundleImportOptions {
                text: input.to_string(),
                platform: None,
                note: None,
                auto_channel: true,
            })
            .await
            .expect("initial mixed import should succeed");
        assert_eq!(imp.accepted, 6);
        assert_eq!(
            gw1.zcode.list().unwrap()[0].provider,
            ZcodeProvider::Bigmodel
        );
        let gemini_prov = key_providers::list(&gw1.db).unwrap();
        assert_eq!(gemini_prov.len(), 1);
        assert_eq!(gemini_prov[0].api_format, ApiFormat::Gemini);
        assert_eq!(
            gemini_prov[0].models,
            vec!["gemini-2.5-pro".to_string(), "gemini-2.5-flash".to_string()]
        );

        let exported = gw1
            .export_bundle(BundleExportOptions {
                format: BundleFormat::Sub2api,
                platforms: Vec::new(),
                ids: Vec::new(),
            })
            .expect("sub2api export should succeed");
        assert_eq!(exported.total, 5);
        assert_eq!(exported.skipped, 1);
        assert_eq!(exported.skipped_by_platform.get("cursor"), Some(&1));

        let parsed: Value = serde_json::from_str(&exported.json).unwrap();
        assert_eq!(parsed["type"], "sub2api-data");
        assert!(parsed["proxies"].is_array());
        let accts = parsed["accounts"].as_array().unwrap();
        assert_eq!(accts.len(), 5);
        for entry in accts {
            let ty = entry["type"].as_str().unwrap();
            assert!(
                matches!(ty, "oauth" | "setup-token" | "apikey" | "upstream"),
                "illegal sub2api type: {ty}"
            );
            assert!(entry["concurrency"].as_i64().unwrap() >= 1);
            assert!(entry["name"].as_str().unwrap().chars().count() <= 100);
            if let Some(exp) = entry["credentials"].get("expires_at") {
                assert!(
                    exp.is_string(),
                    "expires_at in sub2api export should be RFC3339 string, got {exp}"
                );
            }
        }

        // Re-import exported sub2api bundle into fresh GatewayService
        let gw2 = test_gateway();
        let imp2 = gw2
            .import_bundle(BundleImportOptions {
                text: exported.json,
                platform: None,
                note: None,
                auto_channel: true,
            })
            .await
            .expect("sub2api roundtrip import should succeed");
        assert_eq!(imp2.accepted, 5);
        assert_eq!(imp2.failed, 0);
        assert_eq!(gw2.chatgpt.list().unwrap().len(), 1);
        assert_eq!(gw2.claude.list().unwrap().len(), 1);
        assert_eq!(gw2.grok.list().unwrap().len(), 1);
        assert_eq!(gw2.zcode.list().unwrap().len(), 1);
        assert_eq!(key_providers::list(&gw2.db).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn cpa_export_emits_flat_auth_files_and_roundtrips() {
        let gw1 = test_gateway();
        let cg_jwt = make_fake_jwt(json!({
            "exp": 1999999999i64,
            "https://api.openai.com/profile": { "email": "cpa@openai.test" },
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acct_cpa_777",
                "chatgpt_plan_type": "plus"
            }
        }));
        let grok_jwt = make_fake_jwt(json!({
            "iss": "https://auth.x.ai",
            "sub": "xai-sub-777",
            "email": "cpa@x.ai",
            "exp": 1999999999i64
        }));

        let seed = json!([
            {
                "type": "codex",
                "access_token": cg_jwt,
                "refresh_token": "rt_cpa_codex_777777"
            },
            {
                "type": "claude",
                "access_token": "sk-ant-oat01-cpa-claude-777",
                "refresh_token": "sk-ant-ort01-cpa-claude-777",
                "email": "cpa@claude.test",
                "account_uuid": "uuid-cpa-777",
                "organization_type": "claude_max",
                "expired": "2030-05-01T00:00:00Z"
            },
            {
                "type": "antigravity",
                "access_token": "ya29.cpa_ag_777",
                "refresh_token": "1//0g_cpa_ag_777",
                "email": "cpa@google.test",
                "project_id": "proj-cpa-777",
                "paid_tier": "g1-pro-tier"
            },
            {
                "type": "kiro",
                "access_token": "aoa_cpa_kiro_access_777",
                "refresh_token": "aor_cpa_kiro_refresh_777",
                "email": "cpa@kiro.test",
                "profile_arn": "arn:aws:codewhisperer:us-east-1:123456789012:profile/TEST777",
                "auth_method": "social",
                "expired": "2030-05-01T00:00:00Z"
            },
            {
                "type": "xai",
                "auth_kind": "oauth",
                "access_token": grok_jwt,
                "refresh_token": "rt_cpa_xai_refresh_777777"
            },
            {
                "platform": "deepseek",
                "type": "apikey",
                "credentials": {
                    "api_key": "sk-deepseek-static-key"
                }
            }
        ]);

        let imp1 = gw1
            .import_bundle(BundleImportOptions {
                text: seed.to_string(),
                platform: None,
                note: None,
                auto_channel: false,
            })
            .await
            .expect("seed import should succeed");
        assert_eq!(imp1.accepted, 6);

        let exported = gw1
            .export_bundle(BundleExportOptions {
                format: BundleFormat::Cpa,
                platforms: Vec::new(),
                ids: Vec::new(),
            })
            .expect("cpa export should succeed");
        assert_eq!(exported.total, 5);
        assert_eq!(exported.skipped, 1);
        assert_eq!(exported.skipped_by_platform.get("provider"), Some(&1));
        assert_eq!(exported.files.len(), 5);

        let mut seen_types = BTreeSet::new();
        for f in &exported.files {
            assert!(f.filename.ends_with(".json"));
            let v: Value = serde_json::from_str(&f.json).unwrap();
            let ty = v["type"].as_str().unwrap().to_string();
            match ty.as_str() {
                "codex" => {
                    assert!(f.filename.starts_with("codex-"));
                    assert_eq!(v["account_id"], "acct_cpa_777");
                }
                "claude" => {
                    assert!(f.filename.starts_with("claude-"));
                    assert_eq!(v["organization_type"], "claude_max");
                    assert_eq!(v["expired"], "2030-05-01T00:00:00Z");
                }
                "antigravity" => {
                    assert!(f.filename.starts_with("antigravity-"));
                    assert_eq!(v["paid_tier"], "g1-pro-tier");
                }
                "kiro" => {
                    assert!(f.filename.starts_with("kiro-"));
                    assert_eq!(
                        v["profile_arn"],
                        "arn:aws:codewhisperer:us-east-1:123456789012:profile/TEST777"
                    );
                }
                "xai" => {
                    assert!(f.filename.starts_with("xai-"));
                    assert_eq!(v["auth_kind"], "oauth");
                }
                other => panic!("unexpected CPA auth type: {other}"),
            }
            seen_types.insert(ty);
        }
        assert_eq!(seen_types.len(), 5);

        // Re-import the individual CPA files into a fresh GatewayService
        let gw2 = test_gateway();
        let combined = format!(
            "[{}]",
            exported
                .files
                .iter()
                .map(|f| f.json.as_str())
                .collect::<Vec<_>>()
                .join(",")
        );
        let imp2 = gw2
            .import_bundle(BundleImportOptions {
                text: combined,
                platform: None,
                note: None,
                auto_channel: false,
            })
            .await
            .expect("cpa files should re-import cleanly");
        assert_eq!(imp2.accepted, 5);
        assert_eq!(imp2.failed, 0);
    }

    #[tokio::test]
    async fn unsupported_external_credentials_report_clear_chinese_reason() {
        let gw = test_gateway();
        let unsupported = json!([
            {
                "type": "service_account",
                "client_email": "bot@proj.iam.gserviceaccount.com",
                "private_key": "-----BEGIN PRIVATE KEY-----\nMIIB..."
            },
            {
                "platform": "kimi",
                "type": "oauth",
                "access_token": "kimi_oauth_tok"
            }
        ]);
        let err = gw
            .import_bundle(BundleImportOptions {
                text: unsupported.to_string(),
                platform: None,
                note: None,
                auto_channel: false,
            })
            .await
            .expect_err("unsupported items alone should return clear error");
        assert!(
            err.message.contains("Vertex AI") || err.message.contains("服务账号"),
            "unexpected error: {}",
            err.message
        );
    }

    #[tokio::test]
    async fn cpa_gemini_qwen_and_iflow_oauth_files_are_not_misclassified_and_iflow_apikey_imports()
    {
        let gw = test_gateway();
        let mixed = json!([
            {
                "type": "gemini",
                "token": {
                    "access_token": "ya29.a0AfH6SMC_gemini_cli_free_token",
                    "refresh_token": "1//0g_gemini_cli_refresh"
                }
            },
            {
                "type": "qwen",
                "access_token": "qwen_oauth_tok"
            },
            {
                "type": "iflow",
                "cookie": "sessionid=iflow_web_cookie_123"
            },
            {
                "platform": "iflow",
                "type": "apikey",
                "name": "阿里心流",
                "credentials": {
                    "api_key": "sk-iflow-test-999",
                    "models": ["qwen3-coder-plus"]
                }
            }
        ]);
        let res = gw
            .import_bundle(BundleImportOptions {
                text: mixed.to_string(),
                platform: None,
                note: None,
                auto_channel: true,
            })
            .await
            .expect("iflow apikey should succeed while unsupported OAuth files report errors");
        assert_eq!(res.accepted, 1);
        assert_eq!(res.failed, 3);
        assert_eq!(gw.antigravity.list().unwrap().len(), 0);
        assert_eq!(gw.doubao.list().unwrap().len(), 0);
        let providers = key_providers::list(&gw.db).unwrap();
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].base_url, "https://apis.iflow.cn/v1");
    }

    #[tokio::test]
    async fn kimi_work_minimax_export_roundtrip_and_disabled_accounts_stay_disabled() {
        let gw = test_gateway();
        let kw = gw
            .kimi_work
            .import_text("sk-kimi-work-roundtrip-token-123456", Some("kw-note"))
            .await
            .unwrap()
            .accounts
            .remove(0);
        gw.kimi_work.set_enabled(&kw.id, false).unwrap();

        let mm = gw
            .minimax
            .import_text(
                "sk-minimax-access-token-1234567890----rt-minimax-refresh-123",
                nexus_minimax::MinimaxRegion::Global,
                Some("mm-note"),
            )
            .await
            .unwrap();
        let single_kw = gw.kimi_work.export_json(kw.id.as_str()).unwrap();
        let single_mm = gw.minimax.export_json(mm.id.as_str()).unwrap();

        // Single-account export_json must paste straight back into import_text
        let gw_single = test_gateway();
        gw_single
            .kimi_work
            .import_text(&single_kw, None)
            .await
            .expect("kimi_work single export should roundtrip");
        let mm_re = gw_single
            .minimax
            .import_text(&single_mm, nexus_minimax::MinimaxRegion::Cn, None)
            .await
            .expect("minimax single export should roundtrip and preserve global region");
        assert_eq!(mm_re.region, nexus_minimax::MinimaxRegion::Global);

        // Full bundle export -> import must preserve enabled=false
        let bundle = gw
            .export_bundle(BundleExportOptions {
                format: BundleFormat::Nexus,
                platforms: vec!["kimi-work".into(), "minimax-code".into()],
                ids: Vec::new(),
            })
            .unwrap();
        let gw2 = test_gateway();
        let imp = gw2
            .import_bundle(BundleImportOptions {
                text: bundle.json,
                platform: None,
                note: None,
                auto_channel: true,
            })
            .await
            .unwrap();
        assert_eq!(imp.accepted, 2);
        let kw2 = &gw2.kimi_work.list().unwrap()[0];
        assert!(
            !kw2.enabled,
            "disabled account must stay disabled on import"
        );
    }
}
