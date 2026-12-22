//! Turns a write-ahead log record (an OTLP export request as received) into span records:
//! decode (protobuf or OTLP/JSON), normalise, then build [`SpanRecord`]s.

use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1 as pb;
use opentelemetry_proto::tonic::metrics::v1 as mpb;
use prost::Message as _;
use qulight_normalise::input::{
    Buckets, HistogramPoint, LogBatch, MetricBatch, MetricData, NumberPoint, RawEvent, RawLink,
    RawLogRecord, RawMetric, RawSpan, ResourceLogs, ResourceMetrics, ResourceSpans, Scope,
    ScopeLogs, ScopeMetrics, ScopeSpans, SpanKind, StatusCode, Temporality, TraceBatch,
};
use qulight_normalise::value::{AnyValue, Attributes, KeyValue};
use qulight_normalise::{Normaliser, Span, otlp_json};
use qulight_wal::record::{Encoding, RecordHeader, Signal};

use crate::metrics::MetricPoint;
use crate::record::{SpanRecord, to_hex};

/// What one log record turned into.
#[derive(Debug, Default)]
pub struct Decoded {
    /// Project the request was accepted for.
    pub project: i64,
    /// When the server received it, ns since the Unix epoch.
    pub received: u64,
    /// The span records.
    pub spans: Vec<SpanRecord>,
    /// The metric points kept (see [`crate::metrics`]).
    pub metrics: Vec<MetricPoint>,
    /// Metric points left out because their series is not kept.
    pub metrics_dropped: u64,
}

/// A log record decoded and normalised, spans not yet turned into records (the engine
/// converts them one at a time, so a large request is not held twice).
pub(crate) struct Raw {
    pub(crate) project: i64,
    pub(crate) received: u64,
    pub(crate) spans: Vec<Span>,
    pub(crate) metrics: Vec<MetricPoint>,
    pub(crate) metrics_dropped: u64,
}

/// Decodes and normalises one write-ahead log payload, keeping the LLM metric series
/// only. A body that does not decode gives an error string; the server checked it before
/// logging it, so that means damage or a newer format.
///
/// # Errors
///
/// When the header or body cannot be decoded.
pub fn decode(norm: &Normaliser, payload: &[u8]) -> Result<Decoded, String> {
    let r = decode_raw(norm, payload.to_vec(), false)?;
    Ok(Decoded {
        project: r.project,
        received: r.received,
        spans: r.spans.iter().map(SpanRecord::from_span).collect(),
        metrics: r.metrics,
        metrics_dropped: r.metrics_dropped,
    })
}

///
/// The payload is dropped once it is decoded, before the spans are normalised, so a
/// large record is not held three times over (bytes, decoded request, spans).
pub(crate) fn decode_raw(
    norm: &Normaliser,
    payload: Vec<u8>,
    keep_all_metrics: bool,
) -> Result<Raw, String> {
    let (header, body) = RecordHeader::decode(&payload).map_err(|e| e.to_string())?;
    let mut out = Raw {
        project: header.project_id,
        received: header.received_unix_nanos,
        spans: Vec::new(),
        metrics: Vec::new(),
        metrics_dropped: 0,
    };
    match (header.signal, header.encoding) {
        (Signal::Traces, Encoding::Protobuf) => {
            let req = ExportTraceServiceRequest::decode(body).map_err(|e| e.to_string())?;
            drop(payload);
            out.spans = norm.normalise_traces(trace_batch(req));
        }
        (Signal::Traces, Encoding::Json) => {
            let b = otlp_json::parse_traces(std::str::from_utf8(body).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
            drop(payload);
            out.spans = norm.normalise_traces(b);
        }
        (Signal::Logs, Encoding::Protobuf) => {
            let req = ExportLogsServiceRequest::decode(body).map_err(|e| e.to_string())?;
            drop(payload);
            out.spans = norm.normalise_logs(log_batch(req));
        }
        (Signal::Logs, Encoding::Json) => {
            let b = otlp_json::parse_logs(std::str::from_utf8(body).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
            drop(payload);
            out.spans = norm.normalise_logs(b);
        }
        (Signal::Metrics, enc) => {
            let batch = if enc == Encoding::Protobuf {
                metric_batch(ExportMetricsServiceRequest::decode(body).map_err(|e| e.to_string())?)
            } else {
                otlp_json::parse_metrics(std::str::from_utf8(body).map_err(|e| e.to_string())?)
                    .map_err(|e| e.to_string())?
            };
            (out.metrics, out.metrics_dropped) = crate::metrics::points_of(batch, keep_all_metrics);
        }
    }
    Ok(out)
}

fn value(v: pb::AnyValue) -> AnyValue {
    use pb::any_value::Value;
    match v.value {
        // String table references only appear in profiles, which are not taken in.
        None | Some(Value::StringValueStrindex(_)) => AnyValue::Empty,
        Some(Value::StringValue(s)) => AnyValue::Str(s),
        Some(Value::BoolValue(b)) => AnyValue::Bool(b),
        Some(Value::IntValue(i)) => AnyValue::Int(i),
        Some(Value::DoubleValue(d)) => AnyValue::Double(d),
        Some(Value::BytesValue(b)) => AnyValue::Bytes(b),
        Some(Value::ArrayValue(a)) => AnyValue::Array(a.values.into_iter().map(value).collect()),
        Some(Value::KvlistValue(m)) => AnyValue::Map(m.values.into_iter().map(kv).collect()),
    }
}

fn kv(k: pb::KeyValue) -> KeyValue {
    KeyValue::new(k.key, k.value.map_or(AnyValue::Empty, value))
}

fn attrs(a: Vec<pb::KeyValue>) -> Attributes {
    Attributes(a.into_iter().map(kv).collect())
}

fn scope(s: Option<pb::InstrumentationScope>) -> Scope {
    s.map_or_else(Scope::default, |s| Scope {
        name: s.name,
        version: s.version,
        attributes: attrs(s.attributes),
    })
}

fn trace_batch(req: ExportTraceServiceRequest) -> TraceBatch {
    TraceBatch {
        resource_spans: req
            .resource_spans
            .into_iter()
            .map(|rs| ResourceSpans {
                resource: rs
                    .resource
                    .map_or_else(Attributes::default, |r| attrs(r.attributes)),
                scope_spans: rs
                    .scope_spans
                    .into_iter()
                    .map(|ss| ScopeSpans {
                        scope: scope(ss.scope),
                        spans: ss.spans.into_iter().map(span).collect(),
                    })
                    .collect(),
            })
            .collect(),
    }
}

fn span(s: opentelemetry_proto::tonic::trace::v1::Span) -> RawSpan {
    let status = s.status.unwrap_or_default();
    RawSpan {
        trace_id: to_hex(&s.trace_id),
        span_id: to_hex(&s.span_id),
        parent_span_id: to_hex(&s.parent_span_id),
        name: s.name,
        kind: SpanKind::from_i64(i64::from(s.kind)),
        start_time_unix_nano: s.start_time_unix_nano,
        end_time_unix_nano: s.end_time_unix_nano,
        attributes: attrs(s.attributes),
        events: s
            .events
            .into_iter()
            .map(|e| RawEvent {
                name: e.name,
                time_unix_nano: e.time_unix_nano,
                attributes: attrs(e.attributes),
            })
            .collect(),
        links: s
            .links
            .into_iter()
            .map(|l| RawLink {
                trace_id: to_hex(&l.trace_id),
                span_id: to_hex(&l.span_id),
                attributes: attrs(l.attributes),
            })
            .collect(),
        status_code: StatusCode::from_i64(i64::from(status.code)),
        status_message: status.message,
    }
}

fn log_batch(req: ExportLogsServiceRequest) -> LogBatch {
    LogBatch {
        resource_logs: req
            .resource_logs
            .into_iter()
            .map(|rl| ResourceLogs {
                resource: rl
                    .resource
                    .map_or_else(Attributes::default, |r| attrs(r.attributes)),
                scope_logs: rl
                    .scope_logs
                    .into_iter()
                    .map(|sl| ScopeLogs {
                        scope: scope(sl.scope),
                        log_records: sl
                            .log_records
                            .into_iter()
                            .map(|r| RawLogRecord {
                                time_unix_nano: r.time_unix_nano,
                                observed_time_unix_nano: r.observed_time_unix_nano,
                                severity_number: r.severity_number,
                                severity_text: r.severity_text,
                                event_name: r.event_name,
                                body: r.body.map(value),
                                attributes: attrs(r.attributes),
                                trace_id: to_hex(&r.trace_id),
                                span_id: to_hex(&r.span_id),
                            })
                            .collect(),
                    })
                    .collect(),
            })
            .collect(),
    }
}

fn number_point(p: mpb::NumberDataPoint) -> NumberPoint {
    use mpb::number_data_point::Value;
    NumberPoint {
        attributes: attrs(p.attributes),
        start_time_unix_nano: p.start_time_unix_nano,
        time_unix_nano: p.time_unix_nano,
        #[allow(
            clippy::cast_precision_loss,
            reason = "metric values are f64 when stored"
        )]
        value: match p.value {
            Some(Value::AsDouble(d)) => d,
            Some(Value::AsInt(i)) => i as f64,
            None => 0.0,
        },
    }
}

fn metric(m: mpb::Metric) -> RawMetric {
    use mpb::metric::Data;
    let data = match m.data {
        Some(Data::Sum(s)) => MetricData::Sum {
            points: s.data_points.into_iter().map(number_point).collect(),
            temporality: Temporality::from_i64(i64::from(s.aggregation_temporality)),
            monotonic: s.is_monotonic,
        },
        Some(Data::Gauge(g)) => MetricData::Gauge {
            points: g.data_points.into_iter().map(number_point).collect(),
        },
        Some(Data::Histogram(h)) => MetricData::Histogram {
            temporality: Temporality::from_i64(i64::from(h.aggregation_temporality)),
            points: h
                .data_points
                .into_iter()
                .map(|p| HistogramPoint {
                    attributes: attrs(p.attributes),
                    start_time_unix_nano: p.start_time_unix_nano,
                    time_unix_nano: p.time_unix_nano,
                    count: p.count,
                    sum: p.sum,
                    min: p.min,
                    max: p.max,
                    buckets: if p.bucket_counts.is_empty() {
                        Buckets::None
                    } else {
                        Buckets::Explicit {
                            bounds: p.explicit_bounds,
                            counts: p.bucket_counts,
                        }
                    },
                })
                .collect(),
        },
        Some(Data::ExponentialHistogram(h)) => MetricData::Histogram {
            temporality: Temporality::from_i64(i64::from(h.aggregation_temporality)),
            points: h
                .data_points
                .into_iter()
                .map(|p| {
                    let side = |b: Option<mpb::exponential_histogram_data_point::Buckets>| {
                        b.map_or((0, Vec::new()), |b| (b.offset, b.bucket_counts))
                    };
                    let (positive_offset, positive) = side(p.positive);
                    let (negative_offset, negative) = side(p.negative);
                    HistogramPoint {
                        attributes: attrs(p.attributes),
                        start_time_unix_nano: p.start_time_unix_nano,
                        time_unix_nano: p.time_unix_nano,
                        count: p.count,
                        sum: p.sum,
                        min: p.min,
                        max: p.max,
                        buckets: Buckets::Exponential {
                            scale: p.scale,
                            zero_count: p.zero_count,
                            positive_offset,
                            positive,
                            negative_offset,
                            negative,
                        },
                    }
                })
                .collect(),
        },
        Some(Data::Summary(_)) | None => MetricData::Other,
    };
    RawMetric {
        name: m.name,
        unit: m.unit,
        description: m.description,
        data,
    }
}

fn metric_batch(req: ExportMetricsServiceRequest) -> MetricBatch {
    MetricBatch {
        resource_metrics: req
            .resource_metrics
            .into_iter()
            .map(|rm| ResourceMetrics {
                resource: rm
                    .resource
                    .map_or_else(Attributes::default, |r| attrs(r.attributes)),
                scope_metrics: rm
                    .scope_metrics
                    .into_iter()
                    .map(|sm| ScopeMetrics {
                        scope: scope(sm.scope),
                        metrics: sm.metrics.into_iter().map(metric).collect(),
                    })
                    .collect(),
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(signal: Signal, encoding: Encoding, body: &[u8]) -> Vec<u8> {
        let mut p = RecordHeader {
            signal,
            encoding,
            project_id: 7,
            received_unix_nanos: 42,
        }
        .encode()
        .to_vec();
        p.extend_from_slice(body);
        p
    }

    const JSON: &str = r#"{"resourceSpans":[{"resource":{"attributes":[{"key":"service.name","value":{"stringValue":"svc"}}]},"scopeSpans":[{"scope":{"name":"x"},
      "spans":[{"traceId":"0af7651916cd43dd8448eb211c80319c","spanId":"b7ad6b7169203331","name":"chat gpt-4o",
      "startTimeUnixNano":"1733300000000000000","endTimeUnixNano":"1733300001000000000",
      "attributes":[{"key":"gen_ai.operation.name","value":{"stringValue":"chat"}},
      {"key":"gen_ai.request.model","value":{"stringValue":"gpt-4o"}},
      {"key":"gen_ai.input.messages","value":{"stringValue":"[{\"role\":\"user\",\"parts\":[{\"type\":\"text\",\"content\":\"hello\"}]}]"}},
      {"key":"gen_ai.usage.input_tokens","value":{"intValue":"1000"}},
      {"key":"gen_ai.usage.output_tokens","value":{"intValue":"100"}}]}]}]}]}"#;

    #[test]
    fn json_and_protobuf_give_the_same_records() {
        let norm = Normaliser::new();
        let a = decode(
            &norm,
            &record(Signal::Traces, Encoding::Json, JSON.as_bytes()),
        );
        let a = a.unwrap_or_default();
        assert_eq!((a.project, a.received), (7, 42));
        assert_eq!(a.spans.len(), 1);
        let s = &a.spans[0];
        assert_eq!(s.model, "gpt-4o");
        assert_eq!(s.service, "svc");
        assert_eq!(s.tokens[0], 1000);
        assert_eq!(s.items.len(), 1);
        assert_eq!(to_hex(&s.trace_id), "0af7651916cd43dd8448eb211c80319c");

        let req: ExportTraceServiceRequest = serde_json::from_str(JSON).unwrap_or_default();
        let b = decode(
            &norm,
            &record(Signal::Traces, Encoding::Protobuf, &req.encode_to_vec()),
        );
        assert_eq!(b.unwrap_or_default().spans, a.spans);
    }

    #[test]
    fn metrics_json_and_protobuf_agree_and_damage_is_an_error() {
        let norm = Normaliser::new();
        let m = decode(&norm, &record(Signal::Metrics, Encoding::Protobuf, b""));
        assert!(m.is_ok_and(|d| d.spans.is_empty() && d.metrics.is_empty()));
        let json = r#"{"resourceMetrics":[{"resource":{"attributes":[{"key":"service.name","value":{"stringValue":"svc"}}]},
          "scopeMetrics":[{"scope":{"name":"s"},"metrics":[
          {"name":"gen_ai.client.operation.duration","unit":"s","histogram":{"aggregationTemporality":2,
            "dataPoints":[{"timeUnixNano":"5","count":"3","sum":1.5,"bucketCounts":["1","2"],"explicitBounds":[0.5],
            "attributes":[{"key":"gen_ai.request.model","value":{"stringValue":"m"}}]}]}},
          {"name":"gen_ai.client.token.usage","exponentialHistogram":{"aggregationTemporality":1,
            "dataPoints":[{"timeUnixNano":"6","count":"2","sum":30,"scale":3,"positive":{"offset":10,"bucketCounts":["1","1"]}}]}},
          {"name":"claude_code.token.usage","sum":{"isMonotonic":true,"aggregationTemporality":1,
            "dataPoints":[{"timeUnixNano":"7","asInt":"12"}]}},
          {"name":"jvm.memory.used","gauge":{"dataPoints":[{"asInt":"1"}]}}]}]}]}"#;
        let a = decode(
            &norm,
            &record(Signal::Metrics, Encoding::Json, json.as_bytes()),
        )
        .unwrap_or_default();
        assert_eq!((a.metrics.len(), a.metrics_dropped), (3, 1));
        let req: ExportMetricsServiceRequest = serde_json::from_str(json).unwrap_or_default();
        let b = decode(
            &norm,
            &record(Signal::Metrics, Encoding::Protobuf, &req.encode_to_vec()),
        )
        .unwrap_or_default();
        assert_eq!(format!("{:?}", a.metrics), format!("{:?}", b.metrics));
        assert!(
            decode(
                &norm,
                &record(Signal::Traces, Encoding::Protobuf, b"\xff\xff")
            )
            .is_err()
        );
        assert!(decode(&norm, b"short").is_err());
    }
}
