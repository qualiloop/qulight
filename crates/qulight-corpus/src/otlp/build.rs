//! Small builders that keep the source renderers short.

use serde_json::Value as J;

use super::{
    AnyValue, ArrayValue, ExportLogsServiceRequest, ExportMetricsServiceRequest,
    ExportTraceServiceRequest, Gauge, Histogram, HistogramDataPoint, InstrumentationScope,
    KeyValue, KeyValueList, LogRecord, Metric, MetricData, NumberDataPoint, NumberValue, Resource,
    ResourceLogs, ResourceMetrics, ResourceSpans, ScopeLogs, ScopeMetrics, ScopeSpans, Span,
    SpanEvent, Status, Sum, Value, status_code,
};

/// String value.
pub fn s(v: impl Into<String>) -> AnyValue {
    AnyValue {
        value: Some(Value::StringValue(v.into())),
    }
}

/// Integer value.
#[must_use]
pub fn int(v: i64) -> AnyValue {
    AnyValue {
        value: Some(Value::IntValue(v)),
    }
}

/// Integer value from an unsigned count (saturates at `i64::MAX`).
#[must_use]
pub fn uint(v: u64) -> AnyValue {
    int(i64::try_from(v).unwrap_or(i64::MAX))
}

/// Double value.
#[must_use]
pub fn dbl(v: f64) -> AnyValue {
    AnyValue {
        value: Some(Value::DoubleValue(v)),
    }
}

/// Boolean value.
#[must_use]
pub fn boolean(v: bool) -> AnyValue {
    AnyValue {
        value: Some(Value::BoolValue(v)),
    }
}

/// Bytes value.
#[must_use]
pub fn bytes(v: Vec<u8>) -> AnyValue {
    AnyValue {
        value: Some(Value::BytesValue(v)),
    }
}

/// Array value.
#[must_use]
pub fn array(values: Vec<AnyValue>) -> AnyValue {
    AnyValue {
        value: Some(Value::ArrayValue(ArrayValue { values })),
    }
}

/// Array of strings.
pub fn str_array<S: AsRef<str>>(values: &[S]) -> AnyValue {
    array(values.iter().map(|v| s(v.as_ref())).collect())
}

/// Map value.
#[must_use]
pub fn kvlist(values: Vec<KeyValue>) -> AnyValue {
    AnyValue {
        value: Some(Value::KvlistValue(KeyValueList { values })),
    }
}

/// One key/value pair.
pub fn kv(key: impl Into<String>, value: AnyValue) -> KeyValue {
    KeyValue {
        key: key.into(),
        value: Some(value),
    }
}

/// Structured `AnyValue` from JSON: objects become `kvlistValue`, arrays `arrayValue`,
/// whole numbers `intValue`. This is the genai v0.1.0 encoding of message attributes.
#[must_use]
pub fn from_json(v: &J) -> AnyValue {
    match v {
        J::Null => AnyValue { value: None },
        J::Bool(b) => boolean(*b),
        J::Number(n) => n
            .as_i64()
            .map_or_else(|| dbl(n.as_f64().unwrap_or(0.0)), int),
        J::String(x) => s(x.clone()),
        J::Array(a) => array(a.iter().map(from_json).collect()),
        J::Object(o) => kvlist(o.iter().map(|(k, v)| kv(k.clone(), from_json(v))).collect()),
    }
}

/// Compact JSON text of a value.
#[must_use]
pub fn json_text(v: &J) -> String {
    v.to_string()
}

/// An attribute list builder.
#[derive(Debug, Default, Clone)]
pub struct Attrs(pub Vec<KeyValue>);

impl Attrs {
    /// Empty list.
    #[must_use]
    pub fn new() -> Self {
        Self(Vec::new())
    }

    /// Add a string attribute.
    pub fn str(&mut self, k: &str, v: impl Into<String>) -> &mut Self {
        self.0.push(kv(k, s(v)));
        self
    }

    /// Add a string attribute when `v` is set.
    pub fn opt_str(&mut self, k: &str, v: Option<&str>) -> &mut Self {
        if let Some(v) = v {
            self.str(k, v);
        }
        self
    }

    /// Add an integer attribute.
    pub fn int(&mut self, k: &str, v: u64) -> &mut Self {
        self.0.push(kv(k, uint(v)));
        self
    }

    /// Add a signed integer attribute.
    pub fn sint(&mut self, k: &str, v: i64) -> &mut Self {
        self.0.push(kv(k, int(v)));
        self
    }

    /// Add a double attribute.
    pub fn dbl(&mut self, k: &str, v: f64) -> &mut Self {
        self.0.push(kv(k, dbl(v)));
        self
    }

    /// Add a boolean attribute.
    pub fn bool(&mut self, k: &str, v: bool) -> &mut Self {
        self.0.push(kv(k, boolean(v)));
        self
    }

    /// Add any value.
    pub fn any(&mut self, k: &str, v: AnyValue) -> &mut Self {
        self.0.push(kv(k, v));
        self
    }

    /// Add a JSON value as a JSON string attribute.
    pub fn json(&mut self, k: &str, v: &J) -> &mut Self {
        self.str(k, json_text(v))
    }

    /// Add a string array attribute.
    pub fn strs<S: AsRef<str>>(&mut self, k: &str, v: &[S]) -> &mut Self {
        self.0.push(kv(k, str_array(v)));
        self
    }

    /// Append all pairs of another list.
    pub fn extend(&mut self, other: &[KeyValue]) -> &mut Self {
        self.0.extend_from_slice(other);
        self
    }

    /// The finished list.
    #[must_use]
    pub fn done(&mut self) -> Vec<KeyValue> {
        std::mem::take(&mut self.0)
    }
}

/// A span builder.
#[derive(Debug, Clone)]
pub struct SpanB(Span);

impl SpanB {
    /// Start a span. `parent` empty means root.
    #[must_use]
    pub fn new(trace_id: &[u8], span_id: &[u8], parent: &[u8], name: &str, kind: i32) -> Self {
        Self(Span {
            trace_id: trace_id.to_vec(),
            span_id: span_id.to_vec(),
            parent_span_id: parent.to_vec(),
            name: name.to_owned(),
            kind,
            flags: 0x100 | 1,
            ..Span::default()
        })
    }

    /// Start and end time.
    #[must_use]
    pub fn time(mut self, start_ns: u64, end_ns: u64) -> Self {
        self.0.start_time_unix_nano = start_ns;
        self.0.end_time_unix_nano = end_ns;
        self
    }

    /// Set the attributes.
    #[must_use]
    pub fn attrs(mut self, attrs: Vec<KeyValue>) -> Self {
        self.0.attributes = attrs;
        self
    }

    /// Add a span event.
    #[must_use]
    pub fn event(mut self, time_ns: u64, name: &str, attrs: Vec<KeyValue>) -> Self {
        self.0.events.push(SpanEvent {
            time_unix_nano: time_ns,
            name: name.to_owned(),
            attributes: attrs,
        });
        self
    }

    /// Mark the span as failed, with an `exception` event like the OTel SDKs record.
    #[must_use]
    pub fn error(mut self, time_ns: u64, exc_type: &str, message: &str) -> Self {
        self.0.status = Some(Status {
            message: message.to_owned(),
            code: status_code::ERROR,
        });
        self.event(
            time_ns,
            "exception",
            vec![
                kv("exception.type", s(exc_type)),
                kv("exception.message", s(message)),
                kv("exception.escaped", boolean(false)),
            ],
        )
    }

    /// Set status OK.
    #[must_use]
    pub fn ok(mut self) -> Self {
        self.0.status = Some(Status {
            message: String::new(),
            code: status_code::OK,
        });
        self
    }

    /// Set the W3C flags field (OTLP 1.4+ producers set bit 8; older ones leave it zero).
    #[must_use]
    pub fn flags(mut self, flags: u32) -> Self {
        self.0.flags = flags;
        self
    }

    /// The span.
    #[must_use]
    pub fn build(self) -> Span {
        self.0
    }
}

/// A log record builder.
#[derive(Debug, Clone)]
pub struct LogB(LogRecord);

impl LogB {
    /// A record at `time_ns` (observed time is the same).
    #[must_use]
    pub fn new(time_ns: u64) -> Self {
        Self(LogRecord {
            time_unix_nano: time_ns,
            observed_time_unix_nano: time_ns,
            ..LogRecord::default()
        })
    }

    /// Set the OTLP `eventName` field.
    #[must_use]
    pub fn event_name(mut self, name: &str) -> Self {
        name.clone_into(&mut self.0.event_name);
        self
    }

    /// Severity number and text.
    #[must_use]
    pub fn severity(mut self, number: i32, text: &str) -> Self {
        self.0.severity_number = number;
        text.clone_into(&mut self.0.severity_text);
        self
    }

    /// Set the body.
    #[must_use]
    pub fn body(mut self, body: AnyValue) -> Self {
        self.0.body = Some(body);
        self
    }

    /// Set the attributes.
    #[must_use]
    pub fn attrs(mut self, attrs: Vec<KeyValue>) -> Self {
        self.0.attributes = attrs;
        self
    }

    /// Correlate with a span.
    #[must_use]
    pub fn trace(mut self, trace_id: &[u8], span_id: &[u8]) -> Self {
        self.0.trace_id = trace_id.to_vec();
        self.0.span_id = span_id.to_vec();
        self.0.flags = 1;
        self
    }

    /// The record.
    #[must_use]
    pub fn build(self) -> LogRecord {
        self.0
    }
}

/// Instrumentation scope.
#[must_use]
pub fn scope(name: &str, version: &str) -> InstrumentationScope {
    InstrumentationScope {
        name: name.to_owned(),
        version: version.to_owned(),
        attributes: Vec::new(),
    }
}

/// One trace request with one resource and any number of scopes.
#[must_use]
pub fn traces_request(
    resource: Vec<KeyValue>,
    scopes: Vec<(InstrumentationScope, Vec<Span>)>,
) -> ExportTraceServiceRequest {
    ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            resource: Some(Resource {
                attributes: resource,
            }),
            scope_spans: scopes
                .into_iter()
                .filter(|(_, spans)| !spans.is_empty())
                .map(|(sc, spans)| ScopeSpans {
                    scope: Some(sc),
                    spans,
                    schema_url: String::new(),
                })
                .collect(),
            schema_url: String::new(),
        }],
    }
}

/// One logs request with one resource and one scope.
#[must_use]
pub fn logs_request(
    resource: Vec<KeyValue>,
    scope: InstrumentationScope,
    records: Vec<LogRecord>,
) -> ExportLogsServiceRequest {
    ExportLogsServiceRequest {
        resource_logs: vec![ResourceLogs {
            resource: Some(Resource {
                attributes: resource,
            }),
            scope_logs: vec![ScopeLogs {
                scope: Some(scope),
                log_records: records,
                schema_url: String::new(),
            }],
            schema_url: String::new(),
        }],
    }
}

/// One metrics request with one resource and one scope.
#[must_use]
pub fn metrics_request(
    resource: Vec<KeyValue>,
    scope: InstrumentationScope,
    metrics: Vec<Metric>,
) -> ExportMetricsServiceRequest {
    ExportMetricsServiceRequest {
        resource_metrics: vec![ResourceMetrics {
            resource: Some(Resource {
                attributes: resource,
            }),
            scope_metrics: vec![ScopeMetrics {
                scope: Some(scope),
                metrics,
                schema_url: String::new(),
            }],
            schema_url: String::new(),
        }],
    }
}

/// A number data point.
#[must_use]
pub fn point_int(attrs: Vec<KeyValue>, start_ns: u64, time_ns: u64, v: u64) -> NumberDataPoint {
    NumberDataPoint {
        attributes: attrs,
        start_time_unix_nano: start_ns,
        time_unix_nano: time_ns,
        value: Some(NumberValue::AsInt(i64::try_from(v).unwrap_or(i64::MAX))),
    }
}

/// A double data point.
#[must_use]
pub fn point_double(attrs: Vec<KeyValue>, start_ns: u64, time_ns: u64, v: f64) -> NumberDataPoint {
    NumberDataPoint {
        attributes: attrs,
        start_time_unix_nano: start_ns,
        time_unix_nano: time_ns,
        value: Some(NumberValue::AsDouble(v)),
    }
}

/// A monotonic sum metric.
#[must_use]
pub fn sum_metric(
    name: &str,
    unit: &str,
    description: &str,
    temporality: i32,
    points: Vec<NumberDataPoint>,
) -> Metric {
    Metric {
        name: name.to_owned(),
        description: description.to_owned(),
        unit: unit.to_owned(),
        data: Some(MetricData::Sum(Sum {
            data_points: points,
            aggregation_temporality: temporality,
            is_monotonic: true,
        })),
    }
}

/// A gauge metric.
#[must_use]
pub fn gauge_metric(name: &str, unit: &str, points: Vec<NumberDataPoint>) -> Metric {
    Metric {
        name: name.to_owned(),
        description: String::new(),
        unit: unit.to_owned(),
        data: Some(MetricData::Gauge(Gauge {
            data_points: points,
        })),
    }
}

/// Default explicit bounds for token count histograms (OTel GenAI semconv advice).
pub const TOKEN_BOUNDS: [f64; 14] = [
    1.0,
    4.0,
    16.0,
    64.0,
    256.0,
    1024.0,
    4096.0,
    16384.0,
    65536.0,
    262_144.0,
    1_048_576.0,
    4_194_304.0,
    16_777_216.0,
    67_108_864.0,
];

/// Default explicit bounds for duration histograms in seconds (OTel GenAI semconv advice).
pub const DURATION_BOUNDS: [f64; 14] = [
    0.01, 0.02, 0.04, 0.08, 0.16, 0.32, 0.64, 1.28, 2.56, 5.12, 10.24, 20.48, 40.96, 81.92,
];

/// A histogram data point built from raw observations.
#[must_use]
pub fn histogram_point(
    attrs: Vec<KeyValue>,
    start_ns: u64,
    time_ns: u64,
    bounds: &[f64],
    values: &[f64],
) -> HistogramDataPoint {
    let mut counts = vec![0u64; bounds.len() + 1];
    let mut sum = 0.0;
    let mut min = f64::MAX;
    let mut max = f64::MIN;
    for v in values {
        let idx = bounds.iter().position(|b| v <= b).unwrap_or(bounds.len());
        counts[idx] += 1;
        sum += v;
        min = min.min(*v);
        max = max.max(*v);
    }
    let empty = values.is_empty();
    HistogramDataPoint {
        attributes: attrs,
        start_time_unix_nano: start_ns,
        time_unix_nano: time_ns,
        count: values.len() as u64,
        sum: Some(sum),
        bucket_counts: counts,
        explicit_bounds: bounds.to_vec(),
        min: (!empty).then_some(min),
        max: (!empty).then_some(max),
    }
}

/// A histogram metric.
#[must_use]
pub fn histogram_metric(
    name: &str,
    unit: &str,
    description: &str,
    temporality: i32,
    points: Vec<HistogramDataPoint>,
) -> Metric {
    Metric {
        name: name.to_owned(),
        description: description.to_owned(),
        unit: unit.to_owned(),
        data: Some(MetricData::Histogram(Histogram {
            data_points: points,
            aggregation_temporality: temporality,
        })),
    }
}
