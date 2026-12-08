//! Tabbit 浏览器（国内站 `web.tabbit.com` 与国际站 `web.tabbit.ai`）直连支持：
//! 支持 macOS 本机 Tabbit 浏览器加密 Cookie 一键提取、粘贴 Token 自动识站、动态模型目录、周期用量查询与每日签到。

pub mod protocol;
pub mod service;

pub use protocol::{
    all_static_model_ids, build_tabbit_headers, decrypt_chromium_cookie, normalize_cookie_header,
    normalize_site, owns_model, parse_jwt_claims, parse_models_catalog, parse_usage_snapshot,
    strip_route_prefix, TabbitCheckinSnapshot, TabbitSite, TabbitUsageSnapshot, DEVICE_HASH,
    ROUTE_PREFIXES, STATIC_MODELS, TABBIT_UA,
};
pub use service::{TabbitAccount, TabbitImportReport, TabbitService, TabbitStatus};
