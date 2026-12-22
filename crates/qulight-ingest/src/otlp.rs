//! Decoding, checking and answering OTLP export requests.
//!
//! Most requests never get here: [`crate::fast`] checks and counts them in place. This is
//! the full path, for bodies that check cannot accept on its own. A request is decoded
//! only to check it: the write-ahead log keeps the bytes as received.
//! Items that cannot be stored (a span without a valid trace or span id, a log record with
//! an id of the wrong length, a metric without a name) are rejected and reported through
//! OTLP partial success; the rest is accepted. When something is rejected, the accepted
//! remainder is re-encoded as protobuf, so the log only ever holds accepted data.

use opentelemetry_proto::tonic::collector::logs::v1::{
    ExportLogsPartialSuccess, ExportLogsServiceRequest, ExportLogsServiceResponse,
};
use opentelemetry_proto::tonic::collector::metrics::v1::{
    ExportMetricsPartialSuccess, ExportMetricsServiceRequest, ExportMetricsServiceResponse,
};
use opentelemetry_proto::tonic::collector::trace::v1::{
    ExportTracePartialSuccess, ExportTraceServiceRequest, ExportTraceServiceResponse,
};
use opentelemetry_proto::tonic::metrics::v1::{Metric, metric::Data};
use prost::Message;
use qulight_wal::record::{Encoding, Signal};

use crate::heap::Heap;

/// Result of checking one request.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Checked {
    /// Spans, log records or data points accepted.
    pub accepted: u64,
    /// Items rejected.
    pub rejected: u64,
    /// Why items were rejected (empty when none were).
    pub message: String,
    /// The accepted items re-encoded as protobuf, set only when some were rejected.
    pub filtered: Option<Vec<u8>>,
}

fn decode<T>(encoding: Encoding, body: &[u8]) -> Result<T, String>
where
    T: Message + Default + serde::de::DeserializeOwned,
{
    match encoding {
        Encoding::Protobuf => {
            T::decode(body).map_err(|e| format!("request is not valid OTLP protobuf: {e}"))
        }
        Encoding::Json => {
            serde_json::from_slice(body).map_err(|e| format!("request is not valid OTLP JSON: {e}"))
        }
    }
}

fn valid_id(id: &[u8], len: usize) -> bool {
    id.len() == len && id.iter().any(|&b| b != 0)
}

/// Optional ids (log records): empty means unset; otherwise the length must be right.
fn valid_optional_id(id: &[u8], len: usize) -> bool {
    id.is_empty() || id.len() == len
}

/// Why a request could not be checked.
#[derive(Debug)]
pub(crate) enum CheckError<E> {
    /// The body is not a valid OTLP request.
    Invalid(String),
    /// `reserve` refused the memory the decoded request needs.
    Reserve(E),
}

/// Decodes and checks a request body (already decompressed).
///
/// `reserve` is called with the heap bytes of the decoded request right after decoding,
/// and with the size of the re-encoded remainder before it is built, so the caller can
/// count both against its memory budget (or refuse them).
pub(crate) fn check<E>(
    signal: Signal,
    encoding: Encoding,
    body: &[u8],
    mut reserve: impl FnMut(usize) -> Result<(), E>,
) -> Result<Checked, CheckError<E>> {
    fn decoded<T, E>(
        encoding: Encoding,
        body: &[u8],
        reserve: &mut impl FnMut(usize) -> Result<(), E>,
    ) -> Result<T, CheckError<E>>
    where
        T: Message + Default + serde::de::DeserializeOwned + Heap,
    {
        let msg: T = decode(encoding, body).map_err(CheckError::Invalid)?;
        reserve(size_of::<T>() + msg.heap()).map_err(CheckError::Reserve)?;
        Ok(msg)
    }
    let r = &mut reserve;
    match signal {
        Signal::Traces => check_traces(decoded(encoding, body, r)?, r),
        Signal::Logs => check_logs(decoded(encoding, body, r)?, r),
        Signal::Metrics => check_metrics(decoded(encoding, body, r)?, r),
    }
    .map_err(CheckError::Reserve)
}

/// Re-encodes what is left of `msg` after rejected items were taken out, reserving its
/// size first.
fn remainder<T: Message, E>(
    msg: &T,
    reserve: &mut impl FnMut(usize) -> Result<(), E>,
) -> Result<Vec<u8>, E> {
    let len = msg.encoded_len();
    reserve(len)?;
    let mut out = Vec::with_capacity(len);
    // Cannot fail: the vector has room for the whole message.
    let _ = msg.encode(&mut out);
    Ok(out)
}

fn finish<T: Message, E>(
    msg: &T,
    accepted: u64,
    rejected: u64,
    message: impl FnOnce() -> String,
    reserve: &mut impl FnMut(usize) -> Result<(), E>,
) -> Result<Checked, E> {
    if rejected == 0 {
        return Ok(Checked {
            accepted,
            ..Checked::default()
        });
    }
    Ok(Checked {
        accepted,
        rejected,
        message: message(),
        filtered: if accepted > 0 {
            Some(remainder(msg, reserve)?)
        } else {
            None
        },
    })
}

fn check_traces<E>(
    mut req: ExportTraceServiceRequest,
    reserve: &mut impl FnMut(usize) -> Result<(), E>,
) -> Result<Checked, E> {
    let (mut accepted, mut rejected) = (0u64, 0u64);
    for rs in &mut req.resource_spans {
        for ss in &mut rs.scope_spans {
            let before = ss.spans.len();
            ss.spans
                .retain(|s| valid_id(&s.trace_id, 16) && valid_id(&s.span_id, 8));
            accepted += ss.spans.len() as u64;
            rejected += (before - ss.spans.len()) as u64;
        }
    }
    finish(
        &req,
        accepted,
        rejected,
        || {
            format!(
                "{rejected} span(s) rejected: trace_id must be 16 bytes and span_id 8 bytes, not all zero"
            )
        },
        reserve,
    )
}

fn check_logs<E>(
    mut req: ExportLogsServiceRequest,
    reserve: &mut impl FnMut(usize) -> Result<(), E>,
) -> Result<Checked, E> {
    let (mut accepted, mut rejected) = (0u64, 0u64);
    for rl in &mut req.resource_logs {
        for sl in &mut rl.scope_logs {
            let before = sl.log_records.len();
            sl.log_records
                .retain(|r| valid_optional_id(&r.trace_id, 16) && valid_optional_id(&r.span_id, 8));
            accepted += sl.log_records.len() as u64;
            rejected += (before - sl.log_records.len()) as u64;
        }
    }
    finish(
        &req,
        accepted,
        rejected,
        || {
            format!(
                "{rejected} log record(s) rejected: trace_id must be empty or 16 bytes, span_id empty or 8 bytes"
            )
        },
        reserve,
    )
}

fn data_points(metric: &Metric) -> u64 {
    let n = match &metric.data {
        Some(Data::Gauge(g)) => g.data_points.len(),
        Some(Data::Sum(s)) => s.data_points.len(),
        Some(Data::Histogram(h)) => h.data_points.len(),
        Some(Data::ExponentialHistogram(h)) => h.data_points.len(),
        Some(Data::Summary(s)) => s.data_points.len(),
        None => 0,
    };
    n as u64
}

fn check_metrics<E>(
    mut req: ExportMetricsServiceRequest,
    reserve: &mut impl FnMut(usize) -> Result<(), E>,
) -> Result<Checked, E> {
    let (mut accepted, mut rejected, mut dropped_metrics) = (0u64, 0u64, 0u64);
    for rm in &mut req.resource_metrics {
        for sm in &mut rm.scope_metrics {
            sm.metrics.retain(|m| {
                let points = data_points(m);
                if m.name.is_empty() {
                    rejected += points;
                    dropped_metrics += 1;
                    false
                } else {
                    accepted += points;
                    true
                }
            });
        }
    }
    if dropped_metrics > 0 && rejected == 0 {
        // Nameless metrics without points: nothing to report, but keep them out of the log.
        return Ok(Checked {
            accepted,
            filtered: if accepted > 0 {
                Some(remainder(&req, reserve)?)
            } else {
                None
            },
            ..Checked::default()
        });
    }
    finish(
        &req,
        accepted,
        rejected,
        || format!("{rejected} data point(s) rejected: metric name must not be empty"),
        reserve,
    )
}

/// The success response body for a request, in the request's encoding.
pub(crate) fn response(signal: Signal, encoding: Encoding, checked: &Checked) -> Vec<u8> {
    let rejected = i64::try_from(checked.rejected).unwrap_or(i64::MAX);
    let error_message = checked.message.clone();
    let partial = checked.rejected > 0;
    match encoding {
        Encoding::Protobuf => match signal {
            Signal::Traces => ExportTraceServiceResponse {
                partial_success: partial.then_some(ExportTracePartialSuccess {
                    rejected_spans: rejected,
                    error_message,
                }),
            }
            .encode_to_vec(),
            Signal::Logs => ExportLogsServiceResponse {
                partial_success: partial.then_some(ExportLogsPartialSuccess {
                    rejected_log_records: rejected,
                    error_message,
                }),
            }
            .encode_to_vec(),
            Signal::Metrics => ExportMetricsServiceResponse {
                partial_success: partial.then_some(ExportMetricsPartialSuccess {
                    rejected_data_points: rejected,
                    error_message,
                }),
            }
            .encode_to_vec(),
        },
        Encoding::Json => {
            if !partial {
                return b"{}".to_vec();
            }
            let field = match signal {
                Signal::Traces => "rejectedSpans",
                Signal::Logs => "rejectedLogRecords",
                Signal::Metrics => "rejectedDataPoints",
            };
            // int64 is a string in the protobuf JSON mapping.
            let mut partial = serde_json::Map::new();
            partial.insert(field.to_owned(), rejected.to_string().into());
            partial.insert("errorMessage".to_owned(), error_message.into());
            let mut root = serde_json::Map::new();
            root.insert("partialSuccess".to_owned(), partial.into());
            serde_json::Value::Object(root).to_string().into_bytes()
        }
    }
}

/// `google.rpc.Status`, the error body of OTLP/HTTP.
#[derive(Clone, PartialEq, Message)]
pub(crate) struct Status {
    /// gRPC status code.
    #[prost(int32, tag = "1")]
    pub code: i32,
    /// Developer-facing message.
    #[prost(string, tag = "2")]
    pub message: String,
}

/// An error body in the request's encoding.
pub(crate) fn status_body(encoding: Encoding, code: i32, message: &str) -> Vec<u8> {
    match encoding {
        Encoding::Protobuf => Status {
            code,
            message: message.to_owned(),
        }
        .encode_to_vec(),
        Encoding::Json => {
            let mut root = serde_json::Map::new();
            root.insert("code".to_owned(), code.into());
            root.insert("message".to_owned(), message.into());
            serde_json::Value::Object(root).to_string().into_bytes()
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code fails loudly")]
    use super::*;
    use opentelemetry_proto::tonic::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
    use opentelemetry_proto::tonic::metrics::v1::{
        Gauge, NumberDataPoint, ResourceMetrics, ScopeMetrics,
    };
    use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span};

    /// [`super::check`] with no memory limit.
    fn check(signal: Signal, encoding: Encoding, body: &[u8]) -> Result<Checked, String> {
        super::check(signal, encoding, body, |_| Ok::<(), ()>(())).map_err(|e| match e {
            CheckError::Invalid(m) => m,
            CheckError::Reserve(()) => String::new(),
        })
    }

    #[test]
    fn decoded_and_re_encoded_sizes_are_reserved() {
        let req = traces(vec![span(&[1; 16], &[2; 8]), span(&[0; 16], &[2; 8])]);
        let body = req.encode_to_vec();
        let mut asked = Vec::new();
        let c = super::check(Signal::Traces, Encoding::Protobuf, &body, |n| {
            asked.push(n);
            Ok::<(), ()>(())
        })
        .unwrap();
        assert_eq!(
            asked.len(),
            2,
            "decoded request, then the remainder: {asked:?}"
        );
        assert!(asked[0] >= 2 * size_of::<Span>(), "{asked:?}");
        assert_eq!(asked[1], c.filtered.unwrap().len());

        // A refusal stops the check.
        let err =
            super::check(Signal::Traces, Encoding::Protobuf, &body, |_| Err("full")).unwrap_err();
        assert!(matches!(err, CheckError::Reserve("full")));
    }

    fn span(trace: &[u8], id: &[u8]) -> Span {
        Span {
            trace_id: trace.to_vec(),
            span_id: id.to_vec(),
            name: "chat".to_owned(),
            ..Span::default()
        }
    }

    fn traces(spans: Vec<Span>) -> ExportTraceServiceRequest {
        ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans,
                    ..ScopeSpans::default()
                }],
                ..ResourceSpans::default()
            }],
        }
    }

    #[test]
    fn valid_spans_pass_untouched() {
        let req = traces(vec![span(&[1; 16], &[2; 8]), span(&[3; 16], &[4; 8])]);
        let c = check(Signal::Traces, Encoding::Protobuf, &req.encode_to_vec()).unwrap();
        assert_eq!(
            c,
            Checked {
                accepted: 2,
                ..Checked::default()
            }
        );
        let resp = response(Signal::Traces, Encoding::Protobuf, &c);
        assert!(
            resp.is_empty(),
            "no partial success field when nothing is rejected"
        );
        assert_eq!(response(Signal::Traces, Encoding::Json, &c), b"{}");
    }

    #[test]
    fn invalid_spans_are_rejected_and_filtered_out() {
        let req = traces(vec![
            span(&[1; 16], &[2; 8]),
            span(&[0; 16], &[2; 8]),
            span(&[1; 15], &[2; 8]),
            span(&[1; 16], &[]),
        ]);
        let c = check(Signal::Traces, Encoding::Protobuf, &req.encode_to_vec()).unwrap();
        assert_eq!((c.accepted, c.rejected), (1, 3));
        let kept = ExportTraceServiceRequest::decode(c.filtered.as_deref().unwrap()).unwrap();
        assert_eq!(kept, traces(vec![span(&[1; 16], &[2; 8])]));

        let resp =
            ExportTraceServiceResponse::decode(&*response(Signal::Traces, Encoding::Protobuf, &c))
                .unwrap();
        let partial = resp.partial_success.unwrap();
        assert_eq!(partial.rejected_spans, 3);
        assert!(partial.error_message.contains("3 span(s) rejected"));

        let json: serde_json::Value =
            serde_json::from_slice(&response(Signal::Traces, Encoding::Json, &c)).unwrap();
        assert_eq!(json["partialSuccess"]["rejectedSpans"], "3");
    }

    #[test]
    fn all_rejected_means_nothing_to_store() {
        let req = traces(vec![span(&[0; 16], &[0; 8])]);
        let c = check(Signal::Traces, Encoding::Protobuf, &req.encode_to_vec()).unwrap();
        assert_eq!((c.accepted, c.rejected), (0, 1));
        assert!(c.filtered.is_none());
    }

    #[test]
    fn logs_allow_missing_ids_but_not_wrong_lengths() {
        let rec = |t: &[u8], s: &[u8]| LogRecord {
            trace_id: t.to_vec(),
            span_id: s.to_vec(),
            ..LogRecord::default()
        };
        let req = ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                scope_logs: vec![ScopeLogs {
                    log_records: vec![rec(&[], &[]), rec(&[1; 16], &[1; 8]), rec(&[1; 3], &[])],
                    ..ScopeLogs::default()
                }],
                ..ResourceLogs::default()
            }],
        };
        let c = check(Signal::Logs, Encoding::Protobuf, &req.encode_to_vec()).unwrap();
        assert_eq!((c.accepted, c.rejected), (2, 1));
    }

    #[test]
    fn nameless_metrics_are_rejected_by_data_point() {
        let metric = |name: &str, points: usize| Metric {
            name: name.to_owned(),
            data: Some(Data::Gauge(Gauge {
                data_points: vec![NumberDataPoint::default(); points],
            })),
            ..Metric::default()
        };
        let req = ExportMetricsServiceRequest {
            resource_metrics: vec![ResourceMetrics {
                scope_metrics: vec![ScopeMetrics {
                    metrics: vec![metric("tokens", 3), metric("", 2)],
                    ..ScopeMetrics::default()
                }],
                ..ResourceMetrics::default()
            }],
        };
        let c = check(Signal::Metrics, Encoding::Protobuf, &req.encode_to_vec()).unwrap();
        assert_eq!((c.accepted, c.rejected), (3, 2));
        let json: serde_json::Value =
            serde_json::from_slice(&response(Signal::Metrics, Encoding::Json, &c)).unwrap();
        assert_eq!(json["partialSuccess"]["rejectedDataPoints"], "2");
    }

    #[test]
    fn otlp_json_with_hex_ids_and_string_ints() {
        let body = br#"{
          "resourceSpans": [{
            "resource": {"attributes": [{"key": "service.name", "value": {"stringValue": "agent"}}]},
            "scopeSpans": [{
              "scope": {"name": "openinference"},
              "spans": [{
                "traceId": "5b8efff798038103d269b633813fc60c",
                "spanId": "eee19b7ec3c1b174",
                "parentSpanId": "",
                "name": "chat gpt-5",
                "kind": 3,
                "startTimeUnixNano": "1733300000000000000",
                "endTimeUnixNano": "1733300001000000000",
                "attributes": [
                  {"key": "gen_ai.usage.input_tokens", "value": {"intValue": "512"}},
                  {"key": "gen_ai.request.temperature", "value": {"doubleValue": 0.2}},
                  {"key": "some.future.field", "value": {"stringValue": "x"}}
                ],
                "status": {"code": 1},
                "unknownFieldFromANewerSdk": true
              }]
            }]
          }]
        }"#;
        let c = check(Signal::Traces, Encoding::Json, body).unwrap();
        assert_eq!((c.accepted, c.rejected), (1, 0));
    }

    #[test]
    fn garbage_is_a_decode_error() {
        assert!(check(Signal::Traces, Encoding::Json, b"{not json").is_err());
        assert!(check(Signal::Traces, Encoding::Json, br#"{"resourceSpans": 5}"#).is_err());
        assert!(check(Signal::Logs, Encoding::Protobuf, &[0xff, 0xff, 0xff]).is_err());
        let bad_hex = br#"{"resourceSpans":[{"scopeSpans":[{"spans":[{"traceId":"zz"}]}]}]}"#;
        assert!(check(Signal::Traces, Encoding::Json, bad_hex).is_err());
    }

    #[test]
    fn status_bodies() {
        let s = Status::decode(&*status_body(Encoding::Protobuf, 3, "bad")).unwrap();
        assert_eq!((s.code, s.message.as_str()), (3, "bad"));
        let j: serde_json::Value =
            serde_json::from_slice(&status_body(Encoding::Json, 3, "bad")).unwrap();
        assert_eq!(j["code"], 3);
        assert_eq!(j["message"], "bad");
    }
}
