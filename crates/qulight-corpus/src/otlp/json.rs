//! OTLP/JSON encoding, as specified in <https://opentelemetry.io/docs/specs/otlp/#json-protobuf-encoding>:
//! lowerCamelCase field names, trace and span ids as lowercase hex, enums as integers, 64-bit
//! integers as decimal strings, `bytesValue` as base64, default values left out.

use base64::Engine as _;
use serde_json::{Map, Value as J, json};

use super::{
    AnyValue, ExportLogsServiceRequest, ExportMetricsServiceRequest, ExportTraceServiceRequest,
    HistogramDataPoint, InstrumentationScope, KeyValue, LogRecord, Metric, MetricData,
    NumberDataPoint, NumberValue, Resource, Span, Value,
};
use crate::rng::hex;

/// OTLP/JSON of a trace export request.
#[must_use]
pub fn traces(req: &ExportTraceServiceRequest) -> J {
    let rs: Vec<J> = req
        .resource_spans
        .iter()
        .map(|r| {
            let mut m = Map::new();
            put_resource(&mut m, r.resource.as_ref());
            let scopes: Vec<J> = r
                .scope_spans
                .iter()
                .map(|s| {
                    let mut sm = Map::new();
                    put_scope(&mut sm, s.scope.as_ref());
                    sm.insert("spans".into(), J::Array(s.spans.iter().map(span).collect()));
                    put_str(&mut sm, "schemaUrl", &s.schema_url);
                    J::Object(sm)
                })
                .collect();
            m.insert("scopeSpans".into(), J::Array(scopes));
            put_str(&mut m, "schemaUrl", &r.schema_url);
            J::Object(m)
        })
        .collect();
    json!({ "resourceSpans": rs })
}

/// OTLP/JSON of a logs export request.
#[must_use]
pub fn logs(req: &ExportLogsServiceRequest) -> J {
    let rl: Vec<J> = req
        .resource_logs
        .iter()
        .map(|r| {
            let mut m = Map::new();
            put_resource(&mut m, r.resource.as_ref());
            let scopes: Vec<J> = r
                .scope_logs
                .iter()
                .map(|s| {
                    let mut sm = Map::new();
                    put_scope(&mut sm, s.scope.as_ref());
                    sm.insert(
                        "logRecords".into(),
                        J::Array(s.log_records.iter().map(log_record).collect()),
                    );
                    put_str(&mut sm, "schemaUrl", &s.schema_url);
                    J::Object(sm)
                })
                .collect();
            m.insert("scopeLogs".into(), J::Array(scopes));
            put_str(&mut m, "schemaUrl", &r.schema_url);
            J::Object(m)
        })
        .collect();
    json!({ "resourceLogs": rl })
}

/// OTLP/JSON of a metrics export request.
#[must_use]
pub fn metrics(req: &ExportMetricsServiceRequest) -> J {
    let rm: Vec<J> = req
        .resource_metrics
        .iter()
        .map(|r| {
            let mut m = Map::new();
            put_resource(&mut m, r.resource.as_ref());
            let scopes: Vec<J> = r
                .scope_metrics
                .iter()
                .map(|s| {
                    let mut sm = Map::new();
                    put_scope(&mut sm, s.scope.as_ref());
                    sm.insert(
                        "metrics".into(),
                        J::Array(s.metrics.iter().map(metric).collect()),
                    );
                    put_str(&mut sm, "schemaUrl", &s.schema_url);
                    J::Object(sm)
                })
                .collect();
            m.insert("scopeMetrics".into(), J::Array(scopes));
            put_str(&mut m, "schemaUrl", &r.schema_url);
            J::Object(m)
        })
        .collect();
    json!({ "resourceMetrics": rm })
}

/// OTLP/JSON of one `AnyValue`.
#[must_use]
pub fn any_value(v: &AnyValue) -> J {
    match &v.value {
        None => J::Object(Map::new()),
        Some(Value::StringValue(s)) => json!({ "stringValue": s }),
        Some(Value::BoolValue(b)) => json!({ "boolValue": b }),
        Some(Value::IntValue(i)) => json!({ "intValue": i.to_string() }),
        Some(Value::DoubleValue(d)) => json!({ "doubleValue": num(*d) }),
        Some(Value::ArrayValue(a)) => {
            json!({ "arrayValue": { "values": a.values.iter().map(any_value).collect::<Vec<_>>() } })
        }
        Some(Value::KvlistValue(l)) => {
            json!({ "kvlistValue": { "values": key_values(&l.values) } })
        }
        Some(Value::BytesValue(b)) => {
            json!({ "bytesValue": base64::engine::general_purpose::STANDARD.encode(b) })
        }
    }
}

fn num(d: f64) -> J {
    serde_json::Number::from_f64(d).map_or(J::Null, J::Number)
}

fn key_values(kvs: &[KeyValue]) -> J {
    J::Array(
        kvs.iter()
            .map(|kv| {
                json!({
                    "key": kv.key,
                    "value": kv.value.as_ref().map_or(J::Object(Map::new()), any_value),
                })
            })
            .collect(),
    )
}

fn put_str(m: &mut Map<String, J>, key: &str, v: &str) {
    if !v.is_empty() {
        m.insert(key.into(), J::String(v.to_owned()));
    }
}

fn put_attrs(m: &mut Map<String, J>, kvs: &[KeyValue]) {
    if !kvs.is_empty() {
        m.insert("attributes".into(), key_values(kvs));
    }
}

fn put_u64(m: &mut Map<String, J>, key: &str, v: u64) {
    if v != 0 {
        m.insert(key.into(), J::String(v.to_string()));
    }
}

fn put_resource(m: &mut Map<String, J>, r: Option<&Resource>) {
    if let Some(r) = r {
        let mut rm = Map::new();
        put_attrs(&mut rm, &r.attributes);
        m.insert("resource".into(), J::Object(rm));
    }
}

fn put_scope(m: &mut Map<String, J>, s: Option<&InstrumentationScope>) {
    if let Some(s) = s {
        let mut sm = Map::new();
        put_str(&mut sm, "name", &s.name);
        put_str(&mut sm, "version", &s.version);
        put_attrs(&mut sm, &s.attributes);
        m.insert("scope".into(), J::Object(sm));
    }
}

fn span(s: &Span) -> J {
    let mut m = Map::new();
    put_str(&mut m, "traceId", &hex(&s.trace_id));
    put_str(&mut m, "spanId", &hex(&s.span_id));
    put_str(&mut m, "traceState", &s.trace_state);
    put_str(&mut m, "parentSpanId", &hex(&s.parent_span_id));
    if s.flags != 0 {
        m.insert("flags".into(), J::from(s.flags));
    }
    put_str(&mut m, "name", &s.name);
    if s.kind != 0 {
        m.insert("kind".into(), J::from(s.kind));
    }
    put_u64(&mut m, "startTimeUnixNano", s.start_time_unix_nano);
    put_u64(&mut m, "endTimeUnixNano", s.end_time_unix_nano);
    put_attrs(&mut m, &s.attributes);
    if s.dropped_attributes_count != 0 {
        m.insert(
            "droppedAttributesCount".into(),
            J::from(s.dropped_attributes_count),
        );
    }
    if !s.events.is_empty() {
        let events: Vec<J> = s
            .events
            .iter()
            .map(|e| {
                let mut em = Map::new();
                put_u64(&mut em, "timeUnixNano", e.time_unix_nano);
                put_str(&mut em, "name", &e.name);
                put_attrs(&mut em, &e.attributes);
                J::Object(em)
            })
            .collect();
        m.insert("events".into(), J::Array(events));
    }
    if !s.links.is_empty() {
        let links: Vec<J> = s
            .links
            .iter()
            .map(|l| {
                let mut lm = Map::new();
                put_str(&mut lm, "traceId", &hex(&l.trace_id));
                put_str(&mut lm, "spanId", &hex(&l.span_id));
                put_attrs(&mut lm, &l.attributes);
                J::Object(lm)
            })
            .collect();
        m.insert("links".into(), J::Array(links));
    }
    if let Some(st) = &s.status {
        let mut sm = Map::new();
        put_str(&mut sm, "message", &st.message);
        if st.code != 0 {
            sm.insert("code".into(), J::from(st.code));
        }
        m.insert("status".into(), J::Object(sm));
    }
    J::Object(m)
}

fn log_record(r: &LogRecord) -> J {
    let mut m = Map::new();
    put_u64(&mut m, "timeUnixNano", r.time_unix_nano);
    put_u64(&mut m, "observedTimeUnixNano", r.observed_time_unix_nano);
    if r.severity_number != 0 {
        m.insert("severityNumber".into(), J::from(r.severity_number));
    }
    put_str(&mut m, "severityText", &r.severity_text);
    put_str(&mut m, "eventName", &r.event_name);
    if let Some(b) = &r.body {
        m.insert("body".into(), any_value(b));
    }
    put_attrs(&mut m, &r.attributes);
    if r.flags != 0 {
        m.insert("flags".into(), J::from(r.flags));
    }
    put_str(&mut m, "traceId", &hex(&r.trace_id));
    put_str(&mut m, "spanId", &hex(&r.span_id));
    J::Object(m)
}

fn metric(mt: &Metric) -> J {
    let mut m = Map::new();
    put_str(&mut m, "name", &mt.name);
    put_str(&mut m, "description", &mt.description);
    put_str(&mut m, "unit", &mt.unit);
    match &mt.data {
        Some(MetricData::Gauge(g)) => {
            m.insert(
                "gauge".into(),
                json!({ "dataPoints": g.data_points.iter().map(number_point).collect::<Vec<_>>() }),
            );
        }
        Some(MetricData::Sum(s)) => {
            let mut sm = Map::new();
            sm.insert(
                "dataPoints".into(),
                J::Array(s.data_points.iter().map(number_point).collect()),
            );
            if s.aggregation_temporality != 0 {
                sm.insert(
                    "aggregationTemporality".into(),
                    J::from(s.aggregation_temporality),
                );
            }
            if s.is_monotonic {
                sm.insert("isMonotonic".into(), J::Bool(true));
            }
            m.insert("sum".into(), J::Object(sm));
        }
        Some(MetricData::Histogram(h)) => {
            let mut hm = Map::new();
            hm.insert(
                "dataPoints".into(),
                J::Array(h.data_points.iter().map(histogram_point).collect()),
            );
            if h.aggregation_temporality != 0 {
                hm.insert(
                    "aggregationTemporality".into(),
                    J::from(h.aggregation_temporality),
                );
            }
            m.insert("histogram".into(), J::Object(hm));
        }
        None => {}
    }
    J::Object(m)
}

fn number_point(p: &NumberDataPoint) -> J {
    let mut m = Map::new();
    put_attrs(&mut m, &p.attributes);
    put_u64(&mut m, "startTimeUnixNano", p.start_time_unix_nano);
    put_u64(&mut m, "timeUnixNano", p.time_unix_nano);
    match p.value {
        Some(NumberValue::AsDouble(d)) => {
            m.insert("asDouble".into(), num(d));
        }
        Some(NumberValue::AsInt(i)) => {
            m.insert("asInt".into(), J::String(i.to_string()));
        }
        None => {}
    }
    J::Object(m)
}

fn histogram_point(p: &HistogramDataPoint) -> J {
    let mut m = Map::new();
    put_attrs(&mut m, &p.attributes);
    put_u64(&mut m, "startTimeUnixNano", p.start_time_unix_nano);
    put_u64(&mut m, "timeUnixNano", p.time_unix_nano);
    m.insert("count".into(), J::String(p.count.to_string()));
    if let Some(s) = p.sum {
        m.insert("sum".into(), num(s));
    }
    m.insert(
        "bucketCounts".into(),
        J::Array(
            p.bucket_counts
                .iter()
                .map(|c| J::String(c.to_string()))
                .collect(),
        ),
    );
    m.insert(
        "explicitBounds".into(),
        J::Array(p.explicit_bounds.iter().map(|b| num(*b)).collect()),
    );
    if let Some(v) = p.min {
        m.insert("min".into(), num(v));
    }
    if let Some(v) = p.max {
        m.insert("max".into(), num(v));
    }
    J::Object(m)
}
