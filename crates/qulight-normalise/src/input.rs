//! Raw telemetry as received, before normalisation. The shapes mirror OTLP (traces, logs,
//! metrics) so an ingest layer can fill them from protobuf or JSON without loss. Ids are
//! lowercase hex strings; an empty string means "not set".

use crate::value::{AnyValue, Attributes};

/// OTel span kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SpanKind {
    /// Not specified.
    #[default]
    Unspecified,
    /// Internal operation.
    Internal,
    /// Server side of a request.
    Server,
    /// Client side of a request (LLM calls usually).
    Client,
    /// Message producer.
    Producer,
    /// Message consumer.
    Consumer,
}

impl SpanKind {
    /// From the OTLP enum number.
    #[must_use]
    pub fn from_i64(n: i64) -> Self {
        match n {
            1 => Self::Internal,
            2 => Self::Server,
            3 => Self::Client,
            4 => Self::Producer,
            5 => Self::Consumer,
            _ => Self::Unspecified,
        }
    }

    /// From the OTLP enum name (`SPAN_KIND_CLIENT`) or a short form (`client`).
    #[must_use]
    pub fn from_name(s: &str) -> Self {
        let s = s.trim().to_ascii_uppercase();
        match s.trim_start_matches("SPAN_KIND_") {
            "INTERNAL" => Self::Internal,
            "SERVER" => Self::Server,
            "CLIENT" => Self::Client,
            "PRODUCER" => Self::Producer,
            "CONSUMER" => Self::Consumer,
            _ => Self::Unspecified,
        }
    }
}

/// OTel status code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StatusCode {
    /// Not set.
    #[default]
    Unset,
    /// Explicitly OK.
    Ok,
    /// Error.
    Error,
}

impl StatusCode {
    /// From the OTLP enum number.
    #[must_use]
    pub fn from_i64(n: i64) -> Self {
        match n {
            1 => Self::Ok,
            2 => Self::Error,
            _ => Self::Unset,
        }
    }

    /// From the OTLP enum name (`STATUS_CODE_ERROR`) or a short form.
    #[must_use]
    pub fn from_name(s: &str) -> Self {
        let s = s.trim().to_ascii_uppercase();
        match s.trim_start_matches("STATUS_CODE_") {
            "OK" => Self::Ok,
            "ERROR" => Self::Error,
            _ => Self::Unset,
        }
    }
}

/// Instrumentation scope.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Scope {
    /// Scope name, e.g. `opentelemetry.instrumentation.openai.v1` or `ai`.
    pub name: String,
    /// Scope version.
    pub version: String,
    /// Scope attributes.
    pub attributes: Attributes,
}

/// A span event.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RawEvent {
    /// Event name.
    pub name: String,
    /// Event time.
    pub time_unix_nano: u64,
    /// Event attributes.
    pub attributes: Attributes,
}

/// A span link (kept as is).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RawLink {
    /// Linked trace id.
    pub trace_id: String,
    /// Linked span id.
    pub span_id: String,
    /// Link attributes.
    pub attributes: Attributes,
}

/// A span as received.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RawSpan {
    /// Trace id, hex.
    pub trace_id: String,
    /// Span id, hex.
    pub span_id: String,
    /// Parent span id, hex; empty for a root.
    pub parent_span_id: String,
    /// Span name.
    pub name: String,
    /// Span kind.
    pub kind: SpanKind,
    /// Start time.
    pub start_time_unix_nano: u64,
    /// End time.
    pub end_time_unix_nano: u64,
    /// Attributes.
    pub attributes: Attributes,
    /// Events.
    pub events: Vec<RawEvent>,
    /// Links.
    pub links: Vec<RawLink>,
    /// Status code.
    pub status_code: StatusCode,
    /// Status message.
    pub status_message: String,
}

/// Spans of one scope.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ScopeSpans {
    /// The scope.
    pub scope: Scope,
    /// Its spans.
    pub spans: Vec<RawSpan>,
}

/// Spans of one resource.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ResourceSpans {
    /// Resource attributes.
    pub resource: Attributes,
    /// Spans grouped by scope.
    pub scope_spans: Vec<ScopeSpans>,
}

/// One `/v1/traces` request.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TraceBatch {
    /// Spans grouped by resource.
    pub resource_spans: Vec<ResourceSpans>,
}

/// A log record as received.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RawLogRecord {
    /// Event time (may be 0; then `observed_time_unix_nano` is used).
    pub time_unix_nano: u64,
    /// Time the SDK saw the record.
    pub observed_time_unix_nano: u64,
    /// Severity number.
    pub severity_number: i32,
    /// Severity text.
    pub severity_text: String,
    /// OTLP `event_name` (field 12). Empty when the sender puts the name elsewhere.
    pub event_name: String,
    /// Body.
    pub body: Option<AnyValue>,
    /// Attributes.
    pub attributes: Attributes,
    /// Trace id, hex; empty when not set.
    pub trace_id: String,
    /// Span id, hex; empty when not set.
    pub span_id: String,
}

/// Log records of one scope.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ScopeLogs {
    /// The scope.
    pub scope: Scope,
    /// Its records.
    pub log_records: Vec<RawLogRecord>,
}

/// Log records of one resource.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ResourceLogs {
    /// Resource attributes.
    pub resource: Attributes,
    /// Records grouped by scope.
    pub scope_logs: Vec<ScopeLogs>,
}

/// One `/v1/logs` request.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LogBatch {
    /// Records grouped by resource.
    pub resource_logs: Vec<ResourceLogs>,
}

/// Aggregation temporality of a sum or histogram.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Temporality {
    /// Not specified.
    #[default]
    Unspecified,
    /// Each point covers only its own interval (Claude Code and Cursor default).
    Delta,
    /// Each point covers everything since the start time.
    Cumulative,
}

impl Temporality {
    /// From the OTLP enum number.
    #[must_use]
    pub fn from_i64(n: i64) -> Self {
        match n {
            1 => Self::Delta,
            2 => Self::Cumulative,
            _ => Self::Unspecified,
        }
    }

    /// From the OTLP enum name.
    #[must_use]
    pub fn from_name(s: &str) -> Self {
        let s = s.trim().to_ascii_uppercase();
        match s.trim_start_matches("AGGREGATION_TEMPORALITY_") {
            "DELTA" => Self::Delta,
            "CUMULATIVE" => Self::Cumulative,
            _ => Self::Unspecified,
        }
    }
}

/// A sum or gauge data point.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct NumberPoint {
    /// Point attributes.
    pub attributes: Attributes,
    /// Interval start.
    pub start_time_unix_nano: u64,
    /// Interval end.
    pub time_unix_nano: u64,
    /// Value (`asInt` or `asDouble`).
    pub value: f64,
}

/// A histogram data point (explicit or exponential buckets).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HistogramPoint {
    /// Point attributes.
    pub attributes: Attributes,
    /// Interval start.
    pub start_time_unix_nano: u64,
    /// Interval end.
    pub time_unix_nano: u64,
    /// Number of measurements.
    pub count: u64,
    /// Sum of measurements, if sent.
    pub sum: Option<f64>,
    /// Smallest measurement, if sent.
    pub min: Option<f64>,
    /// Largest measurement, if sent.
    pub max: Option<f64>,
    /// Bucket layout and counts.
    pub buckets: Buckets,
}

/// Buckets of a histogram point.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum Buckets {
    /// None sent.
    #[default]
    None,
    /// Explicit bounds: `counts` has one more entry than `bounds`.
    Explicit {
        /// Upper bounds of every bucket but the last.
        bounds: Vec<f64>,
        /// Count per bucket.
        counts: Vec<u64>,
    },
    /// Exponential buckets: bucket `i` covers `(base^(offset+i), base^(offset+i+1)]` with
    /// `base = 2^(2^-scale)`.
    Exponential {
        /// Resolution.
        scale: i32,
        /// Measurements that were (close to) zero.
        zero_count: u64,
        /// Index of the first positive bucket.
        positive_offset: i32,
        /// Counts of positive buckets.
        positive: Vec<u64>,
        /// Index of the first negative bucket.
        negative_offset: i32,
        /// Counts of negative buckets.
        negative: Vec<u64>,
    },
}

/// Metric data.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum MetricData {
    /// A sum (counter or up-down counter).
    Sum {
        /// Points.
        points: Vec<NumberPoint>,
        /// Temporality.
        temporality: Temporality,
        /// Monotonic or not.
        monotonic: bool,
    },
    /// A gauge.
    Gauge {
        /// Points.
        points: Vec<NumberPoint>,
    },
    /// A histogram (explicit or exponential buckets).
    Histogram {
        /// Points.
        points: Vec<HistogramPoint>,
        /// Temporality.
        temporality: Temporality,
    },
    /// Anything else (summary) or missing data.
    #[default]
    Other,
}

/// One metric.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RawMetric {
    /// Metric name.
    pub name: String,
    /// Unit.
    pub unit: String,
    /// Description.
    pub description: String,
    /// Data.
    pub data: MetricData,
}

/// Metrics of one scope.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ScopeMetrics {
    /// The scope.
    pub scope: Scope,
    /// Its metrics.
    pub metrics: Vec<RawMetric>,
}

/// Metrics of one resource.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ResourceMetrics {
    /// Resource attributes.
    pub resource: Attributes,
    /// Metrics grouped by scope.
    pub scope_metrics: Vec<ScopeMetrics>,
}

/// One `/v1/metrics` request.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MetricBatch {
    /// Metrics grouped by resource.
    pub resource_metrics: Vec<ResourceMetrics>,
}
