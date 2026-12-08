//! Gemini CLI（`@google/gemini-cli`）：`~/.gemini/settings.json` + `~/.gemini/.env`。
//!
//! Gemini CLI 启动时自动加载 `~/.gemini/.env` 中的 `GOOGLE_GEMINI_BASE_URL` 与 `GEMINI_API_KEY`，
//! 并由 `settings.json` 的 `security.auth.selectedType = "gemini-api-key"` 跳过交互式网页登录。
//! 网关侧已在 `/client/gemini/v1beta/models/*` 提供完整的 Google Gemini 原生协议。

use crate::{Seen, Target};
use nexus_core::{AppError, Result};
use serde_json::{json, Map, Value};

const ENV_KEYS: &[&str] = &["GOOGLE_GEMINI_BASE_URL", "GEMINI_API_KEY", "GEMINI_MODEL"];

fn parse_json(existing: Option<&str>) -> Result<Map<String, Value>> {
    let Some(text) = existing.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(Map::new());
    };
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(_) => Err(
            AppError::invalid("~/.gemini/settings.json 顶层不是对象，没有改动它。")
                .with_hint("把它改成 `{ ... }` 的形状，或先备份后删掉再接入。"),
        ),
        Err(e) => Err(AppError::invalid(format!(
            "~/.gemini/settings.json 不是合法 JSON（{e}），没有改动它。"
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
    let security = object(&mut root, "security");
    let auth = object(security, "auth");
    auth.insert("selectedType".into(), json!("gemini-api-key"));

    let model_id = t.model.trim();
    if !model_id.is_empty() {
        let model_obj = object(&mut root, "model");
        model_obj.insert("name".into(), json!(model_id));
    }
    Ok(pretty(root))
}

pub fn merge_env(existing: Option<&str>, t: &Target) -> Result<String> {
    let pairs = [
        ("GOOGLE_GEMINI_BASE_URL", t.root_url()),
        ("GEMINI_API_KEY", t.api_key.clone()),
        ("GEMINI_MODEL", t.model.trim().to_string()),
    ];
    Ok(upsert_dotenv(existing, &pairs))
}

pub fn inspect(settings_text: Option<&str>, env_text: Option<&str>) -> Seen {
    let env_map = parse_dotenv(env_text);
    let base_url = env_map.get("GOOGLE_GEMINI_BASE_URL").cloned();
    let api_key = env_map.get("GEMINI_API_KEY").cloned();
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
    let model = env_map.get("GEMINI_MODEL").cloned().or(settings_model);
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
    if let Some(sec) = root.get_mut("security").and_then(Value::as_object_mut) {
        if let Some(auth) = sec.get_mut("auth").and_then(Value::as_object_mut) {
            if auth.get("selectedType").and_then(Value::as_str) == Some("gemini-api-key") {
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

pub(crate) fn parse_dotenv(text: Option<&str>) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    let Some(raw) = text else { return out };
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let body = trimmed.strip_prefix("export ").unwrap_or(trimmed).trim();
        let Some((k, v)) = body.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let mut val = v.trim();
        if (val.starts_with('"') && val.ends_with('"') && val.len() >= 2)
            || (val.starts_with('\'') && val.ends_with('\'') && val.len() >= 2)
        {
            val = &val[1..val.len() - 1];
        }
        if !key.is_empty() && !val.is_empty() {
            out.insert(key.to_string(), val.to_string());
        }
    }
    out
}

pub(crate) fn upsert_dotenv<'a>(existing: Option<&str>, pairs: &'a [(&'a str, String)]) -> String {
    let mut seen: std::collections::HashSet<&'a str> = std::collections::HashSet::new();
    let mut lines: Vec<String> = Vec::new();
    if let Some(raw) = existing {
        for line in raw.lines() {
            let trimmed = line.trim();
            let body = trimmed.strip_prefix("export ").unwrap_or(trimmed).trim();
            if !trimmed.starts_with('#') {
                if let Some((k, _)) = body.split_once('=') {
                    let key = k.trim();
                    if let Some((matched_key, new_val)) = pairs.iter().find(|(pk, _)| *pk == key) {
                        seen.insert(*matched_key);
                        if !new_val.is_empty() {
                            lines.push(format!("{key}={}", format_dotenv_val(new_val)));
                        }
                        continue;
                    }
                }
            }
            lines.push(line.to_string());
        }
    }
    for (k, v) in pairs {
        if !seen.contains(k) && !v.is_empty() {
            lines.push(format!("{k}={}", format_dotenv_val(v)));
        }
    }
    let mut out = lines.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    out
}

pub(crate) fn remove_dotenv_keys(existing: &str, keys: &[&str]) -> Option<String> {
    let mut kept: Vec<&str> = Vec::new();
    for line in existing.lines() {
        let trimmed = line.trim();
        let body = trimmed.strip_prefix("export ").unwrap_or(trimmed).trim();
        if !trimmed.starts_with('#') {
            if let Some((k, _)) = body.split_once('=') {
                if keys.contains(&k.trim()) {
                    continue;
                }
            }
        }
        kept.push(line);
    }
    if kept
        .iter()
        .all(|l| l.trim().is_empty() || l.trim().starts_with('#'))
        && !existing.lines().any(|l| l.trim().starts_with('#'))
    {
        return None;
    }
    if kept.is_empty() {
        None
    } else {
        let mut out = kept.join("\n");
        out.push('\n');
        Some(out)
    }
}

fn format_dotenv_val(v: &str) -> String {
    if v.contains(char::is_whitespace) || v.contains('#') || v.contains('"') || v.contains('\'') {
        format!("\"{}\"", v.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        v.to_string()
    }
}
