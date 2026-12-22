//! OTLP/HTTP JSON encoding: ids, attribute values, spans, log records and the request
//! envelopes for `/v1/traces` and `/v1/logs`.
//!
//! The JSON mapping follows the OTLP spec: ids are lowercase hex, 64-bit integers and
//! nanosecond timestamps are strings, enums are numbers.

use serde_json::{Map, Value, json};

/// OTLP `SpanKind` values used here.
pub const SPAN_KIND_INTERNAL: u8 = 1;
/// A call to a remote model API.
pub const SPAN_KIND_CLIENT: u8 = 3;

/// OTLP `Status.code` for an error.
pub const STATUS_ERROR: u8 = 2;

/// OTLP severity numbers.
pub const SEVERITY_INFO: u8 = 9;
/// OTLP severity number for errors.
pub const SEVERITY_ERROR: u8 = 17;

/// 64-bit FNV-1a over the parts, with a separator byte between parts.
///
/// Ids must be the same in every hook process for the same session, turn or tool call, and
/// across program versions, so this cannot use `std`'s hasher (its output may change).
fn fnv64(seed: u64, parts: &[&str]) -> u64 {
    const PRIME: u64 = 0x0100_0000_01b3;
    let mut hash = seed;
    for part in parts {
        for byte in part.bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(PRIME);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(PRIME);
    }
    // Finaliser (from SplitMix64) so similar inputs give unrelated ids.
    hash ^= hash >> 30;
    hash = hash.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    hash ^= hash >> 27;
    hash = hash.wrapping_mul(0x94d0_49bb_1331_11eb);
    hash ^= hash >> 31;
    if hash == 0 { 1 } else { hash }
}

const SEED_A: u64 = 0xcbf2_9ce4_8422_2325;
const SEED_B: u64 = 0x8422_2325_cbf2_9ce4;

/// A 128-bit trace id derived from the parts, as 32 hex characters.
#[must_use]
pub fn trace_id(parts: &[&str]) -> String {
    format!("{:016x}{:016x}", fnv64(SEED_A, parts), fnv64(SEED_B, parts))
}

/// A 64-bit span id derived from the parts, as 16 hex characters.
#[must_use]
pub fn span_id(parts: &[&str]) -> String {
    format!("{:016x}", fnv64(SEED_A, parts))
}

/// Converts a JSON value into an OTLP `AnyValue` (JSON mapping).
///
/// Objects become `kvlistValue` and arrays `arrayValue`, so structured content stays
/// structured, as the newest `gen_ai` conventions ask (no JSON strings).
#[must_use]
pub fn any_value(value: &Value) -> Value {
    match value {
        Value::Null => json!({}),
        Value::Bool(b) => json!({ "boolValue": b }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                json!({ "intValue": i.to_string() })
            } else if let Some(f) = n.as_f64() {
                json!({ "doubleValue": f })
            } else {
                json!({ "stringValue": n.to_string() })
            }
        }
        Value::String(s) => json!({ "stringValue": s }),
        Value::Array(items) => {
            json!({ "arrayValue": { "values": items.iter().map(any_value).collect::<Vec<_>>() } })
        }
        Value::Object(map) => json!({ "kvlistValue": { "values": key_values(map) } }),
    }
}

/// Converts a JSON object into a list of OTLP `KeyValue`, skipping nulls.
#[must_use]
pub fn key_values(map: &Map<String, Value>) -> Vec<Value> {
    map.iter()
        .filter(|(_, v)| !v.is_null())
        .map(|(k, v)| json!({ "key": k, "value": any_value(v) }))
        .collect()
}

/// An attribute list under construction. Keeps insertion order and skips empty values.
#[derive(Debug, Default, Clone)]
pub struct Attrs(Map<String, Value>);

impl Attrs {
    /// An empty list.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets a string attribute when the value is present and not empty.
    pub fn str(&mut self, key: &str, value: Option<&str>) -> &mut Self {
        if let Some(v) = value.filter(|v| !v.is_empty()) {
            self.0.insert(key.to_owned(), Value::String(v.to_owned()));
        }
        self
    }

    /// Sets an integer attribute when present.
    pub fn int(&mut self, key: &str, value: Option<u64>) -> &mut Self {
        if let Some(v) = value {
            self.0.insert(key.to_owned(), Value::from(v));
        }
        self
    }

    /// Sets a boolean attribute.
    pub fn bool(&mut self, key: &str, value: bool) -> &mut Self {
        self.0.insert(key.to_owned(), Value::Bool(value));
        self
    }

    /// Sets a structured attribute when present and not null.
    pub fn value(&mut self, key: &str, value: Option<Value>) -> &mut Self {
        if let Some(v) = value.filter(|v| !v.is_null()) {
            self.0.insert(key.to_owned(), v);
        }
        self
    }

    /// Sets a floating-point attribute when present and finite.
    pub fn float(&mut self, key: &str, value: Option<f64>) -> &mut Self {
        if let Some(v) = value.and_then(serde_json::Number::from_f64) {
            self.0.insert(key.to_owned(), Value::Number(v));
        }
        self
    }

    /// The attributes as an OTLP `KeyValue` list (JSON mapping).
    #[must_use]
    pub fn to_otlp(&self) -> Vec<Value> {
        key_values(&self.0)
    }

    /// The value set for `key`, if any.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.0.get(key)
    }
}

/// One finished span.
#[derive(Debug, Clone)]
#[allow(
    clippy::struct_field_names,
    reason = "named after the OTLP span fields"
)]
pub struct Span {
    /// 32 hex characters.
    pub trace_id: String,
    /// 16 hex characters.
    pub span_id: String,
    /// The parent's span id; none for a root span.
    pub parent_span_id: Option<String>,
    /// Span name, such as `chat claude-sonnet-4-5`.
    pub name: String,
    /// OTLP `SpanKind` number.
    pub kind: u8,
    /// Start, in nanoseconds since the Unix epoch.
    pub start_ns: u64,
    /// End, in nanoseconds since the Unix epoch; never sent earlier than the start.
    pub end_ns: u64,
    /// Span attributes.
    pub attrs: Attrs,
    /// Error message; sets the span status to error.
    pub error: Option<String>,
}

impl Span {
    fn to_otlp(&self) -> Value {
        let mut span = json!({
            "traceId": self.trace_id,
            "spanId": self.span_id,
            "name": self.name,
            "kind": self.kind,
            "startTimeUnixNano": self.start_ns.to_string(),
            "endTimeUnixNano": self.end_ns.max(self.start_ns).to_string(),
            "attributes": self.attrs.to_otlp(),
        });
        if let Some(parent) = &self.parent_span_id {
            span["parentSpanId"] = Value::String(parent.clone());
        }
        if let Some(message) = &self.error {
            span["status"] = json!({ "code": STATUS_ERROR, "message": message });
        }
        span
    }
}

/// One log record (an OpenTelemetry event).
#[derive(Debug, Clone)]
pub struct LogRecord {
    /// Event time, in nanoseconds since the Unix epoch.
    pub time_ns: u64,
    /// OTLP `eventName`.
    pub event_name: String,
    /// OTLP severity number.
    pub severity: u8,
    /// Record body; objects stay structured.
    pub body: Value,
    /// Record attributes.
    pub attrs: Attrs,
    /// Trace of the span this record belongs to.
    pub trace_id: Option<String>,
    /// Span this record belongs to.
    pub span_id: Option<String>,
}

impl LogRecord {
    fn to_otlp(&self) -> Value {
        let mut record = json!({
            "timeUnixNano": self.time_ns.to_string(),
            "observedTimeUnixNano": self.time_ns.to_string(),
            "severityNumber": self.severity,
            "severityText": if self.severity >= SEVERITY_ERROR { "ERROR" } else { "INFO" },
            "eventName": self.event_name,
            "body": any_value(&self.body),
            "attributes": self.attrs.to_otlp(),
        });
        if let Some(trace) = &self.trace_id {
            record["traceId"] = Value::String(trace.clone());
        }
        if let Some(span) = &self.span_id {
            record["spanId"] = Value::String(span.clone());
        }
        record
    }
}

/// Instrumentation scope of the `qulight hook` command.
pub const SCOPE_HOOK: &str = "qulight.hook";

fn scope(name: &str) -> Value {
    json!({ "name": name, "version": crate::VERSION })
}

/// The `ExportTraceServiceRequest` body for the spans, under the hook's scope.
#[must_use]
pub fn traces_request(resource: &Attrs, spans: &[Span]) -> Value {
    traces_request_in(SCOPE_HOOK, resource, spans)
}

/// The `ExportTraceServiceRequest` body for the spans, under the named scope.
#[must_use]
pub fn traces_request_in(scope_name: &str, resource: &Attrs, spans: &[Span]) -> Value {
    json!({
        "resourceSpans": [{
            "resource": { "attributes": resource.to_otlp() },
            "scopeSpans": [{
                "scope": scope(scope_name),
                "spans": spans.iter().map(Span::to_otlp).collect::<Vec<_>>(),
            }],
        }],
    })
}

/// The `ExportLogsServiceRequest` body for the records, under the hook's scope.
#[must_use]
pub fn logs_request(resource: &Attrs, records: &[LogRecord]) -> Value {
    logs_request_in(SCOPE_HOOK, resource, records)
}

/// The `ExportLogsServiceRequest` body for the records, under the named scope.
#[must_use]
pub fn logs_request_in(scope_name: &str, resource: &Attrs, records: &[LogRecord]) -> Value {
    json!({
        "resourceLogs": [{
            "resource": { "attributes": resource.to_otlp() },
            "scopeLogs": [{
                "scope": scope(scope_name),
                "logRecords": records.iter().map(LogRecord::to_otlp).collect::<Vec<_>>(),
            }],
        }],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_stable_and_well_formed() {
        let a = trace_id(&["claude-code", "s1", "t1"]);
        assert_eq!(a, trace_id(&["claude-code", "s1", "t1"]));
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, trace_id(&["claude-code", "s1t1"]));
        assert_ne!(a, trace_id(&["claude-code", "s1", "t2"]));
        let s = span_id(&["x"]);
        assert_eq!(s.len(), 16);
        assert_ne!(s, "0000000000000000");
    }

    #[test]
    fn any_value_keeps_structure() {
        let v = any_value(&json!({"a": [1, "x", true, 1.5], "b": null}));
        assert_eq!(
            v,
            json!({"kvlistValue": {"values": [
                {"key": "a", "value": {"arrayValue": {"values": [
                    {"intValue": "1"}, {"stringValue": "x"}, {"boolValue": true}, {"doubleValue": 1.5}
                ]}}}
            ]}})
        );
    }

    #[test]
    fn attrs_skip_empty_values() {
        let mut a = Attrs::new();
        a.str("x", Some(""))
            .str("y", None)
            .str("z", Some("v"))
            .value("n", Some(Value::Null));
        assert_eq!(
            a.to_otlp(),
            vec![json!({"key": "z", "value": {"stringValue": "v"}})]
        );
    }

    #[test]
    fn span_status_and_parent() {
        let span = Span {
            trace_id: trace_id(&["t"]),
            span_id: span_id(&["s"]),
            parent_span_id: Some(span_id(&["p"])),
            name: "execute_tool Bash".into(),
            kind: SPAN_KIND_INTERNAL,
            start_ns: 10,
            end_ns: 5,
            attrs: Attrs::new(),
            error: Some("boom".into()),
        };
        let v = span.to_otlp();
        assert_eq!(v["status"]["code"], 2);
        assert_eq!(v["endTimeUnixNano"], "10", "end is never before start");
        assert_eq!(v["parentSpanId"], span_id(&["p"]));
    }
}
