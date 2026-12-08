//! 腾讯 WorkBuddy / CodeBuddy 客户端配置：`~/.workbuddy/models.json` 与 `~/.codebuddy/models.json`。
//!
//! 只管理 `vendor == "Nexus"` 的条目，用户自己手配的其他自定义模型原封保留。

use crate::{Seen, Target};
use nexus_core::{AppError, Result};
use serde_json::{json, Map, Value};

const NEXUS_VENDOR: &str = "Nexus";

fn parse_obj(raw: &str, label: &str) -> Result<Map<String, Value>> {
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(_) => Err(AppError::invalid(format!(
            "{label} 顶层不是 JSON 对象，没有改动它。"
        ))),
        Err(e) => Err(AppError::invalid(format!(
            "{label} 不是合法 JSON（{e}），没有改动它。"
        ))),
    }
}

fn inspect_single(raw: &str) -> Option<Seen> {
    let root = serde_json::from_str::<Value>(raw).ok()?;
    let models = root.get("models")?.as_array()?;
    let entry = models
        .iter()
        .find(|m| m.get("vendor").and_then(Value::as_str) == Some(NEXUS_VENDOR))?;
    let raw_url = entry.get("url").and_then(Value::as_str)?.trim();
    let base_url = raw_url
        .strip_suffix("/chat/completions")
        .unwrap_or(raw_url)
        .to_string();
    let model = entry
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let api_key = entry
        .get("apiKey")
        .and_then(Value::as_str)
        .map(str::to_string);
    Some(Seen {
        base_url: Some(base_url),
        model,
        api_key,
    })
}

pub(crate) fn inspect(workbuddy_json: Option<&str>, codebuddy_json: Option<&str>) -> Seen {
    workbuddy_json
        .and_then(inspect_single)
        .or_else(|| codebuddy_json.and_then(inspect_single))
        .unwrap_or_default()
}

pub(crate) fn merge(existing: Option<&str>, target: &Target, label: &str) -> Result<String> {
    let mut root = match existing {
        Some(raw) if !raw.trim().is_empty() => parse_obj(raw, label)?,
        _ => Map::new(),
    };

    let mut removed_ids: Vec<String> = Vec::new();
    let mut models: Vec<Value> = match root.remove("models") {
        Some(Value::Array(arr)) => arr
            .into_iter()
            .filter(|item| {
                let is_nexus = item.get("vendor").and_then(Value::as_str) == Some(NEXUS_VENDOR);
                if is_nexus {
                    if let Some(id) = item.get("id").and_then(Value::as_str) {
                        removed_ids.push(id.to_string());
                    }
                }
                !is_nexus
            })
            .collect(),
        Some(_) => {
            return Err(AppError::invalid(format!(
                "{label} 里的 `models` 不是数组，没有改动它。"
            )));
        }
        None => Vec::new(),
    };

    let base = target.base_url.trim_end_matches('/');
    let chat_url = if base.ends_with("/v1") {
        format!("{base}/chat/completions")
    } else {
        format!("{base}/v1/chat/completions")
    };
    let model_id = if target.model.trim().is_empty() {
        "deepseek-v4-pro".to_string()
    } else {
        target.model.trim().to_string()
    };

    models.insert(
        0,
        json!({
            "id": model_id,
            "name": format!("{model_id} (Nexus)"),
            "vendor": NEXUS_VENDOR,
            "apiKey": target.api_key,
            "url": chat_url,
            "maxInputTokens": 200000,
            "maxOutputTokens": 32000,
            "supportsToolCall": true,
            "supportsImages": true,
        }),
    );

    let mut available: Vec<Value> = match root.remove("availableModels") {
        Some(Value::Array(arr)) => arr
            .into_iter()
            .filter(|v| {
                v.as_str()
                    .map(|s| !removed_ids.iter().any(|old| old == s) && s != model_id)
                    .unwrap_or(true)
            })
            .collect(),
        _ => Vec::new(),
    };
    available.insert(0, Value::String(model_id));

    root.insert("models".into(), Value::Array(models));
    root.insert("availableModels".into(), Value::Array(available));

    let mut text = serde_json::to_string_pretty(&Value::Object(root))
        .map_err(|e| AppError::internal(format!("{label} 序列化失败：{e}")))?;
    text.push('\n');
    Ok(text)
}

pub(crate) fn strip(existing: &str, label: &str) -> Result<Option<String>> {
    let mut root = parse_obj(existing, label)?;
    let mut removed_ids: Vec<String> = Vec::new();
    if let Some(Value::Array(arr)) = root.get_mut("models") {
        arr.retain(|item| {
            let is_nexus = item.get("vendor").and_then(Value::as_str) == Some(NEXUS_VENDOR);
            if is_nexus {
                if let Some(id) = item.get("id").and_then(Value::as_str) {
                    removed_ids.push(id.to_string());
                }
            }
            !is_nexus
        });
        if arr.is_empty() {
            root.remove("models");
        }
    }
    if let Some(Value::Array(arr)) = root.get_mut("availableModels") {
        arr.retain(|v| {
            v.as_str()
                .map(|s| !removed_ids.iter().any(|old| old == s))
                .unwrap_or(true)
        });
        if arr.is_empty() {
            root.remove("availableModels");
        }
    }
    if root.is_empty() {
        return Ok(None);
    }
    let mut text = serde_json::to_string_pretty(&Value::Object(root))
        .map_err(|e| AppError::internal(format!("{label} 序列化失败：{e}")))?;
    text.push('\n');
    Ok(Some(text))
}
