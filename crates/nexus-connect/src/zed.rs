//! Zed 编辑器：`~/.config/zed/settings.json`（Windows 为 `%APPDATA%\Zed\settings.json`）。
//!
//! Zed 的配置文件允许 `//`、`/* */` 注释与尾随逗号（JSONC），写入前先备份完整原文件；
//! 通过 Zed 原生 `language_models.ollama` 对接网关 `/client/zed`（免系统钥匙串弹窗，支持工具调用、视觉与思考）。

use crate::{Seen, Target};
use nexus_core::{AppError, Result};
use serde_json::{json, Map, Value};

const DEFAULT_MAX_TOKENS: u64 = 200_000;

/// 保留字符串字面量原样，剥除 JSONC 的行注释、块注释与对象/数组末尾多余逗号。
pub(crate) fn strip_jsonc(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut no_comments = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let mut in_str = false;
    while i < bytes.len() {
        if in_str {
            no_comments.push(bytes[i]);
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                no_comments.push(bytes[i + 1]);
                i += 2;
                continue;
            }
            if bytes[i] == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'"' {
            in_str = true;
            no_comments.push(bytes[i]);
            i += 1;
            continue;
        }
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        no_comments.push(bytes[i]);
        i += 1;
    }

    // 第二趟：剥除 `}` 或 `]` 前的尾随逗号。
    let mut clean = Vec::with_capacity(no_comments.len());
    let mut j = 0;
    let mut str_mode = false;
    while j < no_comments.len() {
        let b = no_comments[j];
        if str_mode {
            clean.push(b);
            if b == b'\\' && j + 1 < no_comments.len() {
                clean.push(no_comments[j + 1]);
                j += 2;
                continue;
            }
            if b == b'"' {
                str_mode = false;
            }
            j += 1;
            continue;
        }
        if b == b'"' {
            str_mode = true;
            clean.push(b);
            j += 1;
            continue;
        }
        if b == b',' {
            let mut k = j + 1;
            while k < no_comments.len() && no_comments[k].is_ascii_whitespace() {
                k += 1;
            }
            if k < no_comments.len() && (no_comments[k] == b'}' || no_comments[k] == b']') {
                j += 1;
                continue;
            }
        }
        clean.push(b);
        j += 1;
    }
    String::from_utf8_lossy(&clean).into_owned()
}

fn parse(existing: Option<&str>) -> Result<Map<String, Value>> {
    let Some(text) = existing.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(Map::new());
    };
    let cleaned = strip_jsonc(text);
    if cleaned.trim().is_empty() {
        return Ok(Map::new());
    }
    match serde_json::from_str::<Value>(&cleaned) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(_) => Err(
            AppError::invalid("Zed settings.json 顶层不是对象，没有改动它。")
                .with_hint("把它改成 `{ ... }` 的形状，或先备份后删掉再接入。"),
        ),
        Err(e) => Err(AppError::invalid(format!(
            "Zed settings.json 无法解析（{e}），没有改动它。"
        ))
        .with_hint("手动检查语法错误，或先备份后删掉它再接入。")),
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

pub fn merge(existing: Option<&str>, t: &Target) -> Result<String> {
    let model_id = t.model.trim();
    let mut root = parse(existing)?;

    let lms = object(&mut root, "language_models");
    let ollama = object(lms, "ollama");
    ollama.insert("api_url".into(), json!(t.root_url()));

    if !model_id.is_empty() {
        let mut avail: Vec<Value> = ollama
            .get("available_models")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|item| {
                item.get("name").and_then(Value::as_str) != Some(model_id)
                    && !item
                        .get("display_name")
                        .and_then(Value::as_str)
                        .is_some_and(|d| d.starts_with("Nexus · "))
            })
            .collect();
        avail.insert(
            0,
            json!({
                "name": model_id,
                "display_name": format!("Nexus · {model_id}"),
                "max_tokens": DEFAULT_MAX_TOKENS,
                "supports_tools": true,
                "supports_images": true,
                "supports_thinking": true,
            }),
        );
        ollama.insert("available_models".into(), Value::Array(avail));

        let agent = object(&mut root, "agent");
        agent.insert(
            "default_model".into(),
            json!({
                "provider": "ollama",
                "model": model_id,
            }),
        );
    }

    Ok(pretty(root))
}

pub fn inspect(existing: Option<&str>) -> Seen {
    let Some(text) = existing else {
        return Seen::default();
    };
    let cleaned = strip_jsonc(text);
    let Ok(v) = serde_json::from_str::<Value>(&cleaned) else {
        return Seen::default();
    };
    let base_url = v
        .pointer("/language_models/ollama/api_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if base_url.is_none() {
        return Seen::default();
    }
    let agent_model = (v
        .pointer("/agent/default_model/provider")
        .and_then(Value::as_str)
        == Some("ollama"))
    .then(|| {
        v.pointer("/agent/default_model/model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    })
    .flatten();
    let avail_model = v
        .pointer("/language_models/ollama/available_models/0/name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Seen {
        base_url,
        model: agent_model.or(avail_model),
        api_key: None,
    }
}

pub fn strip(existing: &str) -> Result<Option<String>> {
    let mut root = parse(Some(existing))?;
    if let Some(lms) = root
        .get_mut("language_models")
        .and_then(Value::as_object_mut)
    {
        if let Some(ollama) = lms.get_mut("ollama").and_then(Value::as_object_mut) {
            ollama.remove("api_url");
            if let Some(arr) = ollama
                .get_mut("available_models")
                .and_then(Value::as_array_mut)
            {
                arr.retain(|item| {
                    !item
                        .get("display_name")
                        .and_then(Value::as_str)
                        .is_some_and(|d| d.starts_with("Nexus · "))
                });
                if arr.is_empty() {
                    ollama.remove("available_models");
                }
            }
            if ollama.is_empty() {
                lms.remove("ollama");
            }
        }
        if lms.is_empty() {
            root.remove("language_models");
        }
    }
    if let Some(agent) = root.get_mut("agent").and_then(Value::as_object_mut) {
        if agent
            .get("default_model")
            .and_then(|d| d.get("provider"))
            .and_then(Value::as_str)
            == Some("ollama")
        {
            agent.remove("default_model");
        }
        if agent.is_empty() {
            root.remove("agent");
        }
    }
    if root.is_empty() {
        Ok(None)
    } else {
        Ok(Some(pretty(root)))
    }
}
