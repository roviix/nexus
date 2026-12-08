//! Amazon Quick（AWS Quick）直连支持：
//! 包含纯 Rust 浏览器 OIDC+PKCE 两跳授权、令牌自动轮换续期、本机会话导入、
//! AWS event-stream 二进制帧解码与代理小时/5 小时窗口额度查询。

pub mod protocol;
pub mod service;

pub use protocol::{
    all_static_model_ids, drain_aws_event_stream, effort_for_request,
    encode_aws_event_stream_frame, mode_for_model, owns_model, parse_entitlement_usage,
    parse_profile_usage, strip_route_prefix, wrap_raw_input_event, QuickQuotaWindow,
    QuickStoredSession, QuickUsageSnapshot, QuickWsEvent, AGENT_MODES, APP_VERSION, ROUTE_PREFIXES,
    SOCIAL_DATA_PLANE_PROD, SOCIAL_DISCOVERY_PROD, SURFACE_TYPE,
};
pub use service::{
    QuickAccount, QuickImportReport, QuickLoginPollStatus, QuickLoginSession, QuickService,
    QuickStatus,
};
