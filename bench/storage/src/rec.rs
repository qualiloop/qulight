//! The record every store keeps: one normalised span, split into structure (fixed fields),
//! leftover attributes and content items.
//!
//! The store deduplicates content items such as system instructions, each input and output
//! message, each tool definition, the tool call of a tool span and free-form input or output
//! values. Each item is canonical JSON (keys sorted), so equal content gives equal bytes and
//! equal BLAKE3 hashes.

use std::io;

use qulight_normalise::Span;
use qulight_normalise::model::{Message, Part, ToolCall, ToolDefinition};
use qulight_normalise::value::{AnyValue, Attributes};
use serde_json::{Map, Value as Json, json};

use crate::codec::{Reader, put_bytes, put_var};

/// Length of a content hash kept in references: BLAKE3 truncated to 128 bits.
pub const HASH_LEN: usize = 16;

/// A content hash.
pub type Hash = [u8; HASH_LEN];

/// Attribute values at or above this many bytes are taken to be content the normaliser has
/// already moved into items, and are dropped from the leftover attributes.
const BIG_ATTR: usize = 256;

/// Key fragments of attributes that carry content (flattened message keys and the like).
const CONTENT_KEYS: &[&str] = &[
    "prompt",
    "completion",
    "messages",
    ".content",
    "input.value",
    "output.value",
    "system_instructions",
    "tool.definitions",
    "arguments",
    "result",
    "ai.response",
    "body",
];

/// One stored span.
#[derive(Debug, Clone, PartialEq)]
pub struct Rec {
    /// Trace id.
    pub trace_id: [u8; 16],
    /// Span id.
    pub span_id: [u8; 8],
    /// Parent span id, zeros for a root.
    pub parent_id: [u8; 8],
    /// Session id, empty when none.
    pub session: String,
    /// Span name.
    pub name: String,
    /// `service.name`.
    pub service: String,
    /// Detected source.
    pub source: String,
    /// Observation kind (generation, tool, agent, ...).
    pub obs_kind: String,
    /// Operation name.
    pub operation: String,
    /// Provider.
    pub provider: String,
    /// Model (response model, else request model).
    pub model: String,
    /// `OTel` span kind number.
    pub span_kind: u8,
    /// Status code number.
    pub status: u8,
    /// Start time, ns since the epoch.
    pub start: u64,
    /// End time, ns since the epoch.
    pub end: u64,
    /// Input, output, cache read, cache write and reasoning tokens (0 when unknown).
    pub tokens: [u64; 5],
    /// Cost in USD (0 when unknown).
    pub cost: f64,
    /// Leftover attributes, resource attributes and events, as JSON.
    pub attrs: String,
    /// Content items, canonical JSON each.
    pub items: Vec<Vec<u8>>,
}

fn hex_id<const N: usize>(s: &str) -> [u8; N] {
    let mut out = [0u8; N];
    let ok = s.len() == 2 * N
        && (0..N).all(|i| {
            u8::from_str_radix(&s[2 * i..2 * i + 2], 16)
                .map(|b| out[i] = b)
                .is_ok()
        });
    if !ok && !s.is_empty() {
        out.copy_from_slice(&blake3::hash(s.as_bytes()).as_bytes()[..N]);
    }
    out
}

/// Sorts object keys at every level, so the same content always gives the same bytes.
pub fn canon(v: &Json) -> Json {
    match v {
        Json::Object(o) => {
            let mut keys: Vec<&String> = o.keys().collect();
            keys.sort();
            let mut m = Map::new();
            for k in keys {
                m.insert(k.clone(), canon(&o[k]));
            }
            Json::Object(m)
        }
        Json::Array(a) => Json::Array(a.iter().map(canon).collect()),
        other => other.clone(),
    }
}

fn opt(s: Option<&str>) -> Json {
    s.map_or(Json::Null, |s| Json::String(s.to_owned()))
}

fn part_json(p: &Part) -> Json {
    match p {
        Part::Text(t) => json!({"type": "text", "text": t}),
        Part::Reasoning(t) => json!({"type": "reasoning", "text": t}),
        Part::ToolCall {
            id,
            name,
            arguments,
        } => {
            json!({"type": "tool_call", "id": opt(id.as_deref()), "name": name, "arguments": arguments})
        }
        Part::ToolResult {
            id,
            response,
            is_error,
        } => {
            json!({"type": "tool_result", "id": opt(id.as_deref()), "response": response, "is_error": is_error})
        }
        Part::Blob {
            modality,
            mime_type,
            content,
        } => {
            json!({"type": "blob", "modality": opt(modality.as_deref()), "mime_type": opt(mime_type.as_deref()), "content": content})
        }
        Part::Uri {
            modality,
            mime_type,
            uri,
        } => {
            json!({"type": "uri", "modality": opt(modality.as_deref()), "mime_type": opt(mime_type.as_deref()), "uri": uri})
        }
        Part::File {
            modality,
            mime_type,
            file_id,
        } => {
            json!({"type": "file", "modality": opt(modality.as_deref()), "mime_type": opt(mime_type.as_deref()), "file_id": file_id})
        }
        Part::Other { kind, value } => json!({"type": kind, "value": value}),
    }
}

fn message_json(tag: &str, m: &Message) -> Json {
    json!({
        "t": tag,
        "role": m.role.as_str(),
        "parts": m.parts.iter().map(part_json).collect::<Vec<_>>(),
        "name": opt(m.name.as_deref()),
        "finish_reason": opt(m.finish_reason.as_deref()),
    })
}

fn tool_def_json(d: &ToolDefinition) -> Json {
    json!({
        "t": "tool_def",
        "name": d.name,
        "description": opt(d.description.as_deref()),
        "parameters": d.parameters.clone().unwrap_or(Json::Null),
        "kind": opt(d.kind.as_deref()),
    })
}

fn tool_call_json(t: &ToolCall) -> Json {
    json!({
        "t": "tool",
        "name": opt(t.name.as_deref()),
        "id": opt(t.id.as_deref()),
        "arguments": t.arguments.clone().unwrap_or(Json::Null),
        "result": t.result.clone().unwrap_or(Json::Null),
        "success": t.success,
    })
}

fn is_content_attr(key: &str, v: &AnyValue) -> bool {
    let big = match v {
        AnyValue::Str(s) => s.len() >= BIG_ATTR,
        AnyValue::Bytes(b) => b.len() >= BIG_ATTR,
        AnyValue::Array(_) | AnyValue::Map(_) => v.to_json().to_string().len() >= BIG_ATTR,
        _ => false,
    };
    big || CONTENT_KEYS.iter().any(|k| key.contains(k))
}

fn attrs_json(a: &Attributes) -> Json {
    let mut m = Map::new();
    for kv in a {
        if !is_content_attr(&kv.key, &kv.value) {
            m.insert(kv.key.clone(), kv.value.to_json());
        }
    }
    Json::Object(m)
}

impl Rec {
    /// Builds the record of a normalised span.
    pub fn from_span(s: &Span) -> Self {
        let mut items: Vec<Json> = Vec::new();
        if !s.system.is_empty() {
            items.push(
                json!({"t": "system", "parts": s.system.iter().map(part_json).collect::<Vec<_>>()}),
            );
        }
        items.extend(s.tool_definitions.iter().map(tool_def_json));
        items.extend(s.input.iter().map(|m| message_json("in", m)));
        items.extend(s.output.iter().map(|m| message_json("out", m)));
        if let Some(t) = &s.tool {
            items.push(tool_call_json(t));
        }
        if let Some(v) = &s.input_value {
            items.push(json!({"t": "input_value", "value": v}));
        }
        if let Some(v) = &s.output_value {
            items.push(json!({"t": "output_value", "value": v}));
        }
        let items = items
            .iter()
            .map(|v| serde_json::to_vec(&canon(v)).unwrap_or_default())
            .collect();
        let events: Vec<Json> = s
            .events
            .iter()
            .map(|e| json!({"name": e.name, "time": e.time_unix_nano, "attributes": attrs_json(&e.attributes)}))
            .collect();
        let mut attrs = json!({
            "attributes": attrs_json(&s.attributes),
            "resource": attrs_json(&s.resource),
            "scope": s.scope_name,
        });
        if !events.is_empty() {
            attrs["events"] = Json::Array(events);
        }
        if let Some(u) = &s.user_id {
            attrs["user_id"] = Json::String(u.clone());
        }
        if let Some(a) = &s.agent {
            attrs["agent"] = json!({"name": opt(a.name.as_deref()), "id": opt(a.id.as_deref()), "parent_id": opt(a.parent_id.as_deref())});
        }
        let u = s.usage.as_ref();
        let tok =
            |f: fn(&qulight_normalise::model::Usage) -> Option<u64>| u.and_then(f).unwrap_or(0);
        Self {
            trace_id: hex_id(&s.trace_id),
            span_id: hex_id(&s.span_id),
            parent_id: s.parent_span_id.as_deref().map_or_default(hex_id),
            session: s.session_id.clone().unwrap_or_default(),
            name: s.name.clone(),
            service: s.service_name.clone().unwrap_or_default(),
            source: s.source.as_str().to_owned(),
            obs_kind: s.kind.as_str().to_owned(),
            operation: s.operation_name.clone().unwrap_or_default(),
            provider: s.provider.clone().unwrap_or_default(),
            model: s
                .response_model
                .clone()
                .or_else(|| s.request_model.clone())
                .unwrap_or_default(),
            span_kind: s.span_kind as u8,
            status: s.status.code as u8,
            start: s.start_unix_nano,
            end: s.end_unix_nano,
            tokens: [
                tok(|u| u.input_tokens),
                tok(|u| u.output_tokens),
                tok(|u| u.cache_read_tokens),
                tok(|u| u.cache_write_tokens),
                tok(|u| u.reasoning_tokens),
            ],
            cost: s.cost.as_ref().map_or(0.0, |c| c.total_usd),
            attrs: attrs.to_string(),
            items,
        }
    }

    /// Content inline, as one JSON array (the "raw" layout).
    pub fn content_json(&self) -> Vec<u8> {
        let n: usize = self.items.iter().map(|i| i.len() + 1).sum();
        let mut out = Vec::with_capacity(n + 2);
        out.push(b'[');
        for (i, it) in self.items.iter().enumerate() {
            if i > 0 {
                out.push(b',');
            }
            out.extend_from_slice(it);
        }
        out.push(b']');
        out
    }

    /// Splits an inline content array back into items (inverse of [`Rec::content_json`]).
    pub fn items_from_json(b: &[u8]) -> io::Result<Vec<Vec<u8>>> {
        let v: Vec<Json> = serde_json::from_slice(b).map_err(io::Error::other)?;
        Ok(v.iter()
            .map(|x| serde_json::to_vec(x).unwrap_or_default())
            .collect())
    }

    /// Hashes of the content items, in order.
    pub fn hashes(&self) -> Vec<Hash> {
        self.items.iter().map(|i| hash(i)).collect()
    }

    /// Appends the record in the harness's own binary form.
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.trace_id);
        out.extend_from_slice(&self.span_id);
        out.extend_from_slice(&self.parent_id);
        for s in self.strings() {
            put_bytes(out, s.as_bytes());
        }
        out.push(self.span_kind);
        out.push(self.status);
        put_var(out, self.start);
        put_var(out, self.end);
        for t in self.tokens {
            put_var(out, t);
        }
        out.extend_from_slice(&self.cost.to_le_bytes());
        put_bytes(out, self.attrs.as_bytes());
        put_var(out, self.items.len() as u64);
        for i in &self.items {
            put_bytes(out, i);
        }
    }

    /// Reads a record written by [`Rec::encode`].
    pub fn decode(r: &mut Reader<'_>) -> io::Result<Self> {
        let mut rec = Self::empty();
        rec.trace_id.copy_from_slice(r.take(16)?);
        rec.span_id.copy_from_slice(r.take(8)?);
        rec.parent_id.copy_from_slice(r.take(8)?);
        let mut strings = Vec::with_capacity(8);
        for _ in 0..8 {
            strings.push(r.string()?);
        }
        rec.set_strings(strings);
        rec.span_kind = r.take(1)?[0];
        rec.status = r.take(1)?[0];
        rec.start = r.var()?;
        rec.end = r.var()?;
        for t in &mut rec.tokens {
            *t = r.var()?;
        }
        let mut c = [0u8; 8];
        c.copy_from_slice(r.take(8)?);
        rec.cost = f64::from_le_bytes(c);
        rec.attrs = r.string()?;
        let n = r.var()?;
        for _ in 0..n {
            rec.items.push(r.bytes()?.to_vec());
        }
        Ok(rec)
    }

    /// An empty record (all zeros).
    pub fn empty() -> Self {
        Self {
            trace_id: [0; 16],
            span_id: [0; 8],
            parent_id: [0; 8],
            session: String::new(),
            name: String::new(),
            service: String::new(),
            source: String::new(),
            obs_kind: String::new(),
            operation: String::new(),
            provider: String::new(),
            model: String::new(),
            span_kind: 0,
            status: 0,
            start: 0,
            end: 0,
            tokens: [0; 5],
            cost: 0.0,
            attrs: String::new(),
            items: Vec::new(),
        }
    }

    /// The eight short string fields, in a fixed order.
    pub fn strings(&self) -> [&str; 8] {
        [
            &self.session,
            &self.name,
            &self.service,
            &self.source,
            &self.obs_kind,
            &self.operation,
            &self.provider,
            &self.model,
        ]
    }

    /// Sets the eight short string fields from [`Rec::strings`] order.
    pub fn set_strings(&mut self, s: Vec<String>) {
        let mut it = s.into_iter();
        let mut next = || it.next().unwrap_or_default();
        self.session = next();
        self.name = next();
        self.service = next();
        self.source = next();
        self.obs_kind = next();
        self.operation = next();
        self.provider = next();
        self.model = next();
    }

    /// Bytes of the record's content items.
    pub fn content_bytes(&self) -> usize {
        self.items.iter().map(Vec::len).sum()
    }
}

/// BLAKE3 of a content item, truncated to [`HASH_LEN`].
pub fn hash(item: &[u8]) -> Hash {
    let mut h = [0u8; HASH_LEN];
    h.copy_from_slice(&blake3::hash(item).as_bytes()[..HASH_LEN]);
    h
}

/// Names of the eight string fields, matching [`Rec::strings`].
pub const STRING_FIELDS: [&str; 8] = [
    "session",
    "name",
    "service",
    "source",
    "obs_kind",
    "operation",
    "provider",
    "model",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_round_trip() {
        let mut r = Rec::empty();
        r.trace_id = [7; 16];
        r.session = "s1".into();
        r.model = "gpt-4o".into();
        r.start = 1_000;
        r.end = 2_000;
        r.tokens = [1, 2, 3, 4, 5];
        r.cost = 0.25;
        r.attrs = "{}".into();
        r.items = vec![b"{\"a\":1}".to_vec(), b"[2]".to_vec()];
        let mut b = Vec::new();
        r.encode(&mut b);
        let back = Rec::decode(&mut Reader::new(&b)).ok();
        assert_eq!(back, Some(r.clone()));
        assert_eq!(Rec::items_from_json(&r.content_json()).ok(), Some(r.items));
    }

    #[test]
    fn canon_sorts_keys() {
        let a: Json = serde_json::from_str(r#"{"b":1,"a":{"d":2,"c":3}}"#).unwrap_or_default();
        assert_eq!(canon(&a).to_string(), r#"{"a":{"c":3,"d":2},"b":1}"#);
    }

    #[test]
    fn hex_ids_parse_or_hash() {
        assert_eq!(hex_id::<2>("0aff"), [0x0a, 0xff]);
        assert_ne!(hex_id::<2>("not hex"), [0, 0]);
        assert_eq!(hex_id::<2>(""), [0, 0]);
    }
}
