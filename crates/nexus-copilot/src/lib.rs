//! GitHub Copilot 平台：支持 GitHub.com 与企业版独立域名设备码登录、本机 IDE 配置自动导入、
//! 短效推理令牌自动换取、模型目录拉取、高级请求额度查询及对话请求头构造。

pub mod protocol;
pub mod service;

pub use protocol::{
    all_static_model_ids, build_copilot_headers, copilot_token_url, copilot_user_url,
    default_api_endpoint, device_code_url, normalize_copilot_model, normalize_github_host,
    oauth_token_url, owns_model, parse_models_response, parse_usage_response, strip_route_prefix,
    uses_responses_endpoint, CopilotQuotaWindow, CopilotUsageSnapshot, CLIENT_ID, ROUTE_PREFIXES,
    STATIC_MODELS,
};
pub use service::{
    CopilotAccount, CopilotDevicePollStatus, CopilotDeviceSession, CopilotImportReport,
    CopilotService, CopilotStatus,
};
