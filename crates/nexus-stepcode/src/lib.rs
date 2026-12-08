//! 阶跃星辰 StepCode 直连支持：
//! 包含浏览器远程登录、本机 `~/.stepcode` 会话导入、5 小时 / 7 天套餐窗口、
//! 活动赠送积分查询，以及带官方桌面标识头的 OpenAI `/chat/completions` 推理配置。

pub mod protocol;
pub mod service;

pub use protocol::{
    is_step_quota_error, oasis_headers, owns_model, parse_grants_total, parse_plan_usage,
    scan_local_stepcode, stepcode_chat_headers, strip_route_prefix, StepcodeBackend,
    StepcodeLocalFound, StepcodeQuotaWindow, StepcodeUsage, ROUTE_PREFIXES, STATIC_MODELS,
    STEPCODE_VERSION,
};
pub use service::{
    StepcodeAccount, StepcodeImportReport, StepcodeLoginPollStatus, StepcodeLoginSession,
    StepcodeProbe, StepcodeService, StepcodeStatus,
};
