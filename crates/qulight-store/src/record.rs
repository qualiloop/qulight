//! The stored form of a span: fixed fields kept as columns, leftover metadata as one
//! canonical JSON object, and content items (messages, system prompt, tool definitions,
//! tool call, free-form input and output) as canonical JSON each, which the engine stores
//! once per project and day.

use qulight_normalise::Span;
use qulight_normalise::input::{RawEvent, RawLink, SpanKind, StatusCode};
use qulight_normalise::model::{
    CacheConvention, CostSource, Message, Origin, Part, ToolCall, ToolDefinition, UsageRole,
};
use qulight_normalise::value::{AnyValue, Attributes};
use serde_json::{Map, Value as Json, json};

/// Length of a content hash: BLAKE3 truncated to 128 bits.
pub const HASH_LEN: usize = 16;

/// Algorithm id of [`hash`], written in every segment summary: BLAKE3 of the canonical
/// item bytes, first 128 bits; segment session filters use the first 64 bits of BLAKE3 of
/// the session id under the same id. A new algorithm gets a new id (and its own
/// [`HASH_LEN`]).
pub const HASH_ALG_BLAKE3_128: u8 = 1;

/// A content hash.
pub type Hash = [u8; HASH_LEN];

/// BLAKE3 of `bytes`, truncated to [`HASH_LEN`].
#[must_use]
pub fn hash(bytes: &[u8]) -> Hash {
    let mut h = [0u8; HASH_LEN];
    h.copy_from_slice(&blake3::hash(bytes).as_bytes()[..HASH_LEN]);
    h
}

/// Flag bit: the record is a fragment (content of a span that arrived on its own, for
/// example a log event with the span's ids), to be merged with that span when read.
pub const FLAG_FRAGMENT: u8 = 1;
/// Flag bit: trace or span id was made up because the source sent none.
pub const FLAG_IDS_SYNTHESIZED: u8 = 2;
/// Flag bit: the record came from a log record, not a span.
pub const FLAG_FROM_LOG: u8 = 4;
/// Flag bit: the span has token usage but no price is known for its model, so its cost
/// is unknown (not 0). `cost` is 0 and is not counted.
pub const FLAG_NO_PRICE: u8 = 8;
/// Flag bit: the span came without a start time; it is stored at the time it was
/// received (or at its end time, when that is earlier).
pub const FLAG_NO_START: u8 = 16;
/// Flag bit: the span started more than a day after it was received (a wrong clock); its
/// times were moved back to the time received, keeping its duration, and the times sent
/// are in its metadata (`sent_start_unix_nano`, `sent_end_unix_nano`).
pub const FLAG_START_CLAMPED: u8 = 32;
/// Flag bit: the span came without an end time.
pub const FLAG_NO_END: u8 = 64;
/// The model call reported neither a price nor token counts.
pub const FLAG_MISSING_USAGE: u8 = 128;

/// One stored span.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SpanRecord {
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
    /// `service.name`, empty when none.
    pub service: String,
    /// Detected source (`claude-code`, `openinference`, ...).
    pub source: String,
    /// Observation kind (`llm`, `tool`, `agent`, ...).
    pub kind: String,
    /// Operation name, empty when none.
    pub operation: String,
    /// Provider, empty when none.
    pub provider: String,
    /// Model (response model, else request model), empty when none.
    pub model: String,
    /// `OTel` span kind number.
    pub span_kind: u8,
    /// Status code number (0 unset, 1 ok, 2 error).
    pub status: u8,
    /// Usage role: 0 billable, 1 aggregate, 2 duplicate. Sum usage over billable only.
    pub usage_role: u8,
    /// [`FLAG_FRAGMENT`], [`FLAG_IDS_SYNTHESIZED`], [`FLAG_FROM_LOG`], [`FLAG_NO_PRICE`],
    /// [`FLAG_NO_START`], [`FLAG_START_CLAMPED`], [`FLAG_NO_END`].
    pub flags: u8,
    /// Start time, ns since the Unix epoch.
    pub start: u64,
    /// End time, ns since the Unix epoch.
    pub end: u64,
    /// Input, output, cache read, cache write and reasoning tokens (0 when unknown).
    pub tokens: [u64; 5],
    /// Cost in USD (0 when unknown; [`FLAG_NO_PRICE`] tells unknown from free).
    pub cost: f64,
    /// Everything else as one canonical JSON object (attributes, resource, events, links,
    /// status message, usage and cost details, agent, correlation ids, ...).
    pub attrs: String,
    /// Content items, canonical JSON each, in a fixed order: system, tool definitions,
    /// input messages, output messages, tool call, input value, output value.
    pub items: Vec<Vec<u8>>,
}

/// Names of the eight short string columns, in [`SpanRecord::strings`] order.
pub const STRING_FIELDS: [&str; 8] = [
    "session",
    "name",
    "service",
    "source",
    "kind",
    "operation",
    "provider",
    "model",
];

impl SpanRecord {
    /// The eight short string fields, in [`STRING_FIELDS`] order.
    #[must_use]
    pub fn strings(&self) -> [&str; 8] {
        [
            &self.session,
            &self.name,
            &self.service,
            &self.source,
            &self.kind,
            &self.operation,
            &self.provider,
            &self.model,
        ]
    }

    /// Mutable access to the eight short string fields, in [`STRING_FIELDS`] order.
    pub fn strings_mut(&mut self) -> [&mut String; 8] {
        [
            &mut self.session,
            &mut self.name,
            &mut self.service,
            &mut self.source,
            &mut self.kind,
            &mut self.operation,
            &mut self.provider,
            &mut self.model,
        ]
    }

    /// Bytes of the content items.
    #[must_use]
    pub fn content_bytes(&self) -> usize {
        self.items.iter().map(Vec::len).sum()
    }

    /// Include only usage counted towards the bill, once per logical span.
    #[must_use]
    pub fn counts_for_pricing(&self) -> bool {
        self.usage_role == 0
            && self.flags & FLAG_FRAGMENT == 0
            && (self.tokens.iter().any(|&n| n != 0) || self.cost != 0.0 || !self.cost_known())
    }

    /// Whether the cost is known: false for a span with usage but no price
    /// ([`FLAG_NO_PRICE`]).
    #[must_use]
    pub fn cost_known(&self) -> bool {
        self.flags & FLAG_NO_PRICE == 0
    }

    /// Gives a span sent without a start time, or with one more than a day after it was
    /// received (`received`, ns), a start the lists can find: the time received (or the
    /// end time, when earlier) for a missing start ([`FLAG_NO_START`]); for one in the
    /// future, the time received, with the end moved by as much and the times sent kept
    /// in the metadata ([`FLAG_START_CLAMPED`]). Fragments keep a missing start (it means
    /// "not known yet" when they merge into their span).
    pub fn settle_times(&mut self, received: u64) {
        if received == 0 || self.flags & FLAG_FRAGMENT != 0 {
            return;
        }
        if self.start == 0 {
            self.start = if self.end > 0 && self.end < received {
                self.end
            } else {
                received
            };
            self.flags |= FLAG_NO_START;
        } else if self.start > received.saturating_add(crate::day::NS_PER_DAY) {
            let shift = self.start - received;
            let mut m = match serde_json::from_str::<Json>(&self.attrs) {
                Ok(Json::Object(m)) => m,
                _ => Map::new(),
            };
            m.insert(
                "sent_start_unix_nano".into(),
                Json::String(self.start.to_string()),
            );
            m.insert(
                "sent_end_unix_nano".into(),
                Json::String(self.end.to_string()),
            );
            self.attrs = String::from_utf8(canonical(&Json::Object(m))).unwrap_or_default();
            self.start = received;
            self.end = self.end.saturating_sub(shift);
            self.flags |= FLAG_START_CLAMPED;
        }
    }

    /// Rough size in memory, for buffer accounting.
    #[must_use]
    pub fn approx_bytes(&self) -> usize {
        size_of::<Self>()
            + self.strings().iter().map(|s| s.len()).sum::<usize>()
            + self.attrs.len()
            + self.items.iter().map(|i| i.len() + 24).sum::<usize>()
    }

    /// Builds the record of a normalised span.
    #[must_use]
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
        let items = items.iter().map(canonical).collect();
        let u = s.usage.as_ref();
        let tok =
            |f: fn(&qulight_normalise::model::Usage) -> Option<u64>| u.and_then(f).unwrap_or(0);
        let mut flags = 0;
        if s.fragment {
            flags |= FLAG_FRAGMENT;
        }
        if s.ids_synthesized {
            flags |= FLAG_IDS_SYNTHESIZED;
        }
        if matches!(s.origin, Origin::LogRecord(_)) {
            flags |= FLAG_FROM_LOG;
        }
        if s.cost.is_none() && u.is_some_and(|u| !u.is_empty()) {
            flags |= FLAG_NO_PRICE;
        }
        if s.kind.as_str() == "llm"
            && !s.fragment
            && s.usage_role == UsageRole::Billable
            && s.cost.is_none()
            && u.is_none_or(qulight_normalise::model::Usage::is_empty)
        {
            flags |= FLAG_NO_PRICE | FLAG_MISSING_USAGE;
        }
        if s.end_missing && !s.fragment {
            flags |= FLAG_NO_END;
        }
        Self {
            trace_id: hex_id(&s.trace_id),
            span_id: hex_id(&s.span_id),
            parent_id: s.parent_span_id.as_deref().map_or([0; 8], hex_id),
            session: s.session_id.clone().unwrap_or_default(),
            name: s.name.clone(),
            service: s.service_name.clone().unwrap_or_default(),
            source: s.source.as_str().to_owned(),
            kind: s.kind.as_str().to_owned(),
            operation: s.operation_name.clone().unwrap_or_default(),
            provider: s.provider.clone().unwrap_or_default(),
            model: s
                .response_model
                .clone()
                .or_else(|| s.request_model.clone())
                .unwrap_or_default(),
            span_kind: span_kind_code(s.span_kind),
            status: status_code(s.status.code),
            usage_role: match s.usage_role {
                UsageRole::Billable => 0,
                UsageRole::Aggregate => 1,
                UsageRole::Duplicate => 2,
            },
            flags,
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
            attrs: String::from_utf8(canonical(&attrs_of(s))).unwrap_or_default(),
            items,
        }
    }
}

fn span_kind_code(k: SpanKind) -> u8 {
    match k {
        SpanKind::Unspecified => 0,
        SpanKind::Internal => 1,
        SpanKind::Server => 2,
        SpanKind::Client => 3,
        SpanKind::Producer => 4,
        SpanKind::Consumer => 5,
    }
}

fn status_code(c: StatusCode) -> u8 {
    match c {
        StatusCode::Unset => 0,
        StatusCode::Ok => 1,
        StatusCode::Error => 2,
    }
}

/// Parses a hex id of `N` bytes. Ids that are not hex of the right length (some sources
/// send UUIDs or names) are hashed to `N` bytes, so they still group and look up.
#[must_use]
pub fn hex_id<const N: usize>(s: &str) -> [u8; N] {
    let mut out = [0u8; N];
    let b = s.as_bytes();
    let ok = b.len() == 2 * N
        && (0..N).all(|i| match (hex_val(b[2 * i]), hex_val(b[2 * i + 1])) {
            (Some(h), Some(l)) => {
                out[i] = (h << 4) | l;
                true
            }
            _ => false,
        });
    if !ok && !s.is_empty() {
        out.copy_from_slice(&blake3::hash(s.as_bytes()).as_bytes()[..N]);
    }
    out
}

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// Lowercase hex of `bytes`.
#[must_use]
pub fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(char::from(HEX[usize::from(b >> 4)]));
        s.push(char::from(HEX[usize::from(b & 15)]));
    }
    s
}

/// Canonical JSON bytes of `v`: object keys sorted at every level, no spaces. Equal
/// content gives equal bytes, so equal hashes.
#[must_use]
pub fn canonical(v: &Json) -> Vec<u8> {
    let mut out = Vec::new();
    write_canonical(v, &mut out);
    out
}

fn write_canonical(v: &Json, out: &mut Vec<u8>) {
    match v {
        Json::Object(o) => {
            let mut keys: Vec<&String> = o.keys().collect();
            keys.sort_unstable();
            out.push(b'{');
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                write_str(k, out);
                out.push(b':');
                if let Some(x) = o.get(k) {
                    write_canonical(x, out);
                }
            }
            out.push(b'}');
        }
        Json::Array(a) => {
            out.push(b'[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                write_canonical(x, out);
            }
            out.push(b']');
        }
        Json::String(s) => write_str(s, out),
        other => out.extend_from_slice(other.to_string().as_bytes()),
    }
}

fn write_str(s: &str, out: &mut Vec<u8>) {
    // Serialising a &str cannot fail.
    let _ = serde_json::to_writer(&mut *out, s);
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

/// Attribute values at or above this many bytes are content the normaliser has already
/// moved into items, and are left out of the stored attributes.
const BIG_ATTR: usize = 256;

/// Key fragments of attributes that carry content the normaliser maps into items.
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

fn event_json(e: &RawEvent) -> Json {
    json!({"name": e.name, "time": e.time_unix_nano, "attributes": attrs_json(&e.attributes)})
}

fn link_json(l: &RawLink) -> Json {
    json!({"trace_id": l.trace_id, "span_id": l.span_id, "attributes": attrs_json(&l.attributes)})
}

/// The metadata that has no column of its own. Empty parts are left out.
fn attrs_of(s: &Span) -> Json {
    let mut m = Map::new();
    let mut put = |k: &str, v: Json| {
        let empty = match &v {
            Json::Null => true,
            Json::Object(o) => o.is_empty(),
            Json::Array(a) => a.is_empty(),
            Json::String(s) => s.is_empty(),
            _ => false,
        };
        if !empty {
            m.insert(k.to_owned(), v);
        }
    };
    put("attributes", attrs_json(&s.attributes));
    put("resource", attrs_json(&s.resource));
    put("scope", Json::String(s.scope_name.clone()));
    put(
        "events",
        Json::Array(s.events.iter().map(event_json).collect()),
    );
    put(
        "links",
        Json::Array(s.links.iter().map(link_json).collect()),
    );
    put("status_message", opt(s.status.message.as_deref()));
    put("error_type", opt(s.error_type.as_deref()));
    if let Origin::LogRecord(name) = &s.origin {
        put("log_event", Json::String(name.clone()));
    }
    put("request_model", opt(s.request_model.as_deref()));
    put("server_address", opt(s.server_address.as_deref()));
    put("session_key", opt(s.session_key.as_deref()));
    put("user_id", opt(s.user_id.as_deref()));
    if let Some(a) = &s.agent {
        put(
            "agent",
            json!({"name": opt(a.name.as_deref()), "id": opt(a.id.as_deref()), "parent_id": opt(a.parent_id.as_deref())}),
        );
    }
    let c = &s.correlation;
    if c.prompt_id.is_some() || c.request_id.is_some() || c.turn_id.is_some() {
        put(
            "correlation",
            json!({"prompt_id": opt(c.prompt_id.as_deref()), "request_id": opt(c.request_id.as_deref()), "turn_id": opt(c.turn_id.as_deref())}),
        );
    }
    put("finish_reasons", json!(s.finish_reasons));
    if let Some(t) = s.time_to_first_token_ms {
        put("time_to_first_token_ms", json!(t));
    }
    if let Some(u) = &s.usage {
        put(
            "usage",
            json!({
                "cache_write_long_tokens": u.cache_write_long_tokens,
                "total_tokens": u.total_tokens,
                "input_convention": match u.input_convention {
                    CacheConvention::Included => "included",
                    CacheConvention::Separate => "separate",
                },
            }),
        );
    }
    if let Some(c) = &s.cost {
        let (kind, from) = match &c.source {
            CostSource::Reported(k) => ("reported", k),
            CostSource::Computed(k) => ("computed", k),
        };
        let mut cost = json!({
            "input_usd": c.input_usd, "output_usd": c.output_usd,
            "cache_read_usd": c.cache_read_usd, "cache_write_usd": c.cache_write_usd,
            "source": kind, "from": from,
        });
        if let Some(rates) = &c.rates {
            let mut basis = json!({
                "table": if rates.bundled {"bundled"} else {"custom"},
                "provider":rates.provider, "checked":rates.checked,
                "input":rates.input, "output":rates.output,
            });
            for (name, value) in [
                ("cache_read", rates.read),
                ("cache_write", rates.write),
                ("cache_write_long", rates.long),
            ] {
                if let Some(rate) = value {
                    basis[name] = json!(rate);
                }
            }
            cost["usd_per_million"] = basis;
        }
        put("cost", cost);
    }
    Json::Object(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_sorts_keys_at_every_level() {
        let a: Json = serde_json::from_str(r#"{"b":1,"a":{"d":[{"z":1,"y":"\""}],"c":3.5}}"#)
            .unwrap_or_default();
        assert_eq!(
            String::from_utf8(canonical(&a)).unwrap_or_default(),
            r#"{"a":{"c":3.5,"d":[{"y":"\"","z":1}]},"b":1}"#
        );
    }

    #[test]
    fn hex_ids_parse_or_hash() {
        assert_eq!(hex_id::<2>("0aFF"), [0x0a, 0xff]);
        assert_ne!(hex_id::<2>("not hex"), [0, 0]);
        assert_eq!(hex_id::<2>(""), [0, 0]);
        assert_eq!(to_hex(&[0x0a, 0xff]), "0aff");
    }
}
