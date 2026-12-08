//! 豆包工作（Doubao Work）平台：账号管理、手机豆包扫码登录、额度查询、每日签到与工作模式流式对话协议。
//!
//! 凭证只有浏览器 Cookie（存进 `secrets` 表的 `doubao/<id>/cookie`），`doubao_accounts` 业务表不落任何秘密。
#![recursion_limit = "256"]

pub mod protocol;
pub mod service;

pub use protocol::{
    build_chat_body, build_chat_url, catalog_ids, owns_model, parse_sse_event, resolve_model,
    BuildChatOptions, DoubaoModelSpec, DoubaoSsePiece, ResolvedDoubaoModel, CHAT_UA, DEFAULT_MODEL,
    MODELS, ROUTE_PREFIXES,
};
pub use service::{
    DoubaoAccount, DoubaoCheckinResult, DoubaoImportReport, DoubaoQrSession, DoubaoQuotaGroup,
    DoubaoService, DoubaoStatus, DoubaoUsageSnapshot,
};
