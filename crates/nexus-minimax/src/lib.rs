//! MiniMax Code（国内站 `minimax.cn` / 国际站 `minimax.io`）直连支持：
//! 包含设备码授权登录、单飞一次性刷新令牌续期、同域名重定向防护、
//! 5 小时 / 7 天套餐窗口与积分明细查询，以及原生 Anthropic Messages 流式推理配置。

pub mod protocol;
pub mod service;

pub use protocol::{
    is_quota_error, mcode_query_string, mcode_sign_headers, minimax_chat_headers, owns_model,
    parse_remains_windows, same_host_redirect_policy, strip_route_prefix, MinimaxQuotaWindow,
    MinimaxRegion, MinimaxUsage, CLIENT_ID, OAUTH_AUDIENCE, OAUTH_SCOPE, ROUTE_PREFIXES,
    STATIC_MODELS,
};
pub use service::{
    MinimaxAccount, MinimaxDeviceSession, MinimaxPollStatus, MinimaxService, MinimaxStatus,
};
