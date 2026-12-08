//! 腾讯 WorkBuddy / CodeBuddy 平台：支持国内版（`copilot.tencent.com`）与国际版（`www.workbuddy.ai`），
//! 提供浏览器一键登录、本机会话自动导入、令牌自动续期、动态模型目录、套餐余量查询与对话兼容头构造。

pub mod protocol;
pub mod service;

pub use protocol::{
    all_static_model_ids, anonymous_uid_for_key, build_chat_headers, catalog_for_backend,
    is_personal_api_key, normalize_workbuddy_body, owns_model, parse_catalog_response,
    strip_route_prefix, WorkbuddyBackend, WorkbuddyIdentity, WorkbuddyModelSpec, DOMESTIC_MODELS,
    GLOBAL_MODELS, ROUTE_PREFIXES,
};
pub use service::{
    WorkbuddyAccount, WorkbuddyImportReport, WorkbuddyLoginSession, WorkbuddyPackageQuota,
    WorkbuddyService, WorkbuddyStatus, WorkbuddyUsageSnapshot,
};
