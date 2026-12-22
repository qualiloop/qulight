//! Export formats, written span by span so any range streams with bounded memory:
//! JSON Lines (one span with its content per line), OTLP/JSON (an
//! `ExportTraceServiceRequest` any OTLP tool reads back, with content as `OTel` `GenAI`
//! attributes) and Parquet.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use qulight_store::engine::SharedSpan;
use qulight_store::record::to_hex;
use serde_json::{Map, Value as Json, json};

use crate::params::BadParam;
use crate::view::{CleanCache, clean_item, item_tag, write_span_line};

/// Export formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// JSON Lines.
    Jsonl,
    /// OTLP/JSON.
    Otlp,
    /// Parquet (when built with the `parquet` feature).
    Parquet,
}

impl Format {
    /// Parses a `format` value.
    ///
    /// # Errors
    ///
    /// For an unknown format, or Parquet in a build without it.
    pub fn parse(s: Option<&str>) -> Result<Self, BadParam> {
        match s {
            None | Some("jsonl" | "ndjson") => Ok(Self::Jsonl),
            Some("otlp" | "otlp-json") => Ok(Self::Otlp),
            Some("parquet") if cfg!(feature = "parquet") => Ok(Self::Parquet),
            Some("parquet") => Err(BadParam(
                "this build has no Parquet export (built without the parquet feature)".into(),
            )),
            Some(o) => Err(BadParam(format!(
                "format must be jsonl, otlp or parquet, not '{o}'"
            ))),
        }
    }

    /// Media type of the output.
    #[must_use]
    pub fn content_type(self) -> &'static str {
        match self {
            Self::Jsonl => "application/x-ndjson",
            Self::Otlp => "application/json",
            Self::Parquet => "application/vnd.apache.parquet",
        }
    }

    /// File name extension.
    #[must_use]
    pub fn extension(self) -> &'static str {
        match self {
            Self::Jsonl => "jsonl",
            Self::Otlp => "otlp.json",
            Self::Parquet => "parquet",
        }
    }
}

/// Spans per OTLP `resourceSpans` batch.
const OTLP_BATCH: usize = 256;

/// Content bytes per OTLP batch, counted per span (each span writes its whole input list
/// out): 256 long-context spans would otherwise hold hundreds of MB before anything is
/// written.
const OTLP_BATCH_BYTES: usize = 4 << 20;

/// Writes one export. Call [`Exporter::span`] per span, then [`Exporter::finish`]; each
/// call appends what is ready to `out`.
pub struct Exporter {
    format: Format,
    otlp_batch: Vec<SharedSpan>,
    otlp_batch_bytes: usize,
    otlp_first: bool,
    clean: CleanCache,
    semconv: SemconvCache,
    #[cfg(feature = "parquet")]
    parquet: crate::parquet::Writer,
}

impl Exporter {
    /// Starts an export.
    #[must_use]
    pub fn new(format: Format, out: &mut Vec<u8>) -> Self {
        #[cfg_attr(
            not(feature = "parquet"),
            allow(unused_mut, reason = "only the Parquet writer needs a start")
        )]
        let mut e = Self {
            format,
            otlp_batch: Vec::new(),
            otlp_batch_bytes: 0,
            otlp_first: true,
            clean: CleanCache::default(),
            semconv: SemconvCache::default(),
            #[cfg(feature = "parquet")]
            parquet: crate::parquet::Writer::new(),
        };
        match format {
            Format::Jsonl => {}
            Format::Otlp => out.extend_from_slice(b"{\"resourceSpans\":["),
            Format::Parquet => {
                #[cfg(feature = "parquet")]
                e.parquet.begin(out);
            }
        }
        e
    }

    /// Adds a span.
    ///
    /// # Errors
    ///
    /// When writing fails (Parquet compression).
    pub fn span(&mut self, r: SharedSpan, out: &mut Vec<u8>) -> std::io::Result<()> {
        match self.format {
            Format::Jsonl => write_span_line(out, &r, &mut self.clean),
            Format::Otlp => {
                let bytes: usize = r.items.iter().map(|i| i.len()).sum();
                self.otlp_batch_bytes = self.otlp_batch_bytes.saturating_add(bytes);
                self.otlp_batch.push(r);
                if self.otlp_batch.len() >= OTLP_BATCH || self.otlp_batch_bytes >= OTLP_BATCH_BYTES
                {
                    self.flush_otlp(out);
                }
            }
            Format::Parquet => {
                #[cfg(feature = "parquet")]
                self.parquet.span(&r, &mut self.clean, out)?;
            }
        }
        Ok(())
    }

    fn flush_otlp(&mut self, out: &mut Vec<u8>) {
        let mut by_service: BTreeMap<String, Vec<Json>> = BTreeMap::new();
        self.otlp_batch_bytes = 0;
        for r in std::mem::take(&mut self.otlp_batch) {
            let span = otlp_span(&r, &mut self.semconv);
            by_service.entry(r.rec.service).or_default().push(span);
        }
        for (service, spans) in by_service {
            if !self.otlp_first {
                out.push(b',');
            }
            self.otlp_first = false;
            let rs = json!({
                "resource": {"attributes": if service.is_empty() { json!([]) } else { json!([kv("service.name", &json!(service))]) }},
                "scopeSpans": [{"scope": {"name": "qulight-export"}, "spans": spans}],
            });
            let _ = serde_json::to_writer(&mut *out, &rs);
        }
    }

    /// Ends the export.
    ///
    /// # Errors
    ///
    /// When writing fails (Parquet compression).
    pub fn finish(&mut self, out: &mut Vec<u8>) -> std::io::Result<()> {
        match self.format {
            Format::Jsonl => {}
            Format::Otlp => {
                self.flush_otlp(out);
                out.extend_from_slice(b"]}");
            }
            Format::Parquet => {
                #[cfg(feature = "parquet")]
                self.parquet.finish(out)?;
            }
        }
        Ok(())
    }
}

/// An OTLP/JSON `AnyValue` of a JSON value.
fn any_value(v: &Json) -> Json {
    match v {
        Json::Null => json!({}),
        Json::Bool(b) => json!({"boolValue": b}),
        Json::Number(n) => match n.as_i64() {
            Some(i) => json!({"intValue": i.to_string()}),
            None => json!({"doubleValue": n.as_f64().unwrap_or(0.0)}),
        },
        Json::String(s) => json!({"stringValue": s}),
        Json::Array(a) => {
            json!({"arrayValue": {"values": a.iter().map(any_value).collect::<Vec<_>>()}})
        }
        Json::Object(o) => {
            json!({"kvlistValue": {"values": o.iter().map(|(k, v)| kv(k, v)).collect::<Vec<_>>()}})
        }
    }
}

fn kv(k: &str, v: &Json) -> Json {
    json!({"key": k, "value": any_value(v)})
}

/// A message part in the `OTel` `GenAI` form (`content` instead of `text`,
/// `tool_call_response` for tool results).
fn semconv_part(p: &Json) -> Json {
    let Json::Object(o) = p else {
        return p.clone();
    };
    let mut m = Map::new();
    match o.get("type").and_then(Json::as_str) {
        Some(ty @ ("text" | "reasoning")) => {
            m.insert("type".into(), json!(ty));
            m.insert(
                "content".into(),
                o.get("text").cloned().unwrap_or(Json::Null),
            );
        }
        Some("tool_result") => {
            m.insert("type".into(), json!("tool_call_response"));
            m.insert("id".into(), o.get("id").cloned().unwrap_or(Json::Null));
            m.insert(
                "response".into(),
                o.get("response").cloned().unwrap_or(Json::Null),
            );
        }
        _ => {
            for (k, v) in o {
                if !v.is_null() {
                    m.insert(k.clone(), v.clone());
                }
            }
        }
    }
    Json::Object(m)
}

fn semconv_message(m: &Json) -> Json {
    let mut o = Map::new();
    for k in ["role", "name", "finish_reason"] {
        if let Some(v) = m.get(k).filter(|v| !v.is_null()) {
            o.insert(k.into(), v.clone());
        }
    }
    let parts = m
        .get("parts")
        .and_then(Json::as_array)
        .map_or_default(|a| a.iter().map(semconv_part).collect::<Vec<_>>());
    o.insert("parts".into(), Json::Array(parts));
    Json::Object(o)
}

/// One span as OTLP/JSON, with the columns as `gen_ai.*` and `qulight.*` attributes
/// and the content as `gen_ai.input.messages`, `gen_ai.output.messages`,
/// `gen_ai.system_instructions` and `gen_ai.tool.definitions` (JSON strings).
#[must_use]
#[allow(clippy::too_many_lines, reason = "one flat mapping of every field")]
pub fn otlp_span(sp: &SharedSpan, cache: &mut SemconvCache) -> Json {
    let r = &sp.rec;
    let meta: Json = serde_json::from_str(&r.attrs).unwrap_or_else(|_| json!({}));
    let mut attrs: Vec<Json> = Vec::new();
    if let Some(Json::Object(a)) = meta.get("attributes") {
        for (k, v) in a {
            attrs.push(kv(k, v));
        }
    }
    let has = |k: &str| {
        attrs
            .iter()
            .any(|a| a.get("key").and_then(Json::as_str) == Some(k))
    };
    let add = |k: &str, v: Json, attrs: &mut Vec<Json>| {
        if !v.is_null() && v != json!("") {
            attrs.push(kv(k, &v));
        }
    };
    let mut extra: Vec<Json> = Vec::new();
    let s = |x: &str| if x.is_empty() { Json::Null } else { json!(x) };
    for (k, v) in [
        ("gen_ai.operation.name", s(&r.operation)),
        ("gen_ai.provider.name", s(&r.provider)),
        ("gen_ai.response.model", s(&r.model)),
        ("gen_ai.conversation.id", s(&r.session)),
        ("session.id", s(&r.session)),
        ("qulight.kind", s(&r.kind)),
        ("qulight.source", s(&r.source)),
    ] {
        if !has(k) {
            add(k, v, &mut extra);
        }
    }
    let tok = [
        "gen_ai.usage.input_tokens",
        "gen_ai.usage.output_tokens",
        "gen_ai.usage.cache_read.input_tokens",
        "gen_ai.usage.cache_creation.input_tokens",
        "gen_ai.usage.reasoning.output_tokens",
    ];
    for (k, &v) in tok.iter().zip(&r.tokens) {
        if v > 0 && !has(k) {
            add(k, json!(v), &mut extra);
        }
    }
    if r.cost > 0.0 {
        add("qulight.cost_usd", json!(r.cost), &mut extra);
    }
    let mut system: Vec<Arc<str>> = Vec::new();
    let mut tools: Vec<Arc<str>> = Vec::new();
    let mut input: Vec<Arc<str>> = Vec::new();
    let mut output: Vec<Arc<str>> = Vec::new();
    for b in &sp.items {
        match item_tag(b) {
            "system" => system.push(cache.get(b)),
            "tool_def" => tools.push(cache.get(b)),
            "in" => input.push(cache.get(b)),
            "out" => output.push(cache.get(b)),
            "tool" => {
                let v = clean_item(b);
                for (k, f) in [
                    ("gen_ai.tool.name", "name"),
                    ("gen_ai.tool.call.id", "id"),
                    ("gen_ai.tool.call.arguments", "arguments"),
                    ("gen_ai.tool.call.result", "result"),
                ] {
                    if let Some(x) = v.get(f).filter(|x| !x.is_null()) {
                        let x = if x.is_string() {
                            x.clone()
                        } else {
                            json!(x.to_string())
                        };
                        add(k, x, &mut extra);
                    }
                }
            }
            tag @ ("input_value" | "output_value") => {
                let v = clean_item(b);
                if let Some(x) = v.get("value") {
                    let k = if tag == "input_value" {
                        "input.value"
                    } else {
                        "output.value"
                    };
                    add(k, json!(json_text(x)), &mut extra);
                }
            }
            _ => {}
        }
    }
    // System instructions are the parts of the (last) system item; the rest are lists.
    if let Some(sys) = system.last() {
        add(
            "gen_ai.system_instructions",
            json!(sys.to_string()),
            &mut extra,
        );
    }
    for (k, list) in [
        ("gen_ai.tool.definitions", tools),
        ("gen_ai.input.messages", input),
        ("gen_ai.output.messages", output),
    ] {
        if !list.is_empty() {
            let mut text =
                String::with_capacity(list.iter().map(|x| x.len() + 1).sum::<usize>() + 2);
            text.push('[');
            for (n, x) in list.iter().enumerate() {
                if n > 0 {
                    text.push(',');
                }
                text.push_str(x);
            }
            text.push(']');
            add(k, Json::String(text), &mut extra);
        }
    }
    attrs.extend(extra);
    let events: Vec<Json> = meta
        .get("events")
        .and_then(Json::as_array)
        .map_or_default(|ev| {
            ev.iter()
                .map(|e| {
                    let attrs: Vec<Json> = e
                        .get("attributes")
                        .and_then(Json::as_object)
                        .map_or_default(|a| a.iter().map(|(k, v)| kv(k, v)).collect());
                    json!({
                        "timeUnixNano": e.get("time").and_then(Json::as_u64).unwrap_or(0).to_string(),
                        "name": e.get("name").cloned().unwrap_or(json!("")),
                        "attributes": attrs,
                    })
                })
                .collect()
        });
    let mut span = json!({
        "traceId": to_hex(&r.trace_id),
        "spanId": to_hex(&r.span_id),
        "name": r.name,
        "kind": r.span_kind,
        "startTimeUnixNano": r.start.to_string(),
        "endTimeUnixNano": r.end.to_string(),
        "attributes": attrs,
        "status": {"code": r.status},
    });
    if let Json::Object(o) = &mut span {
        if r.parent_id != [0; 8] {
            o.insert("parentSpanId".into(), json!(to_hex(&r.parent_id)));
        }
        if !events.is_empty() {
            o.insert("events".into(), Json::Array(events));
        }
        if let Some(m) = meta.get("status_message").and_then(Json::as_str)
            && let Some(Json::Object(st)) = o.get_mut("status")
        {
            st.insert("message".into(), json!(m));
        }
    }
    span
}

fn json_text(v: &Json) -> String {
    match v {
        Json::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// The `GenAI` semantic-convention JSON text of content items (a message, a tool
/// definition, or the parts of a system item), by item allocation. Bounded; starts over
/// when full.
#[derive(Default)]
pub struct SemconvCache {
    map: HashMap<usize, (Arc<[u8]>, Arc<str>)>,
    bytes: usize,
}

/// Bytes a [`SemconvCache`] keeps.
const SEMCONV_CACHE_BYTES: usize = 2 << 20;

impl SemconvCache {
    fn get(&mut self, item: &Arc<[u8]>) -> Arc<str> {
        let ptr = item.as_ptr() as usize;
        if let Some((_, t)) = self.map.get(&ptr) {
            return Arc::clone(t);
        }
        let v = clean_item(item);
        let out = match item_tag(item) {
            "system" => Json::Array(
                v.get("parts")
                    .and_then(Json::as_array)
                    .map_or_else(Vec::new, |p| p.iter().map(semconv_part).collect()),
            ),
            "tool_def" => {
                let mut d = v;
                if let Json::Object(o) = &mut d {
                    o.insert("type".into(), json!("function"));
                }
                d
            }
            _ => semconv_message(&v),
        };
        let t: Arc<str> = out.to_string().into();
        if self.bytes + t.len() + item.len() > SEMCONV_CACHE_BYTES {
            self.map.clear();
            self.bytes = 0;
        }
        self.bytes += t.len() + item.len();
        self.map.insert(ptr, (Arc::clone(item), Arc::clone(&t)));
        t
    }
}

#[cfg(test)]
mod batch_bytes_tests {
    use std::sync::Arc;

    use qulight_store::SpanRecord;
    use qulight_store::engine::SharedSpan;
    use qulight_store::record::canonical;
    use serde_json::json;

    use super::{Exporter, Format};

    #[test]
    fn long_context_spans_are_written_before_256_pile_up() {
        // 1,000 messages of 1 KB, shared by every span: 1 MB written out per span.
        let items: Vec<Arc<[u8]>> = (0..1_000)
            .map(|i| {
                let text = format!("{i} {}", "x".repeat(1_000));
                Arc::from(canonical(&json!({
                    "t": "in", "role": "user", "parts": [{"type": "text", "text": text}]
                })))
            })
            .collect();
        let mut out = Vec::new();
        let mut ex = Exporter::new(Format::Otlp, &mut out);
        out.clear();
        let mut peak = 0;
        for n in 0..16u64 {
            let rec = SpanRecord {
                trace_id: [1; 16],
                span_id: n.to_be_bytes(),
                kind: "llm".into(),
                ..SpanRecord::default()
            };
            ex.span(
                SharedSpan {
                    rec,
                    items: items.clone(),
                },
                &mut out,
            )
            .unwrap_or(());
            peak = peak.max(out.len());
            // The caller sends `out` on and clears it, as the export route does.
            out.clear();
        }
        assert!(peak > 0, "nothing written after 16 spans of 1 MB each");
        assert!(peak < 16 << 20, "one write of {peak} bytes");
    }
}
