//! 行内工具调用标记（DSML / XML `<tool_calls>` / `<invoke>`）解析与流式过滤。
//!
//! DeepSeek V3.2 / V4、GLM、Kimi 等模型在国内中转、WorkBuddy、豆包工作、Qoder 等后端上，
//! 偶发把工具调用直接拼进 `content` 文本（如 `<｜DSML｜function_calls><｜DSML｜invoke name="...">`、
//! `<｜｜DSML｜｜tool_calls>` 或 `<tool_calls><invoke name="...">`），而不是放进结构化的
//! `tool_calls` 字段。若原样吐给下游客户端，Claude Code / Codex / OpenCode 只会印出一堆原始标签，
//! 工具根本不会执行。
//!
//! 本模块在服务端开启了工具定义（`!tools.is_empty()`）时：
//! 1. 严格跳过 Markdown 代码围栏（```` ``` ```` / `~~~`）、行内反引号代码（`` `...` ``）、XML 注释与外部 CDATA；
//! 2. 流式截留末尾可能正在生成的工具调用开标签前缀（如 `<｜｜DSML`、`<tool_`），绝不阻塞普通 `<` 比较符；
//! 3. 将完整的 `<invoke>` 块转为结构化 [`ToolCall`]，并按客户端声明的参数类型（整数、布尔、数组、对象）做无损转型。

use crate::normalized::{ToolCall, ToolDef};
use serde_json::{Map, Value};

const DSML_PREFIXES: &[&str] = &[
    "｜｜DSML｜｜",
    "||DSML||",
    "｜DSML｜",
    "|DSML|",
    "｜dsml｜",
    "|dsml|",
    "｜｜dsml｜｜",
    "||dsml||",
];

const WRAPPER_NAMES: &[&str] = &[
    "tool_calls",
    "tool-calls",
    "toolcalls",
    "tool_call",
    "tool-call",
    "function_calls",
    "function-calls",
    "functioncalls",
];

#[derive(Debug, Clone)]
struct Tag {
    start: usize,
    /// `>` 所在的字节下标（闭区间末尾为 `end + 1`）。
    end: usize,
    name: String,
    closing: bool,
    self_closing: bool,
    dsml_like: bool,
    attrs: String,
}

fn is_wrapper_name(name: &str) -> bool {
    WRAPPER_NAMES.contains(&name)
}

fn consume_dsml_prefix(text: &str, idx: usize) -> Option<usize> {
    let rest = text.get(idx..)?;
    for prefix in DSML_PREFIXES {
        if rest.starts_with(prefix) {
            return Some(idx + prefix.len());
        }
    }
    // 兼容混排全角/半角竖线与字母的 6~8 字符 DSML 前缀。
    let mut normalized = String::new();
    let mut byte_len = 0usize;
    for ch in rest.chars().take(8) {
        let code = ch as u32;
        let mapped = if (0xFF01..=0xFF5E).contains(&code) {
            char::from_u32(code - 0xFEE0).unwrap_or(ch)
        } else {
            ch
        };
        normalized.push(mapped.to_ascii_uppercase());
        byte_len += ch.len_utf8();
        if normalized == "|DSML|" || normalized == "||DSML||" {
            return Some(idx + byte_len);
        }
    }
    None
}

fn scan_tag_at(text: &str, start: usize) -> Option<Tag> {
    let bytes = text.as_bytes();
    if bytes.get(start).copied() != Some(b'<') {
        return None;
    }
    let mut idx = start + 1;
    let closing = if bytes.get(idx).copied() == Some(b'/') {
        idx += 1;
        true
    } else {
        false
    };
    while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
        idx += 1;
    }
    if idx >= bytes.len() {
        return None;
    }
    let (name_start, dsml_like) = match consume_dsml_prefix(text, idx) {
        Some(next) => (next, true),
        None => (idx, false),
    };
    let mut name_end = name_start;
    while name_end < bytes.len() {
        let b = bytes[name_end];
        if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' {
            name_end += 1;
        } else {
            break;
        }
    }
    if name_end == name_start {
        return None;
    }
    let raw_name = text.get(name_start..name_end)?.to_ascii_lowercase();
    let canonical = if is_wrapper_name(&raw_name) {
        "tool_calls".to_string()
    } else {
        raw_name
    };

    let attr_start = name_end;
    let mut pos = attr_start;
    let mut in_quote: Option<u8> = None;
    while pos < bytes.len() {
        let b = bytes[pos];
        if let Some(q) = in_quote {
            if b == q {
                in_quote = None;
            }
            pos += 1;
            continue;
        }
        if b == b'"' || b == b'\'' {
            in_quote = Some(b);
            pos += 1;
            continue;
        }
        if b == b'>' {
            let mut attr_end = pos;
            let self_closing = if pos > attr_start && bytes[pos - 1] == b'/' {
                attr_end = pos - 1;
                true
            } else {
                false
            };
            let attrs = text.get(attr_start..attr_end)?.trim().to_string();
            return Some(Tag {
                start,
                end: pos,
                name: canonical,
                closing,
                self_closing,
                dsml_like,
                attrs,
            });
        }
        // 未引号包裹时若再次遇到 `<`，说明前一个 `<` 只是散落的普通小于号（如 `if a < b`）。
        if b == b'<' {
            return None;
        }
        pos += 1;
    }
    None
}

/// 判断是否是行内代码跨度 `` `...` `` 或 ```` ``...`` ````（不含 3 个及以上反引号的围栏）。
/// 返回 `Some((end_pos, closed))`。
fn scan_inline_code_span(text: &str, start: usize) -> Option<(usize, bool)> {
    let bytes = text.as_bytes();
    if bytes.get(start).copied() != Some(b'`') {
        return None;
    }
    let mut ticks = 0usize;
    while start + ticks < bytes.len() && bytes[start + ticks] == b'`' {
        ticks += 1;
    }
    if ticks >= 3 {
        return None;
    }
    let mut i = start + ticks;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let mut end_ticks = 0usize;
            while i + end_ticks < bytes.len() && bytes[i + end_ticks] == b'`' {
                end_ticks += 1;
            }
            if end_ticks == ticks {
                return Some((i + end_ticks, true));
            }
            i += end_ticks;
        } else {
            i += 1;
        }
    }
    Some((bytes.len(), false))
}

/// 若行首（允许最多 3 个空格）是 ```` ``` ```` 或 `~~~`，返回围栏字符与长度。
fn line_fence_marker(line: &str) -> Option<(u8, usize)> {
    let bytes = line.as_bytes();
    let mut spaces = 0usize;
    while spaces < bytes.len() && bytes[spaces] == b' ' && spaces < 4 {
        spaces += 1;
    }
    if spaces >= 4 || spaces >= bytes.len() {
        return None;
    }
    let marker = bytes[spaces];
    if marker != b'`' && marker != b'~' {
        return None;
    }
    let mut count = 0usize;
    while spaces + count < bytes.len() && bytes[spaces + count] == marker {
        count += 1;
    }
    (count >= 3).then_some((marker, count))
}

fn find_matching_close(text: &str, open: &Tag) -> Option<Tag> {
    if open.self_closing {
        return Some(open.clone());
    }
    let mut depth = 1usize;
    let mut i = open.end + 1;
    let bytes = text.as_bytes();
    while i < bytes.len() {
        if text[i..].starts_with("<![CDATA[") {
            let end = text[i + 9..].find("]]>")?;
            i += 9 + end + 3;
            continue;
        }
        if text[i..].starts_with("<!--") {
            let end = text[i + 4..].find("-->")?;
            i += 4 + end + 3;
            continue;
        }
        if bytes[i] == b'<' {
            if let Some(tag) = scan_tag_at(text, i) {
                if tag.name == open.name {
                    if tag.closing {
                        depth -= 1;
                        if depth == 0 {
                            return Some(tag);
                        }
                    } else if !tag.self_closing {
                        depth += 1;
                    }
                }
                i = tag.end + 1;
                continue;
            }
        }
        i += text[i..].chars().next().map_or(1, char::len_utf8);
    }
    None
}

fn unescape_xml(raw: &str) -> String {
    if !raw.contains('&') {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';') {
            let entity = &after[..semi];
            let decoded = match entity {
                "lt" => Some('<'),
                "gt" => Some('>'),
                "amp" => Some('&'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                _ if entity.starts_with('#') => {
                    entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                }
                _ => None,
            };
            if let Some(ch) = decoded {
                out.push(ch);
                rest = &after[semi + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    out
}

fn parse_attributes(attrs_raw: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let bytes = attrs_raw.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let key_start = i;
        while i < bytes.len()
            && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'-' | b':'))
        {
            i += 1;
        }
        if i == key_start {
            i += 1;
            continue;
        }
        let key = attrs_raw[key_start..i].to_ascii_lowercase();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if bytes.get(i).copied() != Some(b'=') {
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let Some(&quote) = bytes.get(i) else { break };
        if quote != b'"' && quote != b'\'' {
            continue;
        }
        i += 1;
        let val_start = i;
        while i < bytes.len() && bytes[i] != quote {
            i += 1;
        }
        let val = unescape_xml(&attrs_raw[val_start..i.min(bytes.len())]);
        out.push((key, val));
        if i < bytes.len() {
            i += 1;
        }
    }
    out
}

fn attr_get<'a>(attrs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.as_str())
}

/// 解析 Qwen 行内简写属性（如 `<function=Read>`、`<parameter=path>` 里的 `=Read`）。
fn shorthand_eq_value(attrs_raw: &str) -> Option<String> {
    let rest = attrs_raw.trim().strip_prefix('=')?.trim();
    if rest.is_empty() {
        return None;
    }
    let unquoted = rest
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| rest.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
        .unwrap_or(rest)
        .trim();
    (!unquoted.is_empty()).then(|| unescape_xml(unquoted))
}

fn expected_param_types<'a>(tool_def: Option<&'a ToolDef>, param: &str) -> Vec<&'a str> {
    let Some(prop) = tool_def
        .and_then(|d| d.parameters.get("properties"))
        .and_then(|p| p.get(param))
    else {
        return Vec::new();
    };
    let mut types = Vec::new();
    if let Some(s) = prop.get("type").and_then(Value::as_str) {
        types.push(s);
    } else if let Some(arr) = prop.get("type").and_then(Value::as_array) {
        for item in arr {
            if let Some(s) = item.as_str() {
                types.push(s);
            }
        }
    }
    for union_key in ["anyOf", "oneOf"] {
        if let Some(arr) = prop.get(union_key).and_then(Value::as_array) {
            for item in arr {
                if let Some(s) = item.get("type").and_then(Value::as_str) {
                    types.push(s);
                }
            }
        }
    }
    types
}

fn coerce_param_value(raw: String, force_non_string: bool, expected_types: &[&str]) -> Value {
    let trimmed = raw.trim();
    if force_non_string {
        if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
            return val;
        }
    }
    if expected_types.is_empty() || expected_types.contains(&"string") {
        // 即便允许 string，若只声明了非 string 类型才做强转；包含 string 时保留原字符串以免把 "001" 转成 1。
        if expected_types.is_empty() || expected_types.contains(&"string") {
            return Value::String(raw);
        }
    }
    for ty in expected_types {
        match *ty {
            "integer" => {
                if let Ok(n) = trimmed.parse::<i64>() {
                    return Value::from(n);
                }
            }
            "number" => {
                if let Ok(n) = trimmed.parse::<f64>() {
                    if let Some(num) = serde_json::Number::from_f64(n) {
                        return Value::Number(num);
                    }
                }
            }
            "boolean" => {
                if trimmed.eq_ignore_ascii_case("true") {
                    return Value::Bool(true);
                }
                if trimmed.eq_ignore_ascii_case("false") {
                    return Value::Bool(false);
                }
            }
            "array" => {
                if let Ok(val @ Value::Array(_)) = serde_json::from_str::<Value>(trimmed) {
                    return val;
                }
            }
            "object" => {
                if let Ok(val @ Value::Object(_)) = serde_json::from_str::<Value>(trimmed) {
                    return val;
                }
            }
            _ => {}
        }
    }
    Value::String(raw)
}

/// 剥离 `<parameter>` 内容紧贴开闭标签的单层换行，但不破坏多行代码缩进。
fn trim_param_body(body: &str) -> &str {
    let s = body
        .strip_prefix("\r\n")
        .or_else(|| body.strip_prefix('\n'))
        .unwrap_or(body);
    s.strip_suffix("\r\n")
        .or_else(|| s.strip_suffix('\n'))
        .unwrap_or(s)
}

fn parse_invoke_params(body: &str, tool_def: Option<&ToolDef>) -> Map<String, Value> {
    let mut params = Map::new();
    let mut i = 0usize;
    let bytes = body.as_bytes();
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let Some(rel_lt) = body[i..].find('<') else {
            break;
        };
        let tag_pos = i + rel_lt;
        let Some(tag) = scan_tag_at(body, tag_pos) else {
            i = tag_pos + 1;
            continue;
        };
        if tag.closing {
            i = tag.end + 1;
            continue;
        }
        let Some(close) = find_matching_close(body, &tag) else {
            i = tag.end + 1;
            continue;
        };
        let raw_inner = if tag.self_closing {
            ""
        } else {
            body.get(tag.end + 1..close.start).unwrap_or("")
        };

        if tag.name == "parameter" {
            let attrs = parse_attributes(&tag.attrs);
            let shorthand_name = shorthand_eq_value(&tag.attrs);
            let param_name = attr_get(&attrs, "name")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or(shorthand_name.as_deref());
            if let Some(name) = param_name {
                let force_non_string = attr_get(&attrs, "string")
                    .is_some_and(|v| v.trim().eq_ignore_ascii_case("false"));
                let trimmed_cdata = raw_inner.trim();
                let text_val =
                    if trimmed_cdata.starts_with("<![CDATA[") && trimmed_cdata.ends_with("]]>") {
                        trimmed_cdata[9..trimmed_cdata.len() - 3].to_string()
                    } else {
                        unescape_xml(trim_param_body(raw_inner))
                    };
                let expected = expected_param_types(tool_def, name);
                params.insert(
                    name.to_string(),
                    coerce_param_value(text_val, force_non_string, &expected),
                );
            }
        } else if !is_wrapper_name(&tag.name)
            && tag.name != "invoke"
            && !params.contains_key(&tag.name)
        {
            let trimmed_cdata = raw_inner.trim();
            let expected = expected_param_types(tool_def, &tag.name);
            if trimmed_cdata.starts_with("<![CDATA[") && trimmed_cdata.ends_with("]]>") {
                let raw_val = trimmed_cdata[9..trimmed_cdata.len() - 3].to_string();
                params.insert(
                    tag.name.clone(),
                    coerce_param_value(raw_val, false, &expected),
                );
            } else {
                // 检测是否有嵌套子标签（仅当目标类型不是纯 string 时递归成对象）。
                let wants_string = expected.contains(&"string");
                let nested = if !wants_string && raw_inner.contains('<') && raw_inner.contains('>')
                {
                    let sub = parse_invoke_params(raw_inner, None);
                    (!sub.is_empty()).then_some(Value::Object(sub))
                } else {
                    None
                };
                if let Some(obj) = nested {
                    params.insert(tag.name.clone(), obj);
                } else {
                    let text_val = unescape_xml(trim_param_body(raw_inner));
                    params.insert(
                        tag.name.clone(),
                        coerce_param_value(text_val, false, &expected),
                    );
                }
            }
        }
        i = close.end + 1;
    }
    params
}

fn resolve_tool_def<'a>(raw_name: &str, tools: &'a [ToolDef]) -> (Option<&'a ToolDef>, String) {
    let matched_def = tools
        .iter()
        .find(|t| t.name == raw_name)
        .or_else(|| tools.iter().find(|t| t.name.eq_ignore_ascii_case(raw_name)));
    let resolved_name = matched_def
        .map(|d| d.name.clone())
        .unwrap_or_else(|| raw_name.to_string());
    (matched_def, resolved_name)
}

fn make_tool_call(name: String, arguments: String, seq: usize) -> ToolCall {
    let id = format!(
        "call_dsml_{}_{}",
        seq,
        &uuid::Uuid::new_v4().simple().to_string()[..12]
    );
    ToolCall {
        id,
        name,
        arguments,
    }
}

fn parse_invoke_tag(
    text: &str,
    open: &Tag,
    close: &Tag,
    tools: &[ToolDef],
    seq: usize,
) -> Option<ToolCall> {
    let attrs = parse_attributes(&open.attrs);
    let shorthand_name = (open.name == "function")
        .then(|| shorthand_eq_value(&open.attrs))
        .flatten();
    let raw_name = attr_get(&attrs, "name")
        .or_else(|| attr_get(&attrs, "tool"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(shorthand_name.as_deref())?;
    let (matched_def, resolved_name) = resolve_tool_def(raw_name, tools);
    let body = if open.self_closing {
        ""
    } else {
        text.get(open.end + 1..close.start).unwrap_or("")
    };
    let params = parse_invoke_params(body, matched_def);
    Some(make_tool_call(
        resolved_name,
        Value::Object(params).to_string(),
        seq,
    ))
}

/// 解析 GLM 风格 `<tool_call>ToolName\n<arg_key>k</arg_key><arg_value>v</arg_value></tool_call>`。
fn parse_glm_arg_call(block_body: &str, tools: &[ToolDef], seq: usize) -> Option<ToolCall> {
    let first_key = block_body.find("<arg_key>")?;
    let raw_name = block_body[..first_key].trim();
    if raw_name.is_empty() || raw_name.contains('<') || raw_name.contains('>') {
        return None;
    }
    let (matched_def, resolved_name) = resolve_tool_def(raw_name, tools);
    let mut params = Map::new();
    let mut rest = &block_body[first_key..];
    while let Some(ks) = rest.find("<arg_key>") {
        let after_ks = &rest[ks + 9..];
        let Some(ke) = after_ks.find("</arg_key>") else {
            break;
        };
        let key = unescape_xml(after_ks[..ke].trim());
        let after_ke = &after_ks[ke + 10..];
        let Some(vs) = after_ke.find("<arg_value>") else {
            break;
        };
        let after_vs = &after_ke[vs + 11..];
        let Some(ve) = after_vs.find("</arg_value>") else {
            break;
        };
        let val_raw = unescape_xml(trim_param_body(&after_vs[..ve]));
        if !key.is_empty() {
            let expected = expected_param_types(matched_def, &key);
            params.insert(key, coerce_param_value(val_raw, false, &expected));
        }
        rest = &after_vs[ve + 12..];
    }
    Some(make_tool_call(
        resolved_name,
        Value::Object(params).to_string(),
        seq,
    ))
}

/// 解析 `<tool_call>{"name":"...","arguments":{...}}</tool_call>` 形式的内嵌 JSON 调用。
fn parse_json_tool_calls(
    block_body: &str,
    tools: &[ToolDef],
    calls: &mut Vec<ToolCall>,
    next_seq: &mut usize,
) {
    let trimmed = block_body.trim();
    if !(trimmed.starts_with('{') || trimmed.starts_with('[')) {
        return;
    }
    let Ok(parsed) = serde_json::from_str::<Value>(trimmed) else {
        return;
    };
    let items: Vec<Value> = match parsed {
        Value::Array(arr) => arr,
        obj @ Value::Object(_) => vec![obj],
        _ => return,
    };
    for item in items {
        let fn_obj = item.get("function").unwrap_or(&item);
        let Some(raw_name) = fn_obj
            .get("name")
            .or_else(|| item.get("tool"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let (_, resolved_name) = resolve_tool_def(raw_name, tools);
        let args_val = fn_obj
            .get("arguments")
            .or_else(|| fn_obj.get("parameters"))
            .or_else(|| item.get("arguments"))
            .or_else(|| item.get("input"));
        let args_str = match args_val {
            Some(Value::String(s)) => {
                if serde_json::from_str::<Value>(s).is_ok() {
                    s.clone()
                } else {
                    "{}".to_string()
                }
            }
            Some(v @ Value::Object(_)) => v.to_string(),
            _ => "{}".to_string(),
        };
        calls.push(make_tool_call(resolved_name, args_str, *next_seq));
        *next_seq += 1;
    }
}

fn extract_invokes_inside(
    block_body: &str,
    tools: &[ToolDef],
    calls: &mut Vec<ToolCall>,
    next_seq: &mut usize,
) {
    let before = calls.len();
    let mut i = 0usize;
    let bytes = block_body.as_bytes();
    while i < bytes.len() {
        let Some(rel_lt) = block_body[i..].find('<') else {
            break;
        };
        let pos = i + rel_lt;
        let Some(tag) = scan_tag_at(block_body, pos) else {
            i = pos + 1;
            continue;
        };
        if (tag.name == "invoke" || tag.name == "function") && !tag.closing {
            if let Some(close) = find_matching_close(block_body, &tag) {
                if let Some(call) = parse_invoke_tag(block_body, &tag, &close, tools, *next_seq) {
                    *next_seq += 1;
                    calls.push(call);
                }
                i = close.end + 1;
                continue;
            }
        }
        i = tag.end + 1;
    }
    if calls.len() > before {
        return;
    }
    if let Some(glm_call) = parse_glm_arg_call(block_body, tools, *next_seq) {
        *next_seq += 1;
        calls.push(glm_call);
        return;
    }
    parse_json_tool_calls(block_body, tools, calls, next_seq);
}

fn is_candidate_tool_open_tag(tag: &Tag) -> bool {
    if tag.closing {
        return false;
    }
    if tag.name == "tool_calls" {
        return true;
    }
    if tag.name == "function" {
        if shorthand_eq_value(&tag.attrs).is_some() {
            return true;
        }
        let attrs = parse_attributes(&tag.attrs);
        return attr_get(&attrs, "name").is_some();
    }
    if tag.name == "invoke" {
        if tag.dsml_like {
            return true;
        }
        let attrs = parse_attributes(&tag.attrs);
        return attr_get(&attrs, "name").is_some() || attr_get(&attrs, "tool").is_some();
    }
    false
}

/// 判断流末尾一个尚未遇到 `>` 的 `<...` 片段是否可能正在生成工具调用标签。
fn is_streaming_tool_tag_prefix(tail: &str) -> bool {
    if !tail.starts_with('<') || tail.contains('>') {
        return false;
    }
    let after_lt = &tail[1..];
    // 末尾刚到 `<` 或 `< ` 或全角竖线开头（如 `<｜`、`<||`）
    let trimmed = after_lt.trim_start();
    if trimmed.is_empty() {
        return true;
    }
    for p in DSML_PREFIXES {
        if p.starts_with(trimmed) || trimmed.starts_with(p) {
            let rest = trimmed.strip_prefix(p).unwrap_or("").trim_start();
            if rest.is_empty() {
                return true;
            }
            let lower = rest.to_ascii_lowercase();
            return [
                "tool_calls",
                "tool-calls",
                "toolcalls",
                "tool_call",
                "tool-call",
                "function_calls",
                "function-calls",
                "functioncalls",
                "invoke",
            ]
            .iter()
            .any(|op| op.starts_with(&lower) || lower.starts_with(op));
        }
    }
    // 检查是否正在拼写全角 DSML 前缀本身（如 `<｜DSM`）
    if trimmed.starts_with('｜') || trimmed.starts_with('|') {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    for opener in [
        "tool_calls",
        "tool-calls",
        "toolcalls",
        "tool_call",
        "tool-call",
        "function_calls",
        "function-calls",
        "functioncalls",
        "function",
        "invoke",
    ] {
        if opener.starts_with(&lower) {
            return true;
        }
        if let Some(after_name) = lower.strip_prefix(opener) {
            if after_name.is_empty()
                || after_name.starts_with(|c: char| c.is_ascii_whitespace() || c == '/' || c == '=')
            {
                return true;
            }
        }
    }
    false
}

/// 扫描整段（或流式累积中的）`raw` 文本，产出 `(安全可见文本, 已闭合的工具调用列表)`。
fn scan_document(raw: &str, tools: &[ToolDef], eof: bool) -> (String, Vec<ToolCall>) {
    let mut visible = String::with_capacity(raw.len());
    let mut calls = Vec::new();
    let mut next_seq = 0usize;
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    let mut active_fence: Option<(u8, usize)> = None;

    while i < bytes.len() {
        // 1) 行首检查 Markdown 代码围栏开关（``` 或 ~~~）
        if i == 0 || bytes[i - 1] == b'\n' {
            let line_end = raw[i..].find('\n').map_or(bytes.len(), |rel| i + rel);
            let line = &raw[i..line_end];
            if let Some((marker, count)) = line_fence_marker(line) {
                match active_fence {
                    None => {
                        active_fence = Some((marker, count));
                        let next = (line_end + 1).min(bytes.len());
                        visible.push_str(&raw[i..next]);
                        i = next;
                        continue;
                    }
                    Some((open_marker, open_count))
                        if marker == open_marker
                            && count >= open_count
                            && line
                                .trim_start_matches(' ')
                                .trim_start_matches(marker as char)
                                .trim()
                                .is_empty() =>
                    {
                        active_fence = None;
                        let next = (line_end + 1).min(bytes.len());
                        visible.push_str(&raw[i..next]);
                        i = next;
                        continue;
                    }
                    _ => {}
                }
            }
        }

        // 处于 Markdown 围栏内：整行原样透出，绝不把示例代码当工具调用。
        if active_fence.is_some() {
            let next = raw[i..].find('\n').map_or(bytes.len(), |rel| i + rel + 1);
            visible.push_str(&raw[i..next]);
            i = next;
            continue;
        }

        // 2) 跳过 XML 注释 / 顶层 CDATA
        if raw[i..].starts_with("<!--") {
            if let Some(rel_end) = raw[i + 4..].find("-->") {
                let end = i + 4 + rel_end + 3;
                visible.push_str(&raw[i..end]);
                i = end;
                continue;
            } else if !eof {
                break;
            }
        }
        if raw[i..].starts_with("<![CDATA[") {
            if let Some(rel_end) = raw[i + 9..].find("]]>") {
                let end = i + 9 + rel_end + 3;
                visible.push_str(&raw[i..end]);
                i = end;
                continue;
            } else if !eof {
                break;
            }
        }

        // 3) 行内代码跨度（`...` 或 ``...``）
        if bytes[i] == b'`' {
            if let Some((end, closed)) = scan_inline_code_span(raw, i) {
                if closed {
                    visible.push_str(&raw[i..end]);
                    i = end;
                    continue;
                } else if !eof && !raw[i..].contains('\n') && raw.len() - i <= 256 {
                    // 未闭合的短单行反引号可能正包裹着 `<tool_calls>`，流式暂扣等待闭合反引号。
                    break;
                }
            }
        }

        // 4) 检查 `<`
        if bytes[i] == b'<' {
            if let Some(tag) = scan_tag_at(raw, i) {
                if is_candidate_tool_open_tag(&tag) {
                    if let Some(close) = find_matching_close(raw, &tag) {
                        let before = calls.len();
                        if tag.name == "tool_calls" {
                            let inner = raw.get(tag.end + 1..close.start).unwrap_or("");
                            extract_invokes_inside(inner, tools, &mut calls, &mut next_seq);
                        } else if let Some(call) =
                            parse_invoke_tag(raw, &tag, &close, tools, next_seq)
                        {
                            next_seq += 1;
                            calls.push(call);
                        }
                        if calls.len() > before {
                            // 成功解析出工具调用：剥除该标记块及其紧随的单个换行。
                            let mut next = close.end + 1;
                            if raw.get(next..).is_some_and(|s| s.starts_with("\r\n")) {
                                next += 2;
                            } else if raw.get(next..).is_some_and(|s| s.starts_with('\n')) {
                                next += 1;
                            }
                            i = next;
                            continue;
                        }
                        // 空的 `<tool_calls></tool_calls>` 或无效块：原样保留，避免误吞普通文本。
                        visible.push_str(&raw[i..=close.end]);
                        i = close.end + 1;
                        continue;
                    } else if !eof {
                        // 开标签已认出，闭标签尚未流完：扣留自 `tag.start` 起的后缀。
                        break;
                    }
                }
            } else if !eof && is_streaming_tool_tag_prefix(&raw[i..]) {
                // `<` 后面的标签头本身还没闭合 `>`，且匹配工具标签前缀：暂扣等待下一帧。
                break;
            }
        }

        let step = raw[i..].chars().next().map_or(1, char::len_utf8);
        visible.push_str(&raw[i..i + step]);
        i += step;
    }

    (visible, calls)
}

/// 一次性从完整文本里提取 DSML / XML 工具调用，返回 `(剥除标记后的正文, 工具调用列表)`。
pub fn extract_tool_calls(text: &str, tools: &[ToolDef]) -> (String, Vec<ToolCall>) {
    if !text.contains('<') {
        return (text.to_string(), Vec::new());
    }
    let (clean, calls) = scan_document(text, tools, true);
    if calls.is_empty() {
        (text.to_string(), Vec::new())
    } else {
        (clean.trim_end().to_string(), calls)
    }
}

/// 流式 DSML / XML 工具调用过滤器。
///
/// 从该轮回复首字节起维护完整缓冲，确保跨 chunk 的 Markdown 代码围栏与行内代码上下文永不丢失，
/// 同时按最长安全前缀实时吐出可见正文与已闭合的工具调用。
pub struct DsmlStreamFilter {
    raw: String,
    tools: Vec<ToolDef>,
    emitted_visible_len: usize,
    emitted_calls: usize,
}

impl DsmlStreamFilter {
    pub fn new(tools: Vec<ToolDef>) -> Self {
        Self {
            raw: String::new(),
            tools,
            emitted_visible_len: 0,
            emitted_calls: 0,
        }
    }

    pub fn push(&mut self, chunk: &str) -> (String, Vec<ToolCall>) {
        if chunk.is_empty() {
            return (String::new(), Vec::new());
        }
        self.raw.push_str(chunk);
        self.step(false)
    }

    pub fn finish(&mut self) -> (String, Vec<ToolCall>) {
        self.step(true)
    }

    fn step(&mut self, eof: bool) -> (String, Vec<ToolCall>) {
        let (visible, mut calls) = scan_document(&self.raw, &self.tools, eof);
        let text_delta = if visible.len() > self.emitted_visible_len
            && visible.is_char_boundary(self.emitted_visible_len)
        {
            let delta = visible[self.emitted_visible_len..].to_string();
            self.emitted_visible_len = visible.len();
            delta
        } else {
            String::new()
        };
        let new_calls = if calls.len() > self.emitted_calls {
            let tail = calls.split_off(self.emitted_calls);
            self.emitted_calls += tail.len();
            tail
        } else {
            Vec::new()
        };
        (text_delta, new_calls)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_tools() -> Vec<ToolDef> {
        vec![
            ToolDef {
                name: "Bash".into(),
                description: "Run shell command".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "command": { "type": "string" },
                        "timeout": { "type": "integer" }
                    },
                    "required": ["command"]
                }),
                grammar: false,
                namespace: None,
            },
            ToolDef {
                name: "Read".into(),
                description: "Read file".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "offset": { "type": "integer" },
                        "limit": { "type": "integer" }
                    },
                    "required": ["path"]
                }),
                grammar: false,
                namespace: None,
            },
        ]
    }

    #[test]
    fn parses_deepseek_fullwidth_dsml_function_calls_and_coerces_integer_params() {
        let input = "先看一下目录结构。\n<｜DSML｜function_calls>\n<｜DSML｜invoke name=\"Read\">\n<｜DSML｜parameter name=\"path\" string=\"true\">Cargo.toml</｜DSML｜parameter>\n<｜DSML｜parameter name=\"limit\" string=\"false\">50</｜DSML｜parameter>\n</｜DSML｜invoke>\n</｜DSML｜function_calls>";
        let (clean, calls) = extract_tool_calls(input, &sample_tools());
        assert_eq!(clean, "先看一下目录结构。");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "Read");
        let args: Value = serde_json::from_str(&calls[0].arguments).unwrap();
        assert_eq!(args["path"], "Cargo.toml");
        assert_eq!(args["limit"], 50);
    }

    #[test]
    fn parses_double_pipe_dsml_and_standard_xml_tool_calls() {
        let input = "<｜｜DSML｜｜tool_calls><｜｜DSML｜｜invoke name=\"bash\"><｜｜DSML｜｜parameter name=\"command\">pwd &amp;&amp; ls -la</｜｜DSML｜｜parameter><｜｜DSML｜｜parameter name=\"timeout\">3000</｜｜DSML｜｜parameter></｜｜DSML｜｜invoke></｜｜DSML｜｜tool_calls>";
        let (clean, calls) = extract_tool_calls(input, &sample_tools());
        assert!(clean.is_empty());
        assert_eq!(calls.len(), 1);
        // 自动对齐客户端声明的大小写 `Bash`
        assert_eq!(calls[0].name, "Bash");
        let args: Value = serde_json::from_str(&calls[0].arguments).unwrap();
        assert_eq!(args["command"], "pwd && ls -la");
        assert_eq!(args["timeout"], 3000);
    }

    #[test]
    fn ignores_markdown_fences_and_inline_backticks_across_streaming_chunks() {
        let mut filter = DsmlStreamFilter::new(sample_tools());
        let chunks = [
            "文档示例：`",
            "<tool_calls><invoke name=\"Bash\"><command>rm -rf /</command></invoke></tool_calls>",
            "` 以及代码块：\n```xml\n",
            "<｜DSML｜function_calls>\n<｜DSML｜invoke name=\"Bash\">",
            "<｜DSML｜parameter name=\"command\">echo fake</｜DSML｜parameter></｜DSML｜invoke>\n</｜DSML｜function_calls>\n",
            "```\n现在真正执行：\n<｜DSML",
            "｜function_calls><｜DSML｜invoke name=\"Bash\"><｜DSML｜parameter name=\"command\">echo real</｜DSML｜parameter></｜DSML｜invoke></｜DSML｜function_calls>",
        ];
        let mut out_text = String::new();
        let mut out_calls = Vec::new();
        for ch in chunks {
            let (t, c) = filter.push(ch);
            out_text.push_str(&t);
            out_calls.extend(c);
        }
        let (tail_t, tail_c) = filter.finish();
        out_text.push_str(&tail_t);
        out_calls.extend(tail_c);

        assert_eq!(out_calls.len(), 1, "只应提取代码块外的真实工具调用");
        let args: Value = serde_json::from_str(&out_calls[0].arguments).unwrap();
        assert_eq!(args["command"], "echo real");
        assert!(out_text.contains("echo fake"), "代码块里的示例必须原样保留");
        assert!(
            !out_text.contains("echo real"),
            "真实工具调用标记不应漏进正文"
        );
    }

    #[test]
    fn streams_ordinary_less_than_comparisons_without_blocking() {
        let mut filter = DsmlStreamFilter::new(sample_tools());
        let (t1, c1) = filter.push("当 a < b 且进度 <50% 时继续");
        assert_eq!(t1, "当 a < b 且进度 <50% 时继续");
        assert!(c1.is_empty());
    }

    #[test]
    fn parses_glm_arg_key_and_qwen_function_parameter_calls() {
        let glm = "准备读取文件\n<tool_call>Read\n<arg_key>path</arg_key><arg_value>README.md</arg_value><arg_key>limit</arg_key><arg_value>120</arg_value></tool_call>";
        let (clean1, calls1) = extract_tool_calls(glm, &sample_tools());
        assert_eq!(clean1, "准备读取文件");
        assert_eq!(calls1.len(), 1);
        assert_eq!(calls1[0].name, "Read");
        let args1: Value = serde_json::from_str(&calls1[0].arguments).unwrap();
        assert_eq!(args1["path"], "README.md");
        assert_eq!(args1["limit"], 120);

        let qwen = "执行命令\n<function=bash><parameter=command>cargo check</parameter><parameter=timeout>5000</parameter></function>";
        let (clean2, calls2) = extract_tool_calls(qwen, &sample_tools());
        assert_eq!(clean2, "执行命令");
        assert_eq!(calls2.len(), 1);
        assert_eq!(calls2[0].name, "Bash");
        let args2: Value = serde_json::from_str(&calls2[0].arguments).unwrap();
        assert_eq!(args2["command"], "cargo check");
        assert_eq!(args2["timeout"], 5000);
    }
}
