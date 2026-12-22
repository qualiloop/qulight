//! Conversion of message content from every dialect into [`Message`] and [`Part`].
//!
//! One converter handles all JSON shapes: OTel GenAI parts (`{type, content}`), OpenAI chat
//! and Responses items, Anthropic content blocks, Vercel AI SDK messages, Gemini / ADK
//! `contents`, Bedrock Converse / Strands blocks, LangChain messages (plain and serialised
//! `lc` form) and OpenInference message trees (after unflattening). Unknown parts are kept
//! whole as [`Part::Other`], never dropped.

use serde_json::{Map, Value as Json};

use crate::model::{Message, Part, Role, ToolDefinition};
use crate::value::decode_json_text;

/// Nesting limit for recursive content, so hostile input cannot overflow the stack.
const MAX_DEPTH: usize = 32;

fn s<'a>(o: &'a Map<String, Json>, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|k| o.get(*k).and_then(Json::as_str))
}

fn owned(o: &Map<String, Json>, keys: &[&str]) -> Option<String> {
    s(o, keys).map(str::to_owned)
}

fn v<'a>(o: &'a Map<String, Json>, keys: &[&str]) -> Option<&'a Json> {
    keys.iter().find_map(|k| o.get(*k).filter(|x| !x.is_null()))
}

/// Tool arguments: a JSON string holding an object or array is decoded, anything else is
/// kept as is.
#[must_use]
pub fn args_value(a: &Json) -> Json {
    match a {
        Json::String(t) => decode_json_text(t).unwrap_or_else(|| a.clone()),
        other => other.clone(),
    }
}

/// Text of a value that is either a string or a list of text parts.
#[must_use]
pub fn text_of(v: &Json) -> Option<String> {
    match v {
        Json::String(t) => Some(t.clone()),
        Json::Array(_) | Json::Object(_) => {
            let parts = parts_from_content(v);
            let texts: Vec<&str> = parts
                .iter()
                .filter_map(|p| match p {
                    Part::Text(t) => Some(t.as_str()),
                    _ => None,
                })
                .collect();
            (!texts.is_empty()).then(|| texts.join("\n"))
        }
        Json::Number(n) => Some(n.to_string()),
        Json::Bool(b) => Some(b.to_string()),
        Json::Null => None,
    }
}

/// Converts message content (a string, a list of parts or a single part) into parts.
#[must_use]
pub fn parts_from_content(v: &Json) -> Vec<Part> {
    let mut out = Vec::new();
    collect_parts(v, &mut out, 0);
    out
}

fn collect_parts(v: &Json, out: &mut Vec<Part>, depth: usize) {
    if depth > MAX_DEPTH {
        out.push(Part::Other {
            kind: "too_deep".into(),
            value: Json::Null,
        });
        return;
    }
    match v {
        Json::Null => {}
        Json::String(t) => {
            // Some producers JSON-encode a multi-part list into the content string.
            if let Some(Json::Array(items)) = decode_json_text(t)
                && !items.is_empty()
                && items.iter().all(looks_like_part)
            {
                for it in &items {
                    collect_parts(it, out, depth + 1);
                }
                return;
            }
            out.push(Part::Text(t.clone()));
        }
        Json::Array(items) => {
            for it in items {
                collect_parts(it, out, depth + 1);
            }
        }
        Json::Object(o) => {
            if !o.contains_key("type")
                && let Some(parts) = o.get("parts")
            {
                collect_parts(parts, out, depth + 1);
            } else {
                out.push(part_from_object(o, depth));
            }
        }
        Json::Number(n) => out.push(Part::Text(n.to_string())),
        Json::Bool(b) => out.push(Part::Text(b.to_string())),
    }
}

fn looks_like_part(v: &Json) -> bool {
    v.as_object().is_some_and(|o| {
        o.contains_key("type")
            || o.contains_key("text")
            || o.contains_key("toolUse")
            || o.contains_key("toolResult")
            || o.contains_key("functionCall")
            || o.contains_key("functionResponse")
    })
}

fn tool_call_part(o: &Map<String, Json>) -> Part {
    let func = o.get("function").and_then(Json::as_object);
    let name = owned(o, &["name", "toolName", "tool_name"])
        .or_else(|| func.and_then(|f| owned(f, &["name"])))
        .unwrap_or_default();
    let arguments = v(o, &["arguments", "input", "args", "parameters"])
        .or_else(|| func.and_then(|f| v(f, &["arguments"])))
        .map_or(Json::Null, args_value);
    Part::ToolCall {
        id: owned(
            o,
            &["id", "call_id", "toolCallId", "toolUseId", "tool_call_id"],
        ),
        name,
        arguments,
    }
}

fn tool_result_part(o: &Map<String, Json>) -> Part {
    let response =
        v(o, &["response", "content", "output", "result"]).map_or(Json::Null, args_value);
    let is_error = o
        .get("is_error")
        .or_else(|| o.get("isError"))
        .and_then(Json::as_bool)
        .unwrap_or(false)
        || s(o, &["status"]) == Some("error");
    Part::ToolResult {
        id: owned(
            o,
            &[
                "id",
                "tool_use_id",
                "toolCallId",
                "call_id",
                "toolUseId",
                "tool_call_id",
            ],
        ),
        response,
        is_error,
    }
}

fn media(o: &Map<String, Json>, default_modality: Option<&str>) -> Part {
    let modality = owned(o, &["modality"]).or_else(|| default_modality.map(str::to_owned));
    let mime_type = owned(o, &["mime_type", "mimeType", "media_type", "mediaType"]);
    // Anthropic: {"source": {"type": "base64"|"url", ...}}
    if let Some(src) = o.get("source").and_then(Json::as_object) {
        let mime = owned(src, &["media_type", "mediaType"]).or(mime_type);
        if let Some(url) = owned(src, &["url"]) {
            return Part::Uri {
                modality,
                mime_type: mime,
                uri: url,
            };
        }
        if let Some(fid) = owned(src, &["file_id"]) {
            return Part::File {
                modality,
                mime_type: mime,
                file_id: fid,
            };
        }
        return Part::Blob {
            modality,
            mime_type: mime,
            content: src
                .get("data")
                .or_else(|| src.get("bytes"))
                .cloned()
                .unwrap_or(Json::Null),
        };
    }
    if let Some(fid) = owned(o, &["file_id"]).or_else(|| {
        o.get("file")
            .and_then(Json::as_object)
            .and_then(|f| owned(f, &["file_id"]))
    }) {
        return Part::File {
            modality,
            mime_type,
            file_id: fid,
        };
    }
    let uri = owned(o, &["uri", "url", "image_url", "fileUri", "file_uri"]).or_else(|| {
        o.get("image_url")
            .and_then(Json::as_object)
            .and_then(|u| owned(u, &["url"]))
    });
    // Vercel puts either a URL or base64 data in `image` / `data`.
    let data = v(o, &["content", "data", "image", "audio", "bytes"]);
    match (uri, data) {
        (Some(uri), _) => Part::Uri {
            modality,
            mime_type,
            uri,
        },
        (None, Some(Json::String(d))) if d.starts_with("http://") || d.starts_with("https://") => {
            Part::Uri {
                modality,
                mime_type,
                uri: d.clone(),
            }
        }
        (None, data) => Part::Blob {
            modality,
            mime_type,
            content: data.cloned().unwrap_or(Json::Null),
        },
    }
}

fn part_from_object(o: &Map<String, Json>, depth: usize) -> Part {
    if let Some(kind) = s(o, &["type"]) {
        return match kind {
            "text" | "input_text" | "output_text" | "transcription" => {
                Part::Text(owned(o, &["content", "text"]).unwrap_or_default())
            }
            "refusal" => Part::Text(owned(o, &["refusal", "content", "text"]).unwrap_or_default()),
            "reasoning" | "thinking" => {
                let text = owned(o, &["content", "text", "thinking"])
                    .or_else(|| o.get("summary").and_then(text_of));
                Part::Reasoning(text.unwrap_or_default())
            }
            "tool_call" | "tool_use" | "tool-call" | "function_call" | "functionCall" => {
                tool_call_part(o)
            }
            "tool_call_response"
            | "tool_result"
            | "tool-result"
            | "function_call_output"
            | "functionResponse" => tool_result_part(o),
            "blob" | "uri" | "file" => media(o, None),
            "image" | "image_url" | "input_image" => media(o, Some("image")),
            "input_audio" | "audio" => media(o, Some("audio")),
            "document" | "input_file" => media(o, Some("document")),
            "video" => media(o, Some("video")),
            other => Part::Other {
                kind: other.to_owned(),
                value: Json::Object(o.clone()),
            },
        };
    }
    // Untyped blocks: Gemini, Bedrock Converse / Strands.
    if let Some(t) = o.get("text").and_then(Json::as_str) {
        if o.get("thought").and_then(Json::as_bool) == Some(true) {
            return Part::Reasoning(t.to_owned());
        }
        return Part::Text(t.to_owned());
    }
    if let Some(fc) = v(o, &["functionCall", "function_call"]).and_then(Json::as_object) {
        return tool_call_part(fc);
    }
    if let Some(fr) = v(o, &["functionResponse", "function_response"]).and_then(Json::as_object) {
        return tool_result_part(fr);
    }
    if let Some(d) = v(o, &["inlineData", "inline_data"]).and_then(Json::as_object) {
        return media(d, None);
    }
    if let Some(d) = v(o, &["fileData", "file_data"]).and_then(Json::as_object) {
        return media(d, None);
    }
    if let Some(tu) = o.get("toolUse").and_then(Json::as_object) {
        return tool_call_part(tu);
    }
    if let Some(tr) = o.get("toolResult").and_then(Json::as_object) {
        return tool_result_part(tr);
    }
    if let Some(rc) = o.get("reasoningContent").and_then(Json::as_object) {
        let text = rc
            .get("reasoningText")
            .and_then(Json::as_object)
            .and_then(|r| owned(r, &["text"]));
        return Part::Reasoning(text.unwrap_or_default());
    }
    if let Some(img) = o.get("image").and_then(Json::as_object) {
        return media(img, Some("image"));
    }
    if let Some(doc) = o.get("document").and_then(Json::as_object) {
        return media(doc, Some("document"));
    }
    if let Some(c) = o.get("content")
        && depth < MAX_DEPTH
        && let Some(t) = text_of(c)
    {
        return Part::Text(t);
    }
    Part::Other {
        kind: "object".into(),
        value: Json::Object(o.clone()),
    }
}

fn role_of(o: &Map<String, Json>) -> Option<Role> {
    if let Some(r) = s(o, &["role", "author"]) {
        return Some(Role::parse(r));
    }
    // LangChain uses `type` for the role; OpenAI Responses uses `type: message`.
    match s(o, &["type"]) {
        Some(
            t @ ("human" | "ai" | "system" | "tool" | "user" | "assistant" | "function"
            | "developer"),
        ) => Some(Role::parse(t)),
        _ => None,
    }
}

/// Converts one message object (any dialect) into a [`Message`]. A bare string becomes a
/// text message with `default_role`.
#[must_use]
pub fn message_from_json(v: &Json, default_role: &Role) -> Option<Message> {
    message_inner(v, default_role, 0)
}

fn message_inner(val: &Json, default_role: &Role, depth: usize) -> Option<Message> {
    if depth > MAX_DEPTH {
        return None;
    }
    let o = match val {
        Json::String(t) => return Some(Message::text(default_role.clone(), t.clone())),
        Json::Object(o) => o,
        _ => return None,
    };
    // LangChain serialised form: {"lc":1,"type":"constructor","id":[...,"HumanMessage"],"kwargs":{...}}
    if let (Some(kwargs), Some(ids)) = (
        o.get("kwargs").filter(|k| k.is_object()),
        o.get("id").and_then(Json::as_array),
    ) {
        let class = ids.last().and_then(Json::as_str).unwrap_or_default();
        let role = Role::parse(class.trim_end_matches("Chunk"));
        let mut m = message_inner(kwargs, &role, depth + 1)?;
        if !matches!(role, Role::Other(_)) {
            m.role = role;
        }
        return Some(m);
    }
    let typ = s(o, &["type"]);
    let role = role_of(o);
    // OpenAI Responses items that are not messages.
    if role.is_none()
        && let Some(t) = typ
        && t != "message"
    {
        let part = part_from_object(o, depth);
        let role = match &part {
            Part::ToolResult { .. } => Role::Tool,
            Part::Text(_) => default_role.clone(),
            _ => Role::Assistant,
        };
        return Some(Message {
            role,
            parts: vec![part],
            name: None,
            finish_reason: None,
        });
    }
    let mut parts = Vec::new();
    if let Some(p) = o.get("parts") {
        collect_parts(p, &mut parts, depth + 1);
    } else if let Some(c) = o.get("content") {
        collect_parts(c, &mut parts, depth + 1);
    } else if let Some(t) = o.get("text").and_then(Json::as_str) {
        parts.push(Part::Text(t.to_owned()));
    } else if let Some(c) = o.get("contents") {
        collect_parts(c, &mut parts, depth + 1);
    }
    for key in ["tool_calls", "toolCalls"] {
        if let Some(Json::Array(calls)) = o.get(key) {
            for c in calls {
                if let Some(co) = c.as_object() {
                    parts.push(tool_call_part(co));
                }
            }
        }
    }
    if let Some(fc) = o.get("function_call").and_then(Json::as_object) {
        parts.push(tool_call_part(fc));
    }
    let role = role.unwrap_or_else(|| default_role.clone());
    // A tool message that carries the call itself (Strands puts a tool span's call there) is
    // kept as it is; only a tool message without any call or result becomes a result.
    if role == Role::Tool
        && !parts
            .iter()
            .any(|p| matches!(p, Part::ToolResult { .. } | Part::ToolCall { .. }))
    {
        let id = owned(o, &["tool_call_id", "tool_use_id", "toolCallId", "id"]);
        let response = match parts.as_slice() {
            [Part::Text(t)] => args_value(&Json::String(t.clone())),
            [] => Json::Null,
            _ => o.get("content").cloned().unwrap_or(Json::Null),
        };
        parts = vec![Part::ToolResult {
            id,
            response,
            is_error: false,
        }];
    }
    if parts.is_empty() && !o.contains_key("role") && !o.contains_key("content") {
        return None;
    }
    Some(Message {
        role,
        parts,
        name: owned(o, &["name"]),
        finish_reason: owned(o, &["finish_reason", "finishReason", "stop_reason"]),
    })
}

/// Converts a list of messages, or a request or response object that holds messages, into
/// messages. Handles `{messages, system}`, `{contents, config.system_instruction}`,
/// `{input, instructions}`, `{prompt}`, `{choices}`, `{candidates}`, `{generations}`,
/// `{output}`, Anthropic responses and single messages.
#[must_use]
pub fn messages_from_json(v: &Json, default_role: &Role) -> Vec<Message> {
    let mut out = Vec::new();
    collect_messages(v, default_role, &mut out, 0);
    out
}

fn system_message(v: &Json) -> Option<Message> {
    let parts = parts_from_content(v);
    (!parts.is_empty()).then_some(Message {
        role: Role::System,
        parts,
        name: None,
        finish_reason: None,
    })
}

#[allow(
    clippy::too_many_lines,
    reason = "one flat dispatch over request and response shapes"
)]
fn collect_messages(v: &Json, default_role: &Role, out: &mut Vec<Message>, depth: usize) {
    if depth > MAX_DEPTH {
        return;
    }
    match v {
        Json::Array(items) => {
            for it in items {
                if it.is_array() {
                    collect_messages(it, default_role, out, depth + 1);
                } else if let Some(m) = message_inner(it, default_role, depth + 1) {
                    out.push(m);
                }
            }
        }
        Json::Object(o) => {
            // System prompt next to the messages (Anthropic, Vercel `ai.prompt`, Gemini).
            if let Some(sys) = v_sys(o) {
                out.extend(system_message(sys));
            }
            if let Some(m) = o.get("messages") {
                collect_messages(m, default_role, out, depth + 1);
                return;
            }
            if let Some(c) = o.get("contents") {
                collect_messages(c, default_role, out, depth + 1);
                return;
            }
            if let Some(gens) = o.get("generations") {
                // LangChain LLMResult: [[{text, message}]]
                let flat: Vec<&Json> = match gens {
                    Json::Array(a) => a
                        .iter()
                        .flat_map(|g| match g {
                            Json::Array(inner) => inner.iter().collect::<Vec<_>>(),
                            other => vec![other],
                        })
                        .collect(),
                    _ => Vec::new(),
                };
                for g in flat {
                    let m = g
                        .get("message")
                        .and_then(|m| message_inner(m, &Role::Assistant, depth + 1))
                        .or_else(|| {
                            g.get("text")
                                .and_then(Json::as_str)
                                .map(|t| Message::text(Role::Assistant, t))
                        });
                    out.extend(m);
                }
                return;
            }
            if let Some(Json::Array(choices)) = o.get("choices") {
                for c in choices {
                    let Some(co) = c.as_object() else { continue };
                    let mut m = co
                        .get("message")
                        .or_else(|| co.get("delta"))
                        .and_then(|m| message_inner(m, &Role::Assistant, depth + 1))
                        .or_else(|| s(co, &["text"]).map(|t| Message::text(Role::Assistant, t)));
                    if let Some(m) = m.as_mut()
                        && m.finish_reason.is_none()
                    {
                        m.finish_reason = owned(co, &["finish_reason"]);
                    }
                    out.extend(m);
                }
                return;
            }
            if let Some(Json::Array(cands)) = o.get("candidates") {
                for c in cands {
                    let Some(co) = c.as_object() else { continue };
                    let mut m = co
                        .get("content")
                        .and_then(|m| message_inner(m, &Role::Assistant, depth + 1));
                    if let Some(m) = m.as_mut() {
                        if m.role == Role::Other("model".into()) {
                            m.role = Role::Assistant;
                        }
                        m.finish_reason = m
                            .finish_reason
                            .take()
                            .or_else(|| owned(co, &["finishReason", "finish_reason"]));
                    }
                    out.extend(m);
                }
                return;
            }
            if let Some(m) = o.get("message").filter(|m| m.is_object()) {
                collect_messages(m, &Role::Assistant, out, depth + 1);
                return;
            }
            if let Some(Json::Array(items)) = o.get("output") {
                collect_messages(
                    &Json::Array(items.clone()),
                    &Role::Assistant,
                    out,
                    depth + 1,
                );
                return;
            }
            if let Some(inp) = o.get("input").filter(|_| !o.contains_key("role")) {
                collect_messages(inp, &Role::User, out, depth + 1);
                return;
            }
            if let Some(p) = o.get("prompt").filter(|_| !o.contains_key("role")) {
                collect_messages(p, &Role::User, out, depth + 1);
                return;
            }
            if let Some(m) = message_inner(v, default_role, depth + 1) {
                out.push(m);
            }
        }
        Json::String(t) => {
            if let Some(decoded) = decode_json_text(t) {
                collect_messages(&decoded, default_role, out, depth + 1);
            } else {
                out.push(Message::text(default_role.clone(), t.clone()));
            }
        }
        _ => {}
    }
}

fn v_sys(o: &Map<String, Json>) -> Option<&Json> {
    if let Some(sys) = v(
        o,
        &[
            "system",
            "instructions",
            "system_instruction",
            "systemInstruction",
        ],
    ) {
        return Some(sys);
    }
    o.get("config")
        .and_then(Json::as_object)
        .and_then(|c| v(c, &["system_instruction", "systemInstruction"]))
}

/// Converts tool definitions (a list, or an object holding `tools` / `functions` /
/// `functionDeclarations`) into [`ToolDefinition`]s. Entries may be JSON strings.
#[must_use]
pub fn tool_definitions_from_json(v: &Json) -> Vec<ToolDefinition> {
    let mut out = Vec::new();
    collect_tools(v, &mut out, 0);
    out
}

fn collect_tools(v: &Json, out: &mut Vec<ToolDefinition>, depth: usize) {
    if depth > 4 {
        return;
    }
    match v {
        Json::Array(items) => {
            for it in items {
                collect_tools(it, out, depth + 1);
            }
        }
        Json::String(t) => match decode_json_text(t) {
            Some(decoded) => collect_tools(&decoded, out, depth + 1),
            None if !t.trim().is_empty() => out.push(ToolDefinition {
                name: t.clone(),
                description: None,
                parameters: None,
                kind: None,
            }),
            None => {}
        },
        Json::Object(o) => {
            for key in [
                "tools",
                "functions",
                "functionDeclarations",
                "function_declarations",
            ] {
                if let Some(inner) = o.get(key) {
                    collect_tools(inner, out, depth + 1);
                    return;
                }
            }
            let func = o.get("function").and_then(Json::as_object).unwrap_or(o);
            let Some(name) = owned(func, &["name"]) else {
                return;
            };
            let parameters = v_param(func).map(args_value);
            out.push(ToolDefinition {
                name,
                description: owned(func, &["description"]),
                parameters,
                kind: owned(o, &["type"]),
            });
        }
        _ => {}
    }
}

fn v_param(o: &Map<String, Json>) -> Option<&Json> {
    v(
        o,
        &[
            "parameters",
            "input_schema",
            "inputSchema",
            "json_schema",
            "schema",
            "parametersJsonSchema",
        ],
    )
}

/// Rewrites one OpenInference message tree (from unflattened `llm.*_messages.{i}` keys) into
/// the generic shape: `{message: {role, content, contents: [{message_content: {...}}],
/// tool_calls: [{tool_call: {id, function: {name, arguments}}}]}}`.
#[must_use]
pub fn openinference_message(v: &Json) -> Json {
    let msg = v.get("message").unwrap_or(v);
    let Some(o) = msg.as_object() else {
        return msg.clone();
    };
    let mut out = Map::new();
    for key in ["role", "name", "tool_call_id"] {
        if let Some(x) = o.get(key) {
            out.insert(key.to_owned(), x.clone());
        }
    }
    let mut content: Vec<Json> = Vec::new();
    if let Some(c) = o.get("content") {
        content.push(c.clone());
    }
    if let Some(Json::Array(items)) = o.get("contents") {
        for it in items {
            let mc = it.get("message_content").unwrap_or(it);
            let typ = mc.get("type").and_then(Json::as_str).unwrap_or("text");
            let part = match typ {
                "image" => serde_json::json!({
                    "type": "image",
                    "url": mc.pointer("/image/image/url").or_else(|| mc.pointer("/image/url")).cloned().unwrap_or(Json::Null)
                }),
                "audio" => serde_json::json!({
                    "type": "uri", "modality": "audio",
                    "uri": mc.pointer("/audio/audio/url").cloned().unwrap_or(Json::Null)
                }),
                "reasoning" => {
                    serde_json::json!({"type": "reasoning", "content": mc.get("text").cloned().unwrap_or(Json::Null)})
                }
                "tool_use" => {
                    serde_json::json!({"type": "tool_call", "id": mc.get("id").cloned().unwrap_or(Json::Null), "name": mc.get("name").cloned().unwrap_or(Json::Null), "arguments": mc.get("input").cloned().unwrap_or(Json::Null)})
                }
                _ => {
                    serde_json::json!({"type": "text", "content": mc.get("text").cloned().unwrap_or(Json::Null)})
                }
            };
            content.push(part);
        }
    }
    if content.len() == 1 {
        out.insert("content".into(), content.remove(0));
    } else if !content.is_empty() {
        out.insert("content".into(), Json::Array(content));
    }
    if let Some(Json::Array(calls)) = o.get("tool_calls") {
        let calls: Vec<Json> = calls
            .iter()
            .map(|c| c.get("tool_call").unwrap_or(c).clone())
            .collect();
        out.insert("tool_calls".into(), Json::Array(calls));
    }
    // Deprecated single function call keys.
    if let Some(name) = o.get("function_call_name") {
        out.insert(
            "function_call".into(),
            serde_json::json!({"name": name, "arguments": o.get("function_call_arguments_json").cloned().unwrap_or(Json::Null)}),
        );
    }
    Json::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[allow(clippy::needless_pass_by_value, reason = "tests pass `json!` literals")]
    fn one(v: Json) -> Message {
        message_from_json(&v, &Role::User).unwrap()
    }

    #[test]
    fn otel_parts() {
        let m = one(
            json!({"role":"assistant","parts":[{"type":"tool_call","id":"c1","name":"get_weather","arguments":{"location":"Paris"}}]}),
        );
        assert_eq!(m.role, Role::Assistant);
        assert_eq!(
            m.parts[0],
            Part::ToolCall {
                id: Some("c1".into()),
                name: "get_weather".into(),
                arguments: json!({"location":"Paris"})
            }
        );
    }

    #[test]
    fn openai_chat_with_tool_calls_and_tool_result() {
        let m = one(
            json!({"role":"assistant","content":null,"tool_calls":[{"id":"call_1","type":"function","function":{"name":"lookup","arguments":"{\"id\":\"A17\"}"}}]}),
        );
        assert!(
            matches!(&m.parts[0], Part::ToolCall{name, arguments, ..} if name == "lookup" && arguments == &json!({"id":"A17"}))
        );
        let t = one(json!({"role":"tool","tool_call_id":"call_1","content":"shipped"}));
        assert_eq!(
            t.parts[0],
            Part::ToolResult {
                id: Some("call_1".into()),
                response: json!("shipped"),
                is_error: false
            }
        );
    }

    #[test]
    fn anthropic_blocks() {
        let m = one(json!({"role":"assistant","content":[
            {"type":"thinking","thinking":"hmm"},
            {"type":"text","text":"ok"},
            {"type":"tool_use","id":"toolu_1","name":"Write","input":{"a":1}},
            {"type":"image","source":{"type":"base64","media_type":"image/png","data":"AAA"}}]}));
        assert_eq!(m.parts[0], Part::Reasoning("hmm".into()));
        assert_eq!(m.parts[1], Part::Text("ok".into()));
        assert!(matches!(&m.parts[2], Part::ToolCall{id: Some(i), ..} if i == "toolu_1"));
        assert!(matches!(&m.parts[3], Part::Blob{mime_type: Some(mt), ..} if mt == "image/png"));
    }

    #[test]
    fn vercel_and_gemini_and_bedrock() {
        let m = one(
            json!({"role":"assistant","content":[{"type":"tool-call","toolCallId":"t1","toolName":"weather","input":{"city":"SF"}}]}),
        );
        assert!(matches!(&m.parts[0], Part::ToolCall{name, ..} if name == "weather"));
        let g = one(
            json!({"role":"model","parts":[{"text":"hi"},{"functionCall":{"name":"f","args":{"x":1}}}]}),
        );
        assert_eq!(g.role, Role::Assistant);
        assert!(matches!(&g.parts[1], Part::ToolCall{name, ..} if name == "f"));
        let b = parts_from_content(&json!("[{\"text\":\"Summarize the doc\"}]"));
        assert_eq!(b, vec![Part::Text("Summarize the doc".into())]);
        let tu = parts_from_content(&json!([{"toolUse":{"toolUseId":"u1","name":"n","input":{}}}]));
        assert!(matches!(&tu[0], Part::ToolCall{id: Some(i), ..} if i == "u1"));
    }

    #[test]
    fn langchain_forms() {
        let ms = messages_from_json(
            &json!({"messages":[[{"type":"human","content":"hi"}]]}),
            &Role::User,
        );
        assert_eq!(ms.len(), 1);
        assert_eq!(ms[0].role, Role::User);
        let lc = one(
            json!({"lc":1,"type":"constructor","id":["langchain","schema","messages","AIMessage"],"kwargs":{"content":"yo","tool_calls":[{"name":"t","args":{"q":1},"id":"x"}]}}),
        );
        assert_eq!(lc.role, Role::Assistant);
        assert_eq!(lc.parts.len(), 2);
    }

    #[test]
    fn request_and_response_objects() {
        let req = messages_from_json(
            &json!({"model":"m","system":"Be brief.","messages":[{"role":"user","content":"4+5?"}]}),
            &Role::User,
        );
        assert_eq!(req[0].role, Role::System);
        assert_eq!(req[1].text_content(), "4+5?");
        let resp = messages_from_json(
            &json!({"choices":[{"message":{"role":"assistant","content":"9"},"finish_reason":"stop"}]}),
            &Role::Assistant,
        );
        assert_eq!(resp[0].finish_reason.as_deref(), Some("stop"));
        let gem = messages_from_json(
            &json!({"candidates":[{"content":{"role":"model","parts":[{"text":"x"}]},"finishReason":"STOP"}]}),
            &Role::Assistant,
        );
        assert_eq!(gem[0].role, Role::Assistant);
        assert_eq!(gem[0].finish_reason.as_deref(), Some("STOP"));
    }

    #[test]
    fn tool_definitions_all_shapes() {
        let d = tool_definitions_from_json(&json!([
            {"type":"function","name":"weather","parameters":{"type":"object"}},
            {"type":"function","function":{"name":"g","description":"d","parameters":{}}},
            "{\"type\":\"function\",\"name\":\"h\",\"inputSchema\":{}}",
            {"functionDeclarations":[{"name":"i"}]}
        ]));
        let names: Vec<_> = d.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["weather", "g", "h", "i"]);
    }

    #[test]
    fn hostile_depth_does_not_overflow() {
        let mut v = json!("x");
        for _ in 0..500 {
            v = json!([v]);
        }
        let _ = parts_from_content(&v);
        let _ = messages_from_json(&v, &Role::User);
    }
}
