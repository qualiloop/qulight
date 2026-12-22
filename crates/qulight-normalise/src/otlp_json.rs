//! Decoder for OTLP/JSON request bodies (`/v1/traces`, `/v1/logs`, `/v1/metrics`) into the
//! raw input types. Follows the OTLP JSON encoding (camelCase fields, hex ids, 64-bit ints
//! as strings) and also accepts the snake_case field names, numeric ints and enum names
//! that some exporters send. Pure: takes a string, returns values.

use serde_json::{Map, Value as Json};

use crate::Error;
use crate::input::Scope;
use crate::input::{
    Buckets, HistogramPoint, LogBatch, MetricBatch, MetricData, NumberPoint, RawEvent, RawLink,
    RawLogRecord, RawMetric, RawSpan, ResourceLogs, ResourceMetrics, ResourceSpans, ScopeLogs,
    ScopeMetrics, ScopeSpans, SpanKind, StatusCode, Temporality, TraceBatch,
};
use crate::value::{AnyValue, Attributes, KeyValue};

/// Parses an OTLP/JSON `ExportTraceServiceRequest`.
///
/// # Errors
/// When the text is not JSON or the top level is not an object.
pub fn parse_traces(text: &str) -> Result<TraceBatch, Error> {
    let root = parse_root(text)?;
    let resource_spans = arr(&root, "resourceSpans", "resource_spans")
        .iter()
        .map(|rs| ResourceSpans {
            resource: resource_attrs(rs),
            scope_spans: arr(rs, "scopeSpans", "scope_spans")
                .iter()
                .chain(arr(
                    rs,
                    "instrumentationLibrarySpans",
                    "instrumentation_library_spans",
                ))
                .map(|ss| ScopeSpans {
                    scope: scope(ss),
                    spans: arr(ss, "spans", "spans").iter().map(span).collect(),
                })
                .collect(),
        })
        .collect();
    Ok(TraceBatch { resource_spans })
}

/// Parses an OTLP/JSON `ExportLogsServiceRequest`.
///
/// # Errors
/// When the text is not JSON or the top level is not an object.
pub fn parse_logs(text: &str) -> Result<LogBatch, Error> {
    let root = parse_root(text)?;
    let resource_logs = arr(&root, "resourceLogs", "resource_logs")
        .iter()
        .map(|rl| ResourceLogs {
            resource: resource_attrs(rl),
            scope_logs: arr(rl, "scopeLogs", "scope_logs")
                .iter()
                .map(|sl| ScopeLogs {
                    scope: scope(sl),
                    log_records: arr(sl, "logRecords", "log_records")
                        .iter()
                        .map(log_record)
                        .collect(),
                })
                .collect(),
        })
        .collect();
    Ok(LogBatch { resource_logs })
}

/// Parses an OTLP/JSON `ExportMetricsServiceRequest`.
///
/// # Errors
/// When the text is not JSON or the top level is not an object.
pub fn parse_metrics(text: &str) -> Result<MetricBatch, Error> {
    let root = parse_root(text)?;
    let resource_metrics = arr(&root, "resourceMetrics", "resource_metrics")
        .iter()
        .map(|rm| ResourceMetrics {
            resource: resource_attrs(rm),
            scope_metrics: arr(rm, "scopeMetrics", "scope_metrics")
                .iter()
                .map(|sm| ScopeMetrics {
                    scope: scope(sm),
                    metrics: arr(sm, "metrics", "metrics").iter().map(metric).collect(),
                })
                .collect(),
        })
        .collect();
    Ok(MetricBatch { resource_metrics })
}

fn parse_root(text: &str) -> Result<Json, Error> {
    let v: Json = serde_json::from_str(text).map_err(|e| Error::Json(e.to_string()))?;
    if v.is_object() {
        Ok(v)
    } else {
        Err(Error::Shape("top level is not a JSON object".into()))
    }
}

static EMPTY: Vec<Json> = Vec::new();

fn field<'a>(o: &'a Json, camel: &str, snake: &str) -> Option<&'a Json> {
    o.get(camel)
        .or_else(|| o.get(snake))
        .filter(|v| !v.is_null())
}

fn arr<'a>(o: &'a Json, camel: &str, snake: &str) -> &'a Vec<Json> {
    field(o, camel, snake)
        .and_then(Json::as_array)
        .unwrap_or(&EMPTY)
}

fn string(o: &Json, camel: &str, snake: &str) -> String {
    match field(o, camel, snake) {
        Some(Json::String(s)) => s.clone(),
        Some(Json::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

/// Ids: OTLP/JSON says lowercase hex. Some exporters send base64 (the protobuf JSON
/// default); a 24 or 12 char base64 string of the right byte length is converted.
fn id(o: &Json, camel: &str, snake: &str, bytes: usize) -> String {
    let s = string(o, camel, snake);
    let hex_len = bytes * 2;
    if s.len() == hex_len && s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return s.to_ascii_lowercase();
    }
    if let Some(raw) = crate::base64::decode(&s).filter(|r| r.len() == bytes) {
        return crate::util::hex(&raw);
    }
    s
}

fn u64_field(o: &Json, camel: &str, snake: &str) -> u64 {
    match field(o, camel, snake) {
        Some(Json::Number(n)) => n
            .as_u64()
            .or_else(|| {
                n.as_f64()
                    .map(|f| AnyValue::Double(f).to_u64().unwrap_or(0))
            })
            .unwrap_or(0),
        Some(Json::String(s)) => AnyValue::Str(s.clone()).to_u64().unwrap_or(0),
        _ => 0,
    }
}

fn i64_field(o: &Json, camel: &str, snake: &str) -> Option<i64> {
    match field(o, camel, snake)? {
        Json::Number(n) => n.as_i64(),
        Json::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn f64_field(o: &Json, camel: &str, snake: &str) -> Option<f64> {
    match field(o, camel, snake)? {
        Json::Number(n) => n.as_f64(),
        Json::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn resource_attrs(o: &Json) -> Attributes {
    field(o, "resource", "resource").map_or_else(Attributes::new, attrs_of)
}

fn scope(o: &Json) -> Scope {
    let s = field(o, "scope", "scope")
        .or_else(|| field(o, "instrumentationLibrary", "instrumentation_library"));
    s.map_or_else(Scope::default, |s| Scope {
        name: string(s, "name", "name"),
        version: string(s, "version", "version"),
        attributes: attrs_of(s),
    })
}

fn attrs_of(o: &Json) -> Attributes {
    key_values(arr(o, "attributes", "attributes"))
}

fn key_values(list: &[Json]) -> Attributes {
    Attributes(
        list.iter()
            .filter_map(|kv| {
                let key = kv.get("key")?.as_str()?.to_owned();
                let value = kv.get("value").map_or(AnyValue::Empty, any_value);
                Some(KeyValue { key, value })
            })
            .collect(),
    )
}

/// Decodes one OTLP/JSON `AnyValue` object.
#[must_use]
pub fn any_value(v: &Json) -> AnyValue {
    let Some(o) = v.as_object() else {
        // Not wrapped: some exporters write bare JSON values.
        return AnyValue::from_json(v);
    };
    any_value_obj(o)
}

fn any_value_obj(o: &Map<String, Json>) -> AnyValue {
    let get = |camel: &str, snake: &str| o.get(camel).or_else(|| o.get(snake));
    if let Some(s) = get("stringValue", "string_value") {
        return AnyValue::Str(s.as_str().map_or_else(|| s.to_string(), str::to_owned));
    }
    if let Some(b) = get("boolValue", "bool_value") {
        return b
            .as_bool()
            .map_or_else(|| AnyValue::Str(b.to_string()), AnyValue::Bool);
    }
    if let Some(i) = get("intValue", "int_value") {
        return match i {
            Json::Number(n) => n.as_i64().map_or(AnyValue::Empty, AnyValue::Int),
            Json::String(s) => s
                .trim()
                .parse::<i64>()
                .map_or_else(|_| AnyValue::Str(s.clone()), AnyValue::Int),
            _ => AnyValue::Empty,
        };
    }
    if let Some(d) = get("doubleValue", "double_value") {
        return match d {
            Json::Number(n) => n.as_f64().map_or(AnyValue::Empty, AnyValue::Double),
            // proto3 JSON writes NaN and infinities as strings.
            Json::String(s) => s
                .trim()
                .parse::<f64>()
                .map_or_else(|_| AnyValue::Str(s.clone()), AnyValue::Double),
            _ => AnyValue::Empty,
        };
    }
    if let Some(b) = get("bytesValue", "bytes_value") {
        return b
            .as_str()
            .and_then(crate::base64::decode)
            .map_or(AnyValue::Empty, AnyValue::Bytes);
    }
    if let Some(a) = get("arrayValue", "array_value") {
        return AnyValue::Array(
            a.get("values")
                .and_then(Json::as_array)
                .map_or_default(|vals| vals.iter().map(any_value).collect()),
        );
    }
    if let Some(m) = get("kvlistValue", "kvlist_value") {
        return AnyValue::Map(
            m.get("values")
                .and_then(Json::as_array)
                .map_or_default(|vals| key_values(vals).0),
        );
    }
    AnyValue::Empty
}

fn span(s: &Json) -> RawSpan {
    let kind = match field(s, "kind", "kind") {
        Some(Json::Number(n)) => SpanKind::from_i64(n.as_i64().unwrap_or(0)),
        Some(Json::String(k)) => SpanKind::from_name(k),
        _ => SpanKind::Unspecified,
    };
    let (status_code, status_message) = field(s, "status", "status").map_or_else(
        || (StatusCode::Unset, String::new()),
        |st| {
            let code = match field(st, "code", "code") {
                Some(Json::Number(n)) => StatusCode::from_i64(n.as_i64().unwrap_or(0)),
                Some(Json::String(c)) => StatusCode::from_name(c),
                _ => StatusCode::Unset,
            };
            (code, string(st, "message", "message"))
        },
    );
    RawSpan {
        trace_id: id(s, "traceId", "trace_id", 16),
        span_id: id(s, "spanId", "span_id", 8),
        parent_span_id: id(s, "parentSpanId", "parent_span_id", 8),
        name: string(s, "name", "name"),
        kind,
        start_time_unix_nano: u64_field(s, "startTimeUnixNano", "start_time_unix_nano"),
        end_time_unix_nano: u64_field(s, "endTimeUnixNano", "end_time_unix_nano"),
        attributes: attrs_of(s),
        events: arr(s, "events", "events")
            .iter()
            .map(|e| RawEvent {
                name: string(e, "name", "name"),
                time_unix_nano: u64_field(e, "timeUnixNano", "time_unix_nano"),
                attributes: attrs_of(e),
            })
            .collect(),
        links: arr(s, "links", "links")
            .iter()
            .map(|l| RawLink {
                trace_id: id(l, "traceId", "trace_id", 16),
                span_id: id(l, "spanId", "span_id", 8),
                attributes: attrs_of(l),
            })
            .collect(),
        status_code,
        status_message,
    }
}

fn log_record(r: &Json) -> RawLogRecord {
    RawLogRecord {
        time_unix_nano: u64_field(r, "timeUnixNano", "time_unix_nano"),
        observed_time_unix_nano: u64_field(r, "observedTimeUnixNano", "observed_time_unix_nano"),
        severity_number: i64_field(r, "severityNumber", "severity_number")
            .and_then(|n| i32::try_from(n).ok())
            .unwrap_or(0),
        severity_text: string(r, "severityText", "severity_text"),
        event_name: string(r, "eventName", "event_name"),
        body: field(r, "body", "body").map(any_value),
        attributes: attrs_of(r),
        trace_id: id(r, "traceId", "trace_id", 16),
        span_id: id(r, "spanId", "span_id", 8),
    }
}

fn temporality(o: &Json) -> Temporality {
    match field(o, "aggregationTemporality", "aggregation_temporality") {
        Some(Json::Number(n)) => Temporality::from_i64(n.as_i64().unwrap_or(0)),
        Some(Json::String(s)) => Temporality::from_name(s),
        _ => Temporality::Unspecified,
    }
}

fn number_points(o: &Json) -> Vec<NumberPoint> {
    arr(o, "dataPoints", "data_points")
        .iter()
        .map(|p| NumberPoint {
            attributes: attrs_of(p),
            start_time_unix_nano: u64_field(p, "startTimeUnixNano", "start_time_unix_nano"),
            time_unix_nano: u64_field(p, "timeUnixNano", "time_unix_nano"),
            value: f64_field(p, "asDouble", "as_double")
                .or_else(|| f64_field(p, "asInt", "as_int"))
                .unwrap_or(0.0),
        })
        .collect()
}

fn u64_list(o: &Json, camel: &str, snake: &str) -> Vec<u64> {
    arr(o, camel, snake)
        .iter()
        .map(|v| match v {
            Json::Number(n) => n.as_u64().unwrap_or(0),
            Json::String(s) => s.trim().parse().unwrap_or(0),
            _ => 0,
        })
        .collect()
}

fn f64_list(o: &Json, camel: &str, snake: &str) -> Vec<f64> {
    arr(o, camel, snake)
        .iter()
        .map(|v| match v {
            Json::Number(n) => n.as_f64().unwrap_or(0.0),
            Json::String(s) => s.trim().parse().unwrap_or(0.0),
            _ => 0.0,
        })
        .collect()
}

fn small_int(o: &Json, camel: &str, snake: &str) -> i32 {
    i64_field(o, camel, snake)
        .and_then(|v| i32::try_from(v).ok())
        .unwrap_or(0)
}

fn buckets(p: &Json, exponential: bool) -> Buckets {
    if exponential {
        let side = |camel, snake| {
            field(p, camel, snake).map_or((0, Vec::new()), |b| {
                (
                    small_int(b, "offset", "offset"),
                    u64_list(b, "bucketCounts", "bucket_counts"),
                )
            })
        };
        let (positive_offset, positive) = side("positive", "positive");
        let (negative_offset, negative) = side("negative", "negative");
        return Buckets::Exponential {
            scale: small_int(p, "scale", "scale"),
            zero_count: u64_field(p, "zeroCount", "zero_count"),
            positive_offset,
            positive,
            negative_offset,
            negative,
        };
    }
    let counts = u64_list(p, "bucketCounts", "bucket_counts");
    if counts.is_empty() {
        return Buckets::None;
    }
    Buckets::Explicit {
        bounds: f64_list(p, "explicitBounds", "explicit_bounds"),
        counts,
    }
}

fn histogram_points(o: &Json, exponential: bool) -> Vec<HistogramPoint> {
    arr(o, "dataPoints", "data_points")
        .iter()
        .map(|p| HistogramPoint {
            attributes: attrs_of(p),
            start_time_unix_nano: u64_field(p, "startTimeUnixNano", "start_time_unix_nano"),
            time_unix_nano: u64_field(p, "timeUnixNano", "time_unix_nano"),
            count: u64_field(p, "count", "count"),
            sum: f64_field(p, "sum", "sum"),
            min: f64_field(p, "min", "min"),
            max: f64_field(p, "max", "max"),
            buckets: buckets(p, exponential),
        })
        .collect()
}

fn metric(m: &Json) -> RawMetric {
    let data = if let Some(s) = field(m, "sum", "sum") {
        MetricData::Sum {
            points: number_points(s),
            temporality: temporality(s),
            monotonic: field(s, "isMonotonic", "is_monotonic")
                .and_then(Json::as_bool)
                .unwrap_or(false),
        }
    } else if let Some(g) = field(m, "gauge", "gauge") {
        MetricData::Gauge {
            points: number_points(g),
        }
    } else if let Some(h) = field(m, "histogram", "histogram") {
        MetricData::Histogram {
            points: histogram_points(h, false),
            temporality: temporality(h),
        }
    } else if let Some(h) = field(m, "exponentialHistogram", "exponential_histogram") {
        MetricData::Histogram {
            points: histogram_points(h, true),
            temporality: temporality(h),
        }
    } else {
        MetricData::Other
    };
    RawMetric {
        name: string(m, "name", "name"),
        unit: string(m, "unit", "unit"),
        description: string(m, "description", "description"),
        data,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_values_and_ids() {
        let t = r#"{"resourceSpans":[{"resource":{"attributes":[{"key":"service.name","value":{"stringValue":"x"}}]},
          "scopeSpans":[{"scope":{"name":"ai"},"spans":[{"traceId":"S/kvNXezTaajzpKdDg5HNg==","spanId":"00F067AA0BA902B7",
          "name":"n","kind":"SPAN_KIND_CLIENT","startTimeUnixNano":"5","endTimeUnixNano":7,
          "attributes":[{"key":"i","value":{"intValue":"12"}},{"key":"d","value":{"doubleValue":"NaN"}},
          {"key":"m","value":{"kvlistValue":{"values":[{"key":"a","value":{"boolValue":true}}]}}}],
          "status":{"code":2,"message":"boom"}}]}]}]}"#;
        let b = parse_traces(t).unwrap();
        let rs = &b.resource_spans[0];
        assert_eq!(rs.resource.first_text(&["service.name"]).unwrap(), "x");
        let s = &rs.scope_spans[0].spans[0];
        assert_eq!(s.trace_id, "4bf92f3577b34da6a3ce929d0e0e4736");
        assert_eq!(s.span_id, "00f067aa0ba902b7");
        assert_eq!(s.kind, SpanKind::Client);
        assert_eq!(s.start_time_unix_nano, 5);
        assert_eq!(s.end_time_unix_nano, 7);
        assert_eq!(s.attributes.first_u64(&["i"]), Some(12));
        assert!(matches!(s.attributes.get("d"), Some(AnyValue::Double(d)) if d.is_nan()));
        assert_eq!(s.status_code, StatusCode::Error);
    }

    #[test]
    fn rejects_non_objects() {
        assert!(parse_traces("[]").is_err());
        assert!(parse_logs("not json").is_err());
    }
}
