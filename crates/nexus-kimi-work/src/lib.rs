//! Kimi 桌面版 Work 会员直连支持：
//! 包含本机 Kimi 桌面端登录态扫描、会员会话自动续期、月度共享额度查询、
//! Moonshot 工具参数清洗与高速档模型路由。

pub mod protocol;
pub mod service;

pub use protocol::{
    is_spent_quota_403, owns_model, parse_subscription_stats, resolve_model_and_speed,
    sanitize_moonshot_tool_schema, scan_kimi_desktop, strip_route_prefix, work_headers,
    KimiDesktopFound, KimiWorkUsage, ROUTE_PREFIXES, STATIC_MODELS, WORK_BASE_URL,
};
pub use service::{
    KimiWorkAccount, KimiWorkImportReport, KimiWorkProbe, KimiWorkService, KimiWorkStatus,
};
