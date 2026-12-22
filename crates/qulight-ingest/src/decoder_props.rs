//! Property tests for the OTLP decoders and the decode cost scan: random and damaged bodies
//! never panic, and for well-formed requests the counts, the filtering and the cost
//! estimate hold. This stands in for a cargo-fuzz target and runs on stable with
//! `cargo test`; raise `PROPTEST_CASES` for a longer run.

#![allow(clippy::unwrap_used, reason = "test code fails loudly")]

use std::mem::size_of;

use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue, any_value};
use opentelemetry_proto::tonic::logs::v1::ResourceLogs;
use opentelemetry_proto::tonic::metrics::v1::ResourceMetrics;
use opentelemetry_proto::tonic::trace::v1::span::Event;
use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span};
use proptest::prelude::*;
use prost::Message;
use qulight_wal::record::{Encoding, Signal};

use crate::{cost, otlp};

const SIGNALS: [Signal; 3] = [Signal::Traces, Signal::Logs, Signal::Metrics];
const ENCODINGS: [Encoding; 2] = [Encoding::Protobuf, Encoding::Json];

/// [`otlp::check`] with no memory limit.
fn check(signal: Signal, encoding: Encoding, body: &[u8]) -> Result<otlp::Checked, String> {
    otlp::check(signal, encoding, body, |_| Ok::<(), ()>(())).map_err(|e| match e {
        otlp::CheckError::Invalid(m) => m,
        otlp::CheckError::Reserve(()) => String::new(),
    })
}

fn all_decoders(body: &[u8]) {
    for signal in SIGNALS {
        for encoding in ENCODINGS {
            let _ = cost::estimate(signal, encoding, body);
            let _ = check(signal, encoding, body);
        }
    }
}

fn id(len: std::ops::RangeInclusive<usize>) -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        4 => prop::collection::vec(any::<u8>(), 16..=16),
        4 => prop::collection::vec(any::<u8>(), 8..=8),
        1 => prop::collection::vec(any::<u8>(), len),
        1 => Just(Vec::new()),
    ]
}

fn attribute() -> impl Strategy<Value = KeyValue> {
    ("[a-z.]{0,12}", any::<i64>()).prop_map(|(key, n)| KeyValue {
        key,
        value: Some(AnyValue {
            value: Some(any_value::Value::IntValue(n)),
        }),
        ..KeyValue::default()
    })
}

fn span() -> impl Strategy<Value = Span> {
    (
        id(0..=20),
        id(0..=20),
        "[ -~]{0,16}",
        prop::collection::vec(attribute(), 0..4),
        0usize..3,
    )
        .prop_map(|(trace_id, span_id, name, attributes, events)| Span {
            trace_id,
            span_id,
            name,
            attributes,
            events: vec![Event::default(); events],
            ..Span::default()
        })
}

fn traces() -> impl Strategy<Value = ExportTraceServiceRequest> {
    prop::collection::vec(prop::collection::vec(span(), 0..8), 0..4).prop_map(|scopes| {
        ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                scope_spans: scopes
                    .into_iter()
                    .map(|spans| ScopeSpans {
                        spans,
                        ..ScopeSpans::default()
                    })
                    .collect(),
                ..ResourceSpans::default()
            }],
        }
    })
}

fn valid(s: &Span) -> bool {
    s.trace_id.len() == 16
        && s.span_id.len() == 8
        && s.trace_id.iter().any(|&b| b != 0)
        && s.span_id.iter().any(|&b| b != 0)
}

fn spans(req: &ExportTraceServiceRequest) -> impl Iterator<Item = &Span> {
    req.resource_spans
        .iter()
        .flat_map(|r| &r.scope_spans)
        .flat_map(|s| &s.spans)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn random_bytes_never_panic(body in prop::collection::vec(any::<u8>(), 0..2048)) {
        all_decoders(&body);
    }

    #[test]
    fn json_like_text_never_panics(body in r#"[\[\]{}",:a-z0-9\\ ]{0,256}"#) {
        all_decoders(body.as_bytes());
    }

    #[test]
    fn damaged_requests_never_panic(
        req in traces(),
        flips in prop::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 1..8),
        cut in any::<prop::sample::Index>(),
    ) {
        for mut body in [req.encode_to_vec(), serde_json::to_vec(&req).unwrap()] {
            if body.is_empty() {
                continue;
            }
            for (at, byte) in &flips {
                let i = at.index(body.len());
                body[i] = *byte;
            }
            all_decoders(&body);
            body.truncate(cut.index(body.len()));
            all_decoders(&body);
        }
    }

    #[test]
    fn counts_filtering_and_cost_hold_for_traces(req in traces()) {
        let total = spans(&req).count() as u64;
        let good = spans(&req).filter(|s| valid(s)).count() as u64;
        let floor = total * size_of::<Span>() as u64;

        let protobuf = req.encode_to_vec();
        let json = serde_json::to_vec(&req).unwrap();
        for (encoding, body) in [(Encoding::Protobuf, &protobuf), (Encoding::Json, &json)] {
            let estimate = cost::estimate(Signal::Traces, encoding, body).unwrap();
            prop_assert!(estimate >= floor, "{:?}: {} < {}", encoding, estimate, floor);
            let checked = check(Signal::Traces, encoding, body).unwrap();
            prop_assert_eq!(checked.accepted, good);
            prop_assert_eq!(checked.rejected, total - good);
            match &checked.filtered {
                Some(kept) => {
                    let kept = ExportTraceServiceRequest::decode(&kept[..]).unwrap();
                    prop_assert!(spans(&kept).all(valid));
                    prop_assert_eq!(spans(&kept).count() as u64, good);
                }
                None => prop_assert!(good == 0 || good == total),
            }
        }
    }

    #[test]
    fn other_signals_round_trip(n in 0usize..20) {
        // Empty logs and metrics requests of any size decode and cost nothing per item.
        let logs = ExportLogsServiceRequest { resource_logs: vec![ResourceLogs::default(); n] };
        let metrics = ExportMetricsServiceRequest { resource_metrics: vec![ResourceMetrics::default(); n] };
        let checked = check(Signal::Logs, Encoding::Protobuf, &logs.encode_to_vec()).unwrap();
        prop_assert_eq!(checked.accepted, 0);
        let checked =
            check(Signal::Metrics, Encoding::Protobuf, &metrics.encode_to_vec()).unwrap();
        prop_assert_eq!(checked.accepted, 0);
        prop_assert!(cost::estimate(Signal::Logs, Encoding::Protobuf, &logs.encode_to_vec()).is_ok());
    }
}
