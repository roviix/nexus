//! 美团妙手 CatPaw（`ai.catpaw.meituan.com` + `catx.nocode.cn`）直连支持：
//! 包含网页轮询授权登录、本机 `~/.meituan-catpaw/auth.json` 导入、积分余额查询、
//! 模型映射与 `round -> event -> turn` 三步累积差分流式推理协议。

pub mod protocol;
pub mod service;

pub use protocol::{
    build_event_body, build_round_body, build_turn_body, catpaw_gateway_headers,
    is_credit_gate_exhausted, model_type_for_slug, owns_model, parse_balance_response,
    parse_model_types_response, scan_local_catpaw, strip_route_prefix, CatpawLocalFound,
    CatpawModelEntry, CatpawUsage, AGENT_BASE_URL, PASSPORT_BASE_URL, ROUTE_PREFIXES,
    STATIC_MODELS,
};
pub use service::{
    CatpawAccount, CatpawImportReport, CatpawLoginPollStatus, CatpawLoginSession, CatpawProbe,
    CatpawService, CatpawStatus,
};
