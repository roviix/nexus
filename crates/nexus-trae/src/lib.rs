//! Trae（字节跳动 AI IDE）国内版（`trae.cn`）与国际版（`trae.ai`）直连支持：
//! 包含浏览器回环授权、本机 IDE 会话解码导入、设备绑定续期、多函数模型目录聚合、额度查询与每日签到。

pub mod protocol;
pub mod service;

pub use protocol::{
    all_static_model_ids, build_client_shape_headers, build_ide_headers, build_ug_headers,
    catalog_for_backend, decode_local_client_auth, generate_device_keypair, jwt_exp_epoch,
    owns_model, parse_batch_models, parse_domestic_credits, parse_global_dollars,
    sign_device_proof, strip_route_prefix, ug_device_15, TraeBackend, TraeCheckinSnapshot,
    TraeUsageSnapshot, DOMESTIC_MODELS, FUNCTIONS, GLOBAL_MODELS, ROUTE_PREFIXES,
};
pub use service::{
    TraeAccount, TraeImportReport, TraeLoginPollStatus, TraeLoginSession, TraeService, TraeStatus,
};
