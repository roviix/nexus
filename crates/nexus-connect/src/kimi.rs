//! Kimi CLI（`kimi` / `kimi-cli`）：`~/.kimi/config.toml`。
//!
//! 走 `type = "anthropic"` 写入 `[providers.nexus]` 与 `[models."<model>"]`：
//! 1. Kimi CLI 对 `anthropic` 供应商直接把不带 `/v1` 的根地址交给客户端请求 `/v1/messages`；
//! 2. 终端里残留的 `KIMI_BASE_URL` / `OPENAI_BASE_URL` 不会覆盖 `anthropic` 类型供应商的地址；
//! 3. 用 `toml_edit` 原地合并，用户原有的注释与其他供应商、模型原样保留。

use crate::{Seen, Target};
use nexus_core::{AppError, Result};
use toml_edit::{value, Array, DocumentMut, Item, Table};

pub const PROVIDER: &str = "nexus";

fn parse(existing: Option<&str>) -> Result<DocumentMut> {
    let Some(text) = existing else {
        return Ok(DocumentMut::new());
    };
    text.parse::<DocumentMut>().map_err(|e| {
        AppError::invalid(format!(
            "~/.kimi/config.toml 不是合法的 TOML（{e}），没有改动它。"
        ))
        .with_hint("手动修好这份文件，或先备份后删掉它再接入。")
    })
}

pub fn merge(existing: Option<&str>, t: &Target) -> Result<String> {
    let mut doc = parse(existing)?;
    let model = if t.model.trim().is_empty() {
        "kimi-for-coding"
    } else {
        t.model.trim()
    };

    doc["default_model"] = value(model);
    doc["default_thinking"] = value(true);

    let providers = doc.entry("providers").or_insert(Item::Table(Table::new()));
    if !providers.is_table() {
        *providers = Item::Table(Table::new());
    }
    let providers = providers.as_table_mut().expect("刚确认过是表");
    providers.set_implicit(true);

    let ours = providers
        .entry(PROVIDER)
        .or_insert(Item::Table(Table::new()));
    if !ours.is_table() {
        *ours = Item::Table(Table::new());
    }
    let ours = ours.as_table_mut().expect("刚确认过是表");
    ours["type"] = value("anthropic");
    ours["base_url"] = value(t.root_url());
    ours["api_key"] = value(t.api_key.as_str());

    let models = doc.entry("models").or_insert(Item::Table(Table::new()));
    if !models.is_table() {
        *models = Item::Table(Table::new());
    }
    let models = models.as_table_mut().expect("刚确认过是表");
    models.set_implicit(true);

    let stale_keys: Vec<String> = models
        .iter()
        .filter_map(|(k, item)| {
            let is_ours = item
                .get("provider")
                .and_then(Item::as_str)
                .is_some_and(|p| p == PROVIDER);
            (is_ours && k != model).then(|| k.to_string())
        })
        .collect();
    for k in stale_keys {
        models.remove(&k);
    }

    let entry = models.entry(model).or_insert(Item::Table(Table::new()));
    if !entry.is_table() {
        *entry = Item::Table(Table::new());
    }
    let entry = entry.as_table_mut().expect("刚确认过是表");
    entry["provider"] = value(PROVIDER);
    entry["model"] = value(model);
    entry["max_context_size"] = value(262_144i64);
    let mut caps = Array::new();
    caps.push("thinking");
    caps.push("image_in");
    entry["capabilities"] = value(caps);

    Ok(doc.to_string())
}

pub fn strip(existing: &str) -> Result<Option<String>> {
    let mut doc = parse(Some(existing))?;
    let default_model = doc
        .get("default_model")
        .and_then(Item::as_str)
        .map(str::to_string);

    let mut drop_default = false;
    let mut drop_models = false;
    if let Some(models) = doc.get_mut("models").and_then(Item::as_table_mut) {
        let our_keys: Vec<String> = models
            .iter()
            .filter(|(_, item)| {
                item.get("provider")
                    .and_then(Item::as_str)
                    .is_some_and(|p| p == PROVIDER)
            })
            .map(|(k, _)| k.to_string())
            .collect();
        if let Some(ref dm) = default_model {
            if our_keys.iter().any(|k| k == dm) {
                drop_default = true;
            }
        }
        for k in our_keys {
            models.remove(&k);
        }
        drop_models = models.is_empty();
    }
    if drop_default {
        doc.remove("default_model");
        if drop_models {
            doc.remove("default_thinking");
        }
    }
    if drop_models {
        doc.remove("models");
    }

    let mut drop_providers = false;
    if let Some(providers) = doc.get_mut("providers").and_then(Item::as_table_mut) {
        providers.remove(PROVIDER);
        drop_providers = providers.is_empty();
    }
    if drop_providers {
        doc.remove("providers");
    }

    let text = doc.to_string();
    if text.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(text))
}

pub fn inspect(existing: Option<&str>) -> Seen {
    let Ok(doc) = parse(existing) else {
        return Seen::default();
    };
    let Some(default_model) = doc
        .get("default_model")
        .and_then(Item::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Seen::default();
    };
    let Some(model_entry) = doc.get("models").and_then(|m| m.get(default_model)) else {
        return Seen::default();
    };
    if model_entry.get("provider").and_then(Item::as_str) != Some(PROVIDER) {
        return Seen::default();
    }
    let ours = doc.get("providers").and_then(|p| p.get(PROVIDER));
    let field = |k: &str| {
        ours.and_then(|p| p.get(k))
            .and_then(Item::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let model = model_entry
        .get("model")
        .and_then(Item::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| Some(default_model.to_string()));
    Seen {
        base_url: field("base_url"),
        model,
        api_key: field("api_key"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(model: &str) -> Target {
        Target::simple("http://127.0.0.1:8787/client/kimi", "nx-kimi-1", model)
    }

    #[test]
    fn merge_quotes_dotted_models_and_preserves_user_entries() {
        let existing = r#"# my kimi config
default_model = "kimi-code/kimi-for-coding"

[providers.kimi]
type = "kimi"
base_url = "https://api.kimi.com/coding/v1"
api_key = "sk-user"

[models."kimi-code/kimi-for-coding"]
provider = "kimi"
model = "kimi-for-coding"
max_context_size = 262144
"#;
        let out = merge(Some(existing), &target("kimi-k3.1-pro")).unwrap();
        assert!(out.starts_with("# my kimi config"), "{out}");
        assert!(out.contains("[providers.kimi]"));
        assert!(out.contains("[providers.nexus]"));
        assert!(out.contains(r#"type = "anthropic""#));
        assert!(out.contains(r#"base_url = "http://127.0.0.1:8787/client/kimi""#));
        assert!(out.contains(r#"[models."kimi-k3.1-pro"]"#), "{out}");

        let seen = inspect(Some(&out));
        assert_eq!(
            seen.base_url.as_deref(),
            Some("http://127.0.0.1:8787/client/kimi")
        );
        assert_eq!(seen.model.as_deref(), Some("kimi-k3.1-pro"));
        assert_eq!(seen.api_key.as_deref(), Some("nx-kimi-1"));

        // 换模型后旧的 nexus 模型条目被替换，但用户自己的 kimi 模型仍在
        let out2 = merge(Some(&out), &target("claude-sonnet-5")).unwrap();
        assert!(!out2.contains("kimi-k3.1-pro"));
        assert!(out2.contains("kimi-code/kimi-for-coding"));
        assert_eq!(
            inspect(Some(&out2)).model.as_deref(),
            Some("claude-sonnet-5")
        );

        let stripped = strip(&out2).unwrap().unwrap();
        assert!(stripped.contains("[providers.kimi]"));
        assert!(!stripped.contains("nexus"));
    }

    #[test]
    fn merge_from_nothing_and_strip_back_to_nothing() {
        let out = merge(None, &target("kimi-for-coding")).unwrap();
        assert!(strip(&out).unwrap().is_none());
    }
}
