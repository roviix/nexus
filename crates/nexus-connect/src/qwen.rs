//! Qwen Code（`@qwen-code/qwen-code`）：`~/.qwen/settings.json` + `~/.qwen/.env`。
//!
//! Qwen Code 读取 `~/.qwen/.env` 中的 `OPENAI_BASE_URL`、`OPENAI_API_KEY`、`OPENAI_MODEL`，
//! 并由 `settings.json` 指定 OpenAI 兼容认证模式与默认模型名。

use crate::gemini::{parse_dotenv, remove_dotenv_keys, upsert_dotenv};
use crate::{Seen, Target};
use nexus_core::{AppError, Result};
use serde_json::{json, Map, Value};

const ENV_KEYS: &[&str] = &["OPENAI_BASE_URL", "OPENAI_API_KEY", "OPENAI_MODEL"];

fn parse_json(existing: Option<&str>) -> Result<Map<String, Value>> {
    let Some(text) = existing.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(Map::new());
    };
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(_) => Err(
            AppError::invalid("~/.qwen/settings.json 顶层不是对象，没有改动它。")
                .with_hint("把它改成 `{ ... }` 的形状，或先备份后删掉再接入。"),
        ),
        Err(e) => Err(AppError::invalid(format!(
            "~/.qwen/settings.json 不是合法 JSON（{e}），没有改动它。"
        ))
        .with_hint("手动修好这份文件，或先备份后删掉它再接入。")),
    }
}

fn object<'a>(map: &'a mut Map<String, Value>, key: &str) -> &'a mut Map<String, Value> {
    let slot = map.entry(key).or_insert_with(|| json!({}));
    if !slot.is_object() {
        *slot = json!({});
    }
    slot.as_object_mut().expect("object")
}

fn pretty(m: Map<String, Value>) -> String {
    let mut s = serde_json::to_string_pretty(&Value::Object(m)).unwrap_or_else(|_| "{}".into());
    s.push('\n');
    s
}

pub fn merge_settings(existing: Option<&str>, t: &Target) -> Result<String> {
    let mut root = parse_json(existing)?;
    root.insert("selectedAuthType".into(), json!("openai"));
    let security = object(&mut root, "security");
    let auth = object(security, "auth");
    auth.insert("selectedType".into(), json!("openai"));

    let model_id = t.model.trim();
    if !model_id.is_empty() {
        let model_obj = object(&mut root, "model");
        model_obj.insert("name".into(), json!(model_id));
    }
    Ok(pretty(root))
}

pub fn merge_env(existing: Option<&str>, t: &Target) -> Result<String> {
    let pairs = [
        ("OPENAI_BASE_URL", t.v1_url()),
        ("OPENAI_API_KEY", t.api_key.clone()),
        ("OPENAI_MODEL", t.model.trim().to_string()),
    ];
    Ok(upsert_dotenv(existing, &pairs))
}

pub fn inspect(settings_text: Option<&str>, env_text: Option<&str>) -> Seen {
    let env_map = parse_dotenv(env_text);
    let base_url = env_map.get("OPENAI_BASE_URL").cloned();
    let api_key = env_map.get("OPENAI_API_KEY").cloned();
    let settings_model = settings_text
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|v| {
            v.pointer("/model/name")
                .and_then(Value::as_str)
                .or_else(|| v.get("model").and_then(Value::as_str))
                .map(str::trim)
                .filter(|m| !m.is_empty())
                .map(str::to_string)
        });
    let model = env_map.get("OPENAI_MODEL").cloned().or(settings_model);
    if base_url.is_none() {
        return Seen::default();
    }
    Seen {
        base_url,
        model,
        api_key,
    }
}

pub fn strip_settings(existing: &str) -> Result<Option<String>> {
    let mut root = parse_json(Some(existing))?;
    if root.get("selectedAuthType").and_then(Value::as_str) == Some("openai") {
        root.remove("selectedAuthType");
    }
    if let Some(sec) = root.get_mut("security").and_then(Value::as_object_mut) {
        if let Some(auth) = sec.get_mut("auth").and_then(Value::as_object_mut) {
            if auth.get("selectedType").and_then(Value::as_str) == Some("openai") {
                auth.remove("selectedType");
            }
            if auth.is_empty() {
                sec.remove("auth");
            }
        }
        if sec.is_empty() {
            root.remove("security");
        }
    }
    if let Some(m) = root.get_mut("model").and_then(Value::as_object_mut) {
        m.remove("name");
        if m.is_empty() {
            root.remove("model");
        }
    }
    if root.is_empty() {
        Ok(None)
    } else {
        Ok(Some(pretty(root)))
    }
}

pub fn strip_env(existing: &str) -> Result<Option<String>> {
    Ok(remove_dotenv_keys(existing, ENV_KEYS))
}
