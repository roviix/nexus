//! 豆包工作模式（`/chat/completion`）协议纯函数：模型表、Cookie 归一化、请求体构造与 SSE 解析。

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub const ROUTE_PREFIXES: &[&str] = &["doubao/", "doubao-work/"];
pub const CHAT_URL: &str = "https://www.doubao.com/chat/completion";
pub const QUOTA_URL: &str =
    "https://www.doubao.com/alice/commerce/sale/subscription/quota/summary/";
pub const CHECKIN_URL: &str = "https://www.doubao.com/alice/ug/campaign/landing/checkin";
pub const QR_GET_URL: &str = "https://accounts.doubao.com/passport/web/get_qrcode/";
pub const QR_CHECK_URL: &str = "https://accounts.doubao.com/passport/web/check_qrconnect/";
pub const CHAT_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/147.0.0.0 Safari/537.36 SamanthaDoubao/2.32.6";
pub const DEFAULT_MODEL: &str = "deepseek-v4-flash";
pub const DEFAULT_BOT_ID: &str = "7338286299411103781";
pub const DEFAULT_MODE_ID: &str = "3";
pub const DEFAULT_LOCAL_APP_ID: &str = "582478";

#[derive(Debug, Clone, Copy)]
pub struct DoubaoModelSpec {
    pub id: &'static str,
    pub upstream_key: &'static str,
    pub display: &'static str,
    pub vendor: &'static str,
    pub vendor_label: &'static str,
    pub memory_profile: &'static str,
    pub context_window: &'static str,
    /// `true` 走豆包工作模式（消费工作额度）；`false` 走普通豆包日常对话模式（不扣工作额度）。
    pub work_mode: bool,
    pub note: &'static str,
}

pub const MODELS: &[DoubaoModelSpec] = &[
    DoubaoModelSpec {
        id: "deepseek-v4-flash",
        upstream_key: "person-deepseek-v4-1-flash-261017",
        display: "DeepSeek V4.1 Flash",
        vendor: "deepseek",
        vendor_label: "DeepSeek",
        memory_profile: "300k_230",
        context_window: "300000",
        work_mode: true,
        note: "豆包工作 · 300K 窗口 · 限时低倍率",
    },
    DoubaoModelSpec {
        id: "deepseek-v4-pro",
        upstream_key: "person-deepseek-v4-pro-ga-260813",
        display: "DeepSeek V4 Pro",
        vendor: "deepseek",
        vendor_label: "DeepSeek",
        memory_profile: "300k_230",
        context_window: "300000",
        work_mode: true,
        note: "豆包工作 · 300K 窗口 · 深度推理旗舰",
    },
    DoubaoModelSpec {
        id: "glm-5.3",
        upstream_key: "person-glm-5-3-261111",
        display: "GLM 5.3",
        vendor: "zhipu",
        vendor_label: "Z.ai",
        memory_profile: "300k_230",
        context_window: "300000",
        work_mode: true,
        note: "豆包工作 · 300K 窗口",
    },
    DoubaoModelSpec {
        id: "glm-5.3-flash",
        upstream_key: "person-glm-5-3-flash-261111",
        display: "GLM 5.3 Flash",
        vendor: "zhipu",
        vendor_label: "Z.ai",
        memory_profile: "300k_230",
        context_window: "300000",
        work_mode: true,
        note: "豆包工作 · 300K 窗口 · 轻量高速",
    },
    DoubaoModelSpec {
        id: "kimi-k3.1-pro",
        upstream_key: "person-kimi-k3-1-pro-261111",
        display: "Kimi K3.1 Pro",
        vendor: "moonshot",
        vendor_label: "Moonshot",
        memory_profile: "300k_230",
        context_window: "300000",
        work_mode: true,
        note: "豆包工作 · 300K 窗口",
    },
    DoubaoModelSpec {
        id: "kimi-k3.1-pro-fast",
        upstream_key: "person-kimi-k3-1-pro-highspeed-261111",
        display: "Kimi K3.1 Pro 高速",
        vendor: "moonshot",
        vendor_label: "Moonshot",
        memory_profile: "300k_230",
        context_window: "300000",
        work_mode: true,
        note: "豆包工作 · 300K 窗口 · 高速档",
    },
    DoubaoModelSpec {
        id: "kimi-k3",
        upstream_key: "person-kimi-k3-261111",
        display: "Kimi K3",
        vendor: "moonshot",
        vendor_label: "Moonshot",
        memory_profile: "300k_230",
        context_window: "300000",
        work_mode: true,
        note: "豆包工作 · 300K 窗口",
    },
    DoubaoModelSpec {
        id: "doubao-2.1-pro",
        upstream_key: "5",
        display: "豆包 2.1 Pro",
        vendor: "bytedance",
        vendor_label: "ByteDance",
        memory_profile: "256k",
        context_window: "256000",
        work_mode: true,
        note: "豆包工作 · 256K 窗口",
    },
    DoubaoModelSpec {
        id: "doubao-2.1-lite",
        upstream_key: "seed-lite-7b",
        display: "豆包 2.1 Lite",
        vendor: "bytedance",
        vendor_label: "ByteDance",
        memory_profile: "256k",
        context_window: "256000",
        work_mode: true,
        note: "豆包工作 · 256K 窗口 · 轻量低倍率",
    },
    DoubaoModelSpec {
        id: "doubao-seed-2.0",
        upstream_key: "5",
        display: "豆包 Seed 2.0（日常对话）",
        vendor: "bytedance",
        vendor_label: "ByteDance",
        memory_profile: "256k",
        context_window: "256000",
        work_mode: false,
        note: "豆包普通对话模式 · 不消耗工作额度",
    },
    DoubaoModelSpec {
        id: "doubao-chat",
        upstream_key: "9",
        display: "豆包日常对话（自动）",
        vendor: "bytedance",
        vendor_label: "ByteDance",
        memory_profile: "256k",
        context_window: "256000",
        work_mode: false,
        note: "豆包普通对话模式 · 不消耗工作额度",
    },
    DoubaoModelSpec {
        id: "auto",
        upstream_key: "9",
        display: "自动选择",
        vendor: "bytedance",
        vendor_label: "ByteDance",
        memory_profile: "256k",
        context_window: "256000",
        work_mode: true,
        note: "豆包工作 · 自动匹配模型",
    },
];

pub fn catalog_ids() -> Vec<String> {
    MODELS.iter().map(|m| m.id.to_string()).collect()
}

#[derive(Debug, Clone)]
pub struct ResolvedDoubaoModel {
    pub spec: &'static DoubaoModelSpec,
    pub effort: &'static str,
}

fn find_base_spec(name: &str) -> Option<&'static DoubaoModelSpec> {
    let lower = name.trim().to_ascii_lowercase();
    let canonical = match lower.as_str() {
        "" => DEFAULT_MODEL,
        "doubao" => "doubao-2.1-pro",
        "deepseek" | "deepseek-v4.1-flash" => "deepseek-v4-flash",
        other => other,
    };
    MODELS.iter().find(|m| m.id == canonical)
}

pub fn resolve_model(raw: &str) -> Option<ResolvedDoubaoModel> {
    let trimmed = raw.trim();
    let stripped = ROUTE_PREFIXES
        .iter()
        .find_map(|p| {
            if trimmed.len() >= p.len() && trimmed[..p.len()].eq_ignore_ascii_case(p) {
                Some(&trimmed[p.len()..])
            } else {
                None
            }
        })
        .unwrap_or(trimmed);

    if let Some(spec) = find_base_spec(stripped) {
        return Some(ResolvedDoubaoModel { spec, effort: "4" });
    }

    let lower = stripped.to_ascii_lowercase();
    for (suffix, effort) in [
        ("-thinking", "4"),
        ("-think", "4"),
        ("-no-think", "0"),
        ("-nothink", "0"),
        ("-max", "4"),
        ("-high", "3"),
        ("-medium", "2"),
        ("-low", "1"),
    ] {
        if let Some(base) = lower.strip_suffix(suffix) {
            if !base.is_empty() {
                if let Some(spec) = find_base_spec(base) {
                    return Some(ResolvedDoubaoModel { spec, effort });
                }
            }
        }
    }
    None
}

pub fn owns_model(base_model: &str) -> bool {
    resolve_model(base_model).is_some()
}

pub fn normalize_effort(requested: Option<&str>, default_effort: &str) -> String {
    match requested
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("off" | "none" | "0" | "disabled") => "0".into(),
        Some("minimal" | "low" | "1") => "1".into(),
        Some("medium" | "2") => "2".into(),
        Some("high" | "3") => "3".into(),
        Some("xhigh" | "max" | "4") => "4".into(),
        _ => default_effort.to_string(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCookieMeta {
    pub cookie: String,
    pub account_ref: String,
    pub device_id: String,
    pub web_id: Option<String>,
    pub name_hint: Option<String>,
}

/// 归一化粘贴进来的豆包 Cookie（支持直接贴 `Cookie: ...` 请求头、纯键值对或 `doubao2api` JSON 对象）。
pub fn parse_cookie_input(raw: &str) -> Result<ParsedCookieMeta, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Cookie 不能为空。".into());
    }

    let mut explicit_dev: Option<String> = None;
    let mut explicit_web: Option<String> = None;
    let mut explicit_name: Option<String> = None;
    let mut cookie_src = trimmed.to_string();

    if trimmed.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            if let Some(c) = v.get("cookie").and_then(Value::as_str) {
                cookie_src = c.to_string();
            }
            explicit_dev = v
                .get("device_id")
                .or_else(|| v.get("deviceId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            explicit_web = v
                .get("web_id")
                .or_else(|| v.get("webId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            explicit_name = v
                .get("name")
                .or_else(|| v.get("displayName"))
                .or_else(|| v.get("label"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
        }
    }

    let mut clean = cookie_src
        .trim()
        .trim_matches('"')
        .trim_matches('\'')
        .replace(['\r', '\n'], " ");
    if clean.len() >= 7 && clean[..7].eq_ignore_ascii_case("cookie:") {
        clean = clean[7..].trim().to_string();
    }

    let mut pairs: Vec<(String, String)> = Vec::new();
    for part in clean.split(';') {
        let part = part.trim();
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        let k = k.trim();
        let v = v.trim();
        if k.is_empty() || v.is_empty() {
            continue;
        }
        if let Some(slot) = pairs.iter_mut().find(|(ek, _)| ek == k) {
            slot.1 = v.to_string();
        } else {
            pairs.push((k.to_string(), v.to_string()));
        }
    }

    let get_cookie = |key: &str| -> Option<&str> {
        pairs
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
    };

    let session_seed = get_cookie("sessionid")
        .or_else(|| get_cookie("sessionid_ss"))
        .or_else(|| get_cookie("sid_tt"))
        .or_else(|| get_cookie("sid_guard"));
    let Some(seed) = session_seed else {
        return Err("这不是豆包网页登录 Cookie，缺少 sessionid 或 sid_tt。".into());
    };

    let normalized_cookie = pairs
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ");

    let digest = Sha256::digest(seed.as_bytes());
    let hex_hash = format!("{digest:x}");
    let account_ref = format!("doubao-{}", &hex_hash[..12]);

    // 18 位稳定数字 device_id（豆包常见设备号格式）
    let mut dev_num: u64 = 7_000_000_000_000_000_000;
    let mut tail: u64 = 0;
    for &b in &digest[..8] {
        tail = tail.wrapping_mul(256).wrapping_add(b as u64);
    }
    dev_num = dev_num.wrapping_add(tail % 900_000_000_000_000_000);
    let device_id = explicit_dev
        .or_else(|| get_cookie("tt_webid").map(str::to_string))
        .unwrap_or_else(|| dev_num.to_string());

    let web_id = explicit_web
        .or_else(|| get_cookie("s_v_web_id").map(str::to_string))
        .or_else(|| get_cookie("tea_uid").map(str::to_string));

    Ok(ParsedCookieMeta {
        cookie: normalized_cookie,
        account_ref,
        device_id,
        web_id,
        name_hint: explicit_name,
    })
}

pub fn default_query_params(device_id: &str, web_id: Option<&str>) -> Vec<(&'static str, String)> {
    let mut q = vec![
        ("aid", DEFAULT_LOCAL_APP_ID.into()),
        ("real_aid", DEFAULT_LOCAL_APP_ID.into()),
        ("channel", "win".into()),
        ("client_platform", "pc_client".into()),
        ("device_platform", "web".into()),
        ("doubao_device_platform", "desktop".into()),
        ("doubao_pc_version", "2.32.6".into()),
        ("pc_version", "2.32.6".into()),
        ("pkg_type", "release_version".into()),
        ("language", "zh".into()),
        ("region", "CN".into()),
        ("sys_region", "CN".into()),
        ("runtime", "web".into()),
        ("runtime_version", "3.42.0".into()),
        ("samantha_web", "1".into()),
        ("use-olympus-account", "1".into()),
        ("version_code", "20800".into()),
        ("web_platform", "desktop".into()),
        ("chromium_version", "147.0.7727.149".into()),
        ("device_id", device_id.to_string()),
        ("fp", format!("verify_{device_id}")),
        ("tea_uuid", device_id.to_string()),
        ("web_tab_id", uuid::Uuid::new_v4().to_string()),
    ];
    if let Some(wid) = web_id.filter(|s| !s.trim().is_empty()) {
        q.push(("web_id", wid.trim().to_string()));
    }
    q
}

pub fn build_chat_url(base_url: &str, device_id: &str, web_id: Option<&str>) -> String {
    let mut url = reqwest::Url::parse(base_url).expect("valid doubao chat url");
    {
        let mut qp = url.query_pairs_mut();
        for (k, v) in default_query_params(device_id, web_id) {
            qp.append_pair(k, &v);
        }
    }
    url.into()
}

pub struct BuildChatOptions<'a> {
    pub prompt_text: &'a str,
    pub model_key: &'a str,
    pub reasoning_effort: &'a str,
    pub memory_profile: &'a str,
    pub total_window: &'a str,
    pub device_id: &'a str,
    pub conversation_id: Option<&'a str>,
    pub work_mode: bool,
}

fn random_digits_16() -> String {
    let u = uuid::Uuid::new_v4().as_u128();
    format!("{:016}", u % 10_000_000_000_000_000)
}

pub fn build_chat_body(opts: &BuildChatOptions<'_>) -> Value {
    let msg_id = uuid::Uuid::new_v4().to_string();
    let local_conv = format!("local_{}", random_digits_16());
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let conv_id = opts.conversation_id.unwrap_or("");
    let effort_num = opts.reasoning_effort.parse::<i64>().unwrap_or(4);
    let unique_key = uuid::Uuid::new_v4().to_string();

    let task_param = json!({
        "runtime_type": 2,
        "sandbox_auth_type": 1,
        "device_name": "NexusDesktop",
        "folder_name": "",
        "local_app_id": DEFAULT_LOCAL_APP_ID,
        "local_device_id": opts.device_id,
        "workspace": "",
    });
    let client_opt = json!({
        "enable_sandbox": false,
        "os": "Windows",
        "shared_folder_path": [],
        "agent_workspace": {
            "agent_workspace": "",
            "local_skill_paths": [],
        },
        "client_env_id": uuid::Uuid::new_v4().to_string(),
        "sandbox_id": format!("deferred-sandbox-{}", uuid::Uuid::new_v4()),
        "workspace": "",
        "sandbox_auth_type": 1,
        "sandbox_env_id": uuid::Uuid::new_v4().to_string(),
    });
    let task_input_str = json!({
        "agents_md": { "files": [], "state": 2 },
        "schema_version": 1,
        "home_dir": "",
        "project_context": {},
        "localConnectors": [],
    })
    .to_string();
    let gtp = json!({
        "action": 0,
        "thread_local_message_id": [&msg_id],
        "client_option": client_opt,
        "runtime_type": 2,
        "agent_task_param": task_param,
        "agent_task_param_change": {
            "runtime_changed": false,
            "device_changed": false,
            "sandbox_auth_type_changed": false,
        },
        "need_modify_conversation": false,
        "task_input_json": task_input_str,
    });
    let gtp_top = json!({
        "action": 0,
        "thread_local_message_id": [&msg_id],
        "client_option": client_opt,
        "runtime_type": 2,
        "agent_task_param": task_param,
        "server_do_compare": true,
        "task_input_json": json!({
            "agents_md": { "files": [], "state": 2 },
            "schema_version": 1,
            "home_dir": "",
            "project_context": {},
            "pwsh_version": "7.6.4",
            "localConnectors": [],
        }).to_string(),
    });

    let agent_mode_num = if opts.work_mode { 1 } else { 0 };
    let agent_mode_str = if opts.work_mode { "1" } else { "0" };
    let conv_mode_num = if opts.work_mode { 2 } else { 0 };
    let conv_mode_str = if opts.work_mode { "2" } else { "0" };
    let mode_id_str = if opts.work_mode { DEFAULT_MODE_ID } else { "0" };
    let deep_think_num = if effort_num > 0 { 10001 } else { 0 };
    let deep_think_str = if effort_num > 0 { "10001" } else { "0" };

    let mut body = json!({
        "client_meta": {
            "local_conversation_id": local_conv,
            "conversation_id": conv_id,
            "bot_id": DEFAULT_BOT_ID,
            "last_section_id": "",
            "last_message_index": Value::Null,
            "local_permissions": [
                { "permission_name": "ACCESS_COARSE_LOCATION", "status": 1 },
                { "permission_name": "ACCESS_FINE_LOCATION", "status": 1 },
                { "permission_name": "ACCESS_BACKGROUND_LOCATION", "status": 1 },
            ],
        },
        "messages": [{
            "local_message_id": msg_id,
            "content_block": [{
                "block_type": 10000,
                "content": {
                    "text_block": {
                        "text": opts.prompt_text,
                        "icon_url": "",
                        "icon_url_dark": "",
                        "summary": "",
                    },
                    "pc_event_block": "",
                },
                "block_id": uuid::Uuid::new_v4().to_string(),
                "parent_id": "",
                "meta_info": [],
                "append_fields": [],
            }],
            "message_status": 0,
        }],
        "option": {
            "create_time_ms": now_ms,
            "answer_with_suggest": false,
            "agent_mode": agent_mode_num,
            "need_deep_think": deep_think_num,
            "unique_key": unique_key,
            "start_seq": 0,
            "need_create_conversation": conv_id.is_empty(),
            "conversation_init_option": { "need_ack_conversation": true },
            "sse_recv_event_options": { "support_chunk_delta": true },
            "support_lazy_fetch_stream": true,
            "is_old_user": true,
            "message_storage_type": 0,
            "conversation_mode": conv_mode_num,
            "conversation_init_ext": {
                "model_item_key": opts.model_key,
                "reasoning_effort": opts.reasoning_effort,
                "mode_id": mode_id_str,
                "agent_task_param": if opts.work_mode { task_param.to_string() } else { String::new() },
            },
            "model_config": {
                "model_item_key": opts.model_key,
                "model_extra_params": {
                    "memory_profile": opts.memory_profile,
                    "total_window_size": opts.total_window,
                },
                "reasoning_effort": effort_num,
            },
            "aggregate_params": {
                "mention_skill_list": "[]",
                "mention_plugin_list": "[]",
                "mention_ext": "[{}]",
                "conversation_mode": conv_mode_str,
                "mode_id": mode_id_str,
                "model_item_key": opts.model_key,
                "agent_mode": agent_mode_str,
                "reasoning_effort": opts.reasoning_effort,
                "provider_id": "",
            },
            "ext": {
                "use_deep_think": deep_think_str,
                "agent_mode": agent_mode_str,
                "is_finish": "1",
                "conversation_init_option": "{\"need_ack_conversation\":true}",
                "commerce_credit_config_enable": "0",
            },
            "click_clear_context": false,
            "collect_id": "",
            "connector_info_list": [],
            "disable_sse_cache": false,
            "edit_query_id": [],
            "from_suggest": false,
            "is_ai_playground": false,
            "is_audio": false,
            "is_from_click_option": false,
            "is_from_click_softlink": false,
            "is_regen": false,
            "is_replace": false,
            "is_select_text": false,
            "message_from": 0,
            "no_replace_for_regen": false,
            "queue_client_state": { "queue_enabled": true, "queue_is_empty": true, "queue_submit_mode": 2 },
            "recovery_option": { "is_recovery": false, "append_sse_event_scene": 0 },
            "regen_instruction": "",
            "regen_query_id": [],
            "related_deleted_message_ids": {},
            "resend_for_regen": false,
            "scene_type": 0,
            "select_text_action": "",
            "send_message_scene": "",
            "shared_app_id": "",
            "shared_app_name": "",
            "tts_switch": false,
        },
        "ext": {
            "use_deep_think": deep_think_str,
            "agent_mode": agent_mode_str,
            "collection_id": "",
            "is_finish": "1",
            "commerce_credit_config_enable": "0",
            "conversation_init_option": "{\"project_id\":\"\",\"need_ack_conversation\":true}",
            "sub_conv_firstmet_type": if opts.work_mode { "1" } else { "0" },
        },
        "user_context": [],
    });

    if opts.work_mode {
        body["option"]["general_task_param"] = gtp.clone();
        body["option"]["ext"]["general_task_param"] = json!(gtp.to_string());
        body["ext"]["general_task_param"] = json!(gtp_top.to_string());
    }
    body
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DoubaoSsePiece {
    Text(String),
    Reasoning(String),
    Conversation {
        conversation_id: String,
        section_id: String,
    },
    Finish {
        end_type: i64,
        brief: String,
    },
    Error {
        code: i64,
        message: String,
    },
}

/// 解析单条豆包 SSE 事件。`saw_chunk_delta` 用于避免 `STREAM_CHUNK` 与 `CHUNK_DELTA` 重复输出同一段正文。
pub fn parse_sse_event(event: &str, data: &str, saw_chunk_delta: &mut bool) -> Vec<DoubaoSsePiece> {
    let payload = data.trim();
    if payload.is_empty() {
        return Vec::new();
    }
    let Ok(v) = serde_json::from_str::<Value>(payload) else {
        return Vec::new();
    };

    if event == "SSE_HEARTBEAT" {
        return Vec::new();
    }

    if let Some(code) = v
        .get("error_code")
        .or_else(|| v.get("code"))
        .and_then(Value::as_i64)
    {
        if code != 0 {
            let msg = v
                .get("error_msg")
                .or_else(|| v.get("message"))
                .or_else(|| v.get("msg"))
                .and_then(Value::as_str)
                .unwrap_or("豆包接口返回异常")
                .to_string();
            return vec![DoubaoSsePiece::Error { code, message: msg }];
        }
    }

    let mut out = Vec::new();
    match event {
        "CHUNK_DELTA" => {
            if let Some(t) = v
                .get("text")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                *saw_chunk_delta = true;
                out.push(DoubaoSsePiece::Text(t.to_string()));
            }
        }
        "STREAM_CHUNK" => {
            if let Some(ops) = v.get("patch_op").and_then(Value::as_array) {
                for op in ops {
                    let Some(blocks) = op
                        .pointer("/patch_value/content_block")
                        .and_then(Value::as_array)
                    else {
                        continue;
                    };
                    for b in blocks {
                        match b.get("block_type").and_then(Value::as_i64) {
                            Some(10000) if !*saw_chunk_delta => {
                                if let Some(t) = b
                                    .pointer("/content/text_block/text")
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                                {
                                    out.push(DoubaoSsePiece::Text(t.to_string()));
                                }
                            }
                            Some(10040) => {
                                let t = b
                                    .pointer("/content/thinking_block/content")
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                                    .or_else(|| {
                                        b.pointer("/content/thinking_block/streaming_title")
                                            .and_then(Value::as_str)
                                            .filter(|s| {
                                                let trimmed = s.trim();
                                                !trimmed.is_empty()
                                                    && !trimmed.starts_with("已深度思考")
                                                    && !trimmed.starts_with("思考完成")
                                                    && trimmed != "思考中"
                                                    && trimmed != "思考中..."
                                            })
                                    });
                                if let Some(reason) = t {
                                    out.push(DoubaoSsePiece::Reasoning(reason.to_string()));
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        "SSE_ACK" => {
            let conv = v
                .pointer("/ack_client_meta/conversation_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let sec = v
                .pointer("/ack_client_meta/section_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if !conv.is_empty() {
                out.push(DoubaoSsePiece::Conversation {
                    conversation_id: conv,
                    section_id: sec,
                });
            }
        }
        "SSE_REPLY_END" => {
            let end_type = v.get("end_type").and_then(Value::as_i64).unwrap_or(0);
            let brief = v
                .pointer("/msg_finish_attr/brief")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            out.push(DoubaoSsePiece::Finish { end_type, brief });
        }
        _ => {}
    }
    out
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaParseOut {
    pub total: f64,
    pub used: f64,
    pub remaining: f64,
    pub percent: f64,
    pub groups: Vec<QuotaGroupItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaGroupItem {
    pub name: String,
    pub total: f64,
    pub used: f64,
    pub percent: f64,
    pub end_time: Option<i64>,
}

fn num_of(v: &Value) -> f64 {
    match v {
        Value::Number(n) => n.as_f64().unwrap_or(0.0),
        Value::String(s) => s
            .replace([',', ' ', '¥', '$'], "")
            .trim()
            .parse::<f64>()
            .unwrap_or(0.0),
        _ => 0.0,
    }
}

fn collect_quota_recursive(v: &Value, out: &mut QuotaParseOut) {
    match v {
        Value::Object(map) => {
            if let Some(limits) = map.get("window_limits").and_then(Value::as_array) {
                let gname = map
                    .get("feature_group_name")
                    .and_then(Value::as_str)
                    .unwrap_or("额度包")
                    .to_string();
                for item in limits {
                    let total = item.get("total_amount").map_or(0.0, num_of);
                    let used = item.get("used_amount").map_or(0.0, num_of);
                    if total <= 0.0 && used <= 0.0 {
                        continue;
                    }
                    let end_time = item
                        .get("end_time")
                        .map(num_of)
                        .filter(|&t| t > 0.0)
                        .map(|t| t as i64);
                    out.total += total;
                    out.used += used;
                    out.groups.push(QuotaGroupItem {
                        name: gname.clone(),
                        total,
                        used,
                        percent: item.get("used_percent").map_or(0.0, num_of),
                        end_time,
                    });
                }
            }
            for child in map.values() {
                collect_quota_recursive(child, out);
            }
        }
        Value::Array(arr) => {
            for child in arr {
                collect_quota_recursive(child, out);
            }
        }
        _ => {}
    }
}

pub fn parse_quota_payload(payload: &Value) -> QuotaParseOut {
    let mut out = QuotaParseOut::default();
    if let Some(data) = payload.get("data") {
        collect_quota_recursive(data, &mut out);
    }
    out.remaining = (out.total - out.used).max(0.0);
    if out.total > 0.0 {
        out.percent = ((out.used / out.total) * 1000.0).round() / 10.0;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookie_parser_accepts_header_prefix_and_json_bundle() {
        let parsed =
            parse_cookie_input("Cookie: ttwid=abc; sessionid=sess_123456; s_v_web_id=verify_xyz")
                .unwrap();
        assert!(parsed.cookie.contains("sessionid=sess_123456"));
        assert_eq!(parsed.web_id.as_deref(), Some("verify_xyz"));
        assert!(parsed.account_ref.starts_with("doubao-"));

        let json_parsed = parse_cookie_input(
            r#"{"name":"主力号","cookie":"sid_tt=998877; odin_tt=1","device_id":"7123456"}"#,
        )
        .unwrap();
        assert_eq!(json_parsed.device_id, "7123456");
        assert_eq!(json_parsed.name_hint.as_deref(), Some("主力号"));
    }

    #[test]
    fn resolves_models_and_effort_suffixes() {
        let m1 = resolve_model("doubao/deepseek-v4-pro-high").unwrap();
        assert_eq!(m1.spec.id, "deepseek-v4-pro");
        assert_eq!(m1.effort, "3");

        let m2 = resolve_model("kimi-k3.1-pro").unwrap();
        assert_eq!(m2.spec.upstream_key, "person-kimi-k3-1-pro-261111");
        assert_eq!(m2.effort, "4");
        assert!(m2.spec.work_mode);

        let m3 = resolve_model("doubao/doubao-chat").unwrap();
        assert!(!m3.spec.work_mode);
        let body = build_chat_body(&BuildChatOptions {
            prompt_text: "你好",
            model_key: m3.spec.upstream_key,
            reasoning_effort: "0",
            memory_profile: m3.spec.memory_profile,
            total_window: m3.spec.context_window,
            device_id: "712345",
            conversation_id: None,
            work_mode: m3.spec.work_mode,
        });
        assert_eq!(body["option"]["agent_mode"], 0);
        assert_eq!(body["option"]["conversation_mode"], 0);
        assert!(body["option"].get("general_task_param").is_none());
    }

    #[test]
    fn sse_parser_deduplicates_chunk_delta_and_stream_chunk() {
        let mut saw = false;
        let p1 = parse_sse_event("CHUNK_DELTA", r#"{"text":"你好"}"#, &mut saw);
        assert_eq!(p1, vec![DoubaoSsePiece::Text("你好".into())]);
        assert!(saw);

        let p2 = parse_sse_event(
            "STREAM_CHUNK",
            r#"{"patch_op":[{"patch_value":{"content_block":[{"block_type":10000,"content":{"text_block":{"text":"你好"}}},{"block_type":10040,"content":{"thinking_block":{"streaming_title":"正在整理思路"}}}]}}]}"#,
            &mut saw,
        );
        assert_eq!(
            p2,
            vec![DoubaoSsePiece::Reasoning("正在整理思路".into())],
            "已有 CHUNK_DELTA 时不应重复发 block_type=10000 文本"
        );
    }
}
