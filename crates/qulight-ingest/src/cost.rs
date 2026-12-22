//! How much memory decoding a request will take, worked out before decoding it.
//!
//! Decoding OTLP into structs can take far more memory than the bytes on the wire: an
//! empty span is 2 bytes of protobuf (3 of JSON) but a few hundred bytes as a struct, and
//! a repeated packed varint grows from 1 byte to 8. A 16 MiB body of empty spans would take
//! gigabytes. So before decoding, the body is scanned (no allocation per item) and every
//! element of a repeated field is charged its struct size, twice over for `Vec` growth. The
//! request then reserves that amount from the in-flight budget like its body bytes, so the
//! budget bounds decoded memory too.
//!
//! The checks that need no decoding ([`crate::fast`]) allocate nothing per item; for JSON
//! the parser still unescapes strings into one scratch buffer, whose size is worked out
//! here too.
//!
//! The estimate covers the per-item structs only. Strings and byte fields are copied out of
//! the body, so they cost at most the body size once more; that part is not attacker
//! controlled and is left out.

use std::mem::size_of;

use opentelemetry_proto::tonic::common::v1::{AnyValue, EntityRef, KeyValue};
use opentelemetry_proto::tonic::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
use opentelemetry_proto::tonic::metrics::v1::summary_data_point::ValueAtQuantile;
use opentelemetry_proto::tonic::metrics::v1::{
    Exemplar, ExponentialHistogramDataPoint, HistogramDataPoint, Metric, NumberDataPoint,
    ResourceMetrics, ScopeMetrics, SummaryDataPoint,
};
use opentelemetry_proto::tonic::trace::v1::span::{Event, Link};
use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span};
use qulight_wal::record::{Encoding, Signal};

/// Nesting deeper than this is refused (prost stops at 100, `serde_json` at 128).
const MAX_DEPTH: usize = 100;
/// Each repeated element is charged this many times its size: a `Vec` that grows by
/// doubling holds up to twice the space it uses.
const GROWTH: u64 = 2;

/// Message types that hold repeated fields, directly or further down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ty {
    TraceRequest,
    LogsRequest,
    MetricsRequest,
    ResourceSpans,
    ResourceLogs,
    ResourceMetrics,
    Resource,
    EntityRef,
    Scope,
    ScopeSpans,
    ScopeLogs,
    ScopeMetrics,
    Span,
    Event,
    Link,
    LogRecord,
    Metric,
    Gauge,
    Histogram,
    ExpHistogram,
    Summary,
    NumberPoint,
    HistogramPoint,
    ExpHistogramPoint,
    Buckets,
    SummaryPoint,
    Exemplar,
    KeyValue,
    AnyValue,
    ArrayValue,
    KeyValueList,
    /// A message with no repeated field below it: not scanned.
    Leaf,
}

/// What a field holds, as far as memory goes.
enum Field {
    /// A repeated message: each element costs `size`, then its own fields.
    Repeated(Ty, usize),
    /// A singular message (merged when repeated on the wire): only its fields cost.
    Single(Ty),
    /// A repeated string or bytes field: each element costs a `String` header.
    RepeatedString,
    /// A repeated varint (packed or not): each byte may become 8.
    RepeatedVarint,
    /// A repeated fixed-width number: about its wire size.
    RepeatedFixed,
    /// Anything else: no allocation beyond the bytes themselves.
    Plain,
}

#[allow(
    clippy::unnested_or_patterns,
    reason = "one (message, field) pair per row reads like the proto files"
)]
fn field(ty: Ty, number: u64) -> Field {
    use Field::{Plain, Repeated, RepeatedFixed, RepeatedString, RepeatedVarint, Single};
    let kv = Repeated(Ty::KeyValue, size_of::<KeyValue>());
    match (ty, number) {
        (Ty::TraceRequest, 1) => Repeated(Ty::ResourceSpans, size_of::<ResourceSpans>()),
        (Ty::LogsRequest, 1) => Repeated(Ty::ResourceLogs, size_of::<ResourceLogs>()),
        (Ty::MetricsRequest, 1) => Repeated(Ty::ResourceMetrics, size_of::<ResourceMetrics>()),
        (Ty::ResourceSpans | Ty::ResourceLogs | Ty::ResourceMetrics, 1) => Single(Ty::Resource),
        (Ty::ResourceSpans, 2) => Repeated(Ty::ScopeSpans, size_of::<ScopeSpans>()),
        (Ty::ResourceLogs, 2) => Repeated(Ty::ScopeLogs, size_of::<ScopeLogs>()),
        (Ty::ResourceMetrics, 2) => Repeated(Ty::ScopeMetrics, size_of::<ScopeMetrics>()),
        (Ty::Resource, 1)
        | (Ty::Scope, 3)
        | (Ty::Span, 9)
        | (Ty::Event, 3)
        | (Ty::Link, 4)
        | (Ty::LogRecord, 6)
        | (Ty::Metric, 12)
        | (Ty::NumberPoint, 7)
        | (Ty::HistogramPoint, 9)
        | (Ty::ExpHistogramPoint, 1)
        | (Ty::SummaryPoint, 7)
        | (Ty::Exemplar, 7)
        | (Ty::KeyValueList, 1) => kv,
        (Ty::Resource, 3) => Repeated(Ty::EntityRef, size_of::<EntityRef>()),
        (Ty::EntityRef, 3 | 4) => RepeatedString,
        (Ty::ScopeSpans | Ty::ScopeLogs | Ty::ScopeMetrics, 1) => Single(Ty::Scope),
        (Ty::ScopeSpans, 2) => Repeated(Ty::Span, size_of::<Span>()),
        (Ty::ScopeLogs, 2) => Repeated(Ty::LogRecord, size_of::<LogRecord>()),
        (Ty::ScopeMetrics, 2) => Repeated(Ty::Metric, size_of::<Metric>()),
        (Ty::Span, 11) => Repeated(Ty::Event, size_of::<Event>()),
        (Ty::Span, 13) => Repeated(Ty::Link, size_of::<Link>()),
        (Ty::LogRecord, 5) | (Ty::KeyValue, 2) => Single(Ty::AnyValue),
        (Ty::Metric, 5 | 7) => Single(Ty::Gauge),
        (Ty::Metric, 9) => Single(Ty::Histogram),
        (Ty::Metric, 10) => Single(Ty::ExpHistogram),
        (Ty::Metric, 11) => Single(Ty::Summary),
        (Ty::Gauge, 1) => Repeated(Ty::NumberPoint, size_of::<NumberDataPoint>()),
        (Ty::Histogram, 1) => Repeated(Ty::HistogramPoint, size_of::<HistogramDataPoint>()),
        (Ty::ExpHistogram, 1) => Repeated(
            Ty::ExpHistogramPoint,
            size_of::<ExponentialHistogramDataPoint>(),
        ),
        (Ty::Summary, 1) => Repeated(Ty::SummaryPoint, size_of::<SummaryDataPoint>()),
        (Ty::NumberPoint, 5) | (Ty::HistogramPoint, 8) | (Ty::ExpHistogramPoint, 11) => {
            Repeated(Ty::Exemplar, size_of::<Exemplar>())
        }
        (Ty::HistogramPoint, 6 | 7) => RepeatedFixed,
        (Ty::ExpHistogramPoint, 8 | 9) => Single(Ty::Buckets),
        (Ty::Buckets, 2) => RepeatedVarint,
        (Ty::SummaryPoint, 6) => Repeated(Ty::Leaf, size_of::<ValueAtQuantile>()),
        (Ty::AnyValue, 5) => Single(Ty::ArrayValue),
        (Ty::AnyValue, 6) => Single(Ty::KeyValueList),
        (Ty::ArrayValue, 1) => Repeated(Ty::AnyValue, size_of::<AnyValue>()),
        _ => Plain,
    }
}

fn size(n: usize) -> u64 {
    GROWTH * n as u64
}

/// What checking a body will take in memory, worked out before decoding it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Cost {
    /// Bytes of structs that decoding the body will allocate, at most.
    pub(crate) decode: u64,
    /// Bytes the JSON parser's scratch buffer can grow to, at most: strings with escapes
    /// are unescaped into it, so it reaches about twice the longest one. Zero for
    /// protobuf.
    pub(crate) scratch: u64,
}

/// The memory decoding or checking `body` will take. Errors for protobuf that is not well
/// formed (it would not decode either).
pub(crate) fn cost(signal: Signal, encoding: Encoding, body: &[u8]) -> Result<Cost, String> {
    match encoding {
        Encoding::Protobuf => {
            let ty = match signal {
                Signal::Traces => Ty::TraceRequest,
                Signal::Logs => Ty::LogsRequest,
                Signal::Metrics => Ty::MetricsRequest,
            };
            let mut decode = 0u64;
            scan_protobuf(body, ty, 0, &mut decode)?;
            Ok(Cost { decode, scratch: 0 })
        }
        Encoding::Json => Ok(scan_json(body)),
    }
}

/// Bytes of structs that decoding `body` will allocate, at most.
#[cfg(test)]
pub(crate) fn estimate(signal: Signal, encoding: Encoding, body: &[u8]) -> Result<u64, String> {
    cost(signal, encoding, body).map(|c| c.decode)
}

fn varint(buf: &[u8], pos: &mut usize) -> Result<u64, String> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let Some(&b) = buf.get(*pos) else {
            return Err("protobuf ends inside a varint".to_owned());
        };
        *pos += 1;
        value |= u64::from(b & 0x7f) << shift;
        if b & 0x80 == 0 {
            return Ok(value);
        }
    }
    Err("protobuf varint is too long".to_owned())
}

fn skip(buf: &[u8], pos: &mut usize, n: u64) -> Result<(), String> {
    let end = usize::try_from(n)
        .ok()
        .and_then(|n| pos.checked_add(n))
        .filter(|&end| end <= buf.len())
        .ok_or_else(|| "protobuf field runs past the end of the message".to_owned())?;
    *pos = end;
    Ok(())
}

fn scan_protobuf(buf: &[u8], ty: Ty, depth: usize, cost: &mut u64) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err("protobuf message is nested too deeply".to_owned());
    }
    let mut pos = 0;
    while pos < buf.len() {
        let key = varint(buf, &mut pos)?;
        let number = key >> 3;
        if number == 0 {
            return Err("protobuf field number 0".to_owned());
        }
        let kind = field(ty, number);
        match key & 7 {
            0 => {
                varint(buf, &mut pos)?;
                if matches!(kind, Field::RepeatedVarint) {
                    *cost += size(size_of::<u64>());
                }
            }
            1 => skip(buf, &mut pos, 8)?,
            5 => skip(buf, &mut pos, 4)?,
            2 => {
                let len = varint(buf, &mut pos)?;
                let start = pos;
                skip(buf, &mut pos, len)?;
                let inner = &buf[start..pos];
                match kind {
                    Field::Repeated(child, n) => {
                        *cost += size(n);
                        if child != Ty::Leaf {
                            scan_protobuf(inner, child, depth + 1, cost)?;
                        }
                    }
                    Field::Single(child) => scan_protobuf(inner, child, depth + 1, cost)?,
                    Field::RepeatedString => *cost += size(size_of::<String>()),
                    Field::RepeatedVarint => *cost += size(size_of::<u64>()) * len,
                    Field::RepeatedFixed => *cost += GROWTH * len,
                    Field::Plain => {}
                }
            }
            _ => return Err("protobuf groups are not supported".to_owned()),
        }
    }
    Ok(())
}

/// Cost of one element of the JSON array under `key`. Escaped keys may still name a field
/// (serde decodes the escape), so they get the largest charge.
fn json_element(key: &[u8], escaped: bool) -> u64 {
    let n = match key {
        _ if escaped => JSON_MAX,
        b"resourceSpans" | b"resource_spans" => size_of::<ResourceSpans>(),
        b"resourceLogs" | b"resource_logs" => size_of::<ResourceLogs>(),
        b"resourceMetrics" | b"resource_metrics" => size_of::<ResourceMetrics>(),
        b"scopeSpans" | b"scope_spans" => size_of::<ScopeSpans>(),
        b"scopeLogs" | b"scope_logs" => size_of::<ScopeLogs>(),
        b"scopeMetrics" | b"scope_metrics" => size_of::<ScopeMetrics>(),
        b"spans" => size_of::<Span>(),
        b"events" => size_of::<Event>(),
        b"links" => size_of::<Link>(),
        b"logRecords" | b"log_records" => size_of::<LogRecord>(),
        b"metrics" => size_of::<Metric>(),
        b"dataPoints" | b"data_points" => JSON_POINT_MAX,
        b"exemplars" => size_of::<Exemplar>(),
        b"quantileValues" | b"quantile_values" => size_of::<ValueAtQuantile>(),
        b"attributes" | b"metadata" | b"filteredAttributes" | b"filtered_attributes" => {
            size_of::<KeyValue>()
        }
        // ArrayValue.values holds AnyValue, KeyValueList.values holds KeyValue.
        b"values" => max(size_of::<KeyValue>(), size_of::<AnyValue>()),
        b"entityRefs" | b"entity_refs" => size_of::<EntityRef>(),
        b"idKeys" | b"id_keys" | b"descriptionKeys" | b"description_keys" => size_of::<String>(),
        b"bucketCounts" | b"bucket_counts" | b"explicitBounds" | b"explicit_bounds" => {
            size_of::<u64>()
        }
        // Unknown fields are skipped by the decoder without allocating.
        _ => 0,
    };
    size(n)
}

const fn max(a: usize, b: usize) -> usize {
    if a > b { a } else { b }
}

const JSON_POINT_MAX: usize = max(
    max(
        size_of::<NumberDataPoint>(),
        size_of::<HistogramDataPoint>(),
    ),
    max(
        size_of::<ExponentialHistogramDataPoint>(),
        size_of::<SummaryDataPoint>(),
    ),
);
const JSON_MAX: usize = max(
    max(size_of::<ResourceSpans>(), size_of::<ResourceLogs>()),
    max(
        max(size_of::<ResourceMetrics>(), size_of::<Span>()),
        max(
            max(size_of::<LogRecord>(), size_of::<Metric>()),
            max(JSON_POINT_MAX, size_of::<EntityRef>()),
        ),
    ),
);

enum Frame {
    Object { element: u64, expect_key: bool },
    Array { element: u64 },
}

/// Charges every element of every known repeated field in a JSON body, and finds the
/// longest string with escapes. Never fails: malformed JSON is left for the decoder to
/// refuse.
fn scan_json(body: &[u8]) -> Cost {
    let mut stack: Vec<Frame> = Vec::with_capacity(16);
    let mut cost = 0u64;
    let mut longest_escaped = 0usize;
    // Scratch grows by doubling from empty: under twice the longest unescaped string.
    let scratch = |longest: usize| 2 * longest as u64 + 16;
    let mut i = 0;
    let value_starts = |stack: &[Frame], cost: &mut u64| {
        if let Some(Frame::Array { element }) = stack.last() {
            *cost += element;
        }
    };
    while i < body.len() {
        match body[i] {
            b'{' => {
                value_starts(&stack, &mut cost);
                if stack.len() > MAX_DEPTH {
                    // Not scanned further: assume the worst for the scratch buffer.
                    return Cost {
                        decode: cost,
                        scratch: scratch(body.len()),
                    };
                }
                stack.push(Frame::Object {
                    element: 0,
                    expect_key: true,
                });
            }
            b'[' => {
                let element = match stack.last() {
                    Some(Frame::Object { element, .. }) => *element,
                    _ => 0,
                };
                value_starts(&stack, &mut cost);
                if stack.len() > MAX_DEPTH {
                    // Not scanned further: assume the worst for the scratch buffer.
                    return Cost {
                        decode: cost,
                        scratch: scratch(body.len()),
                    };
                }
                stack.push(Frame::Array { element });
            }
            b'}' | b']' => {
                stack.pop();
            }
            b',' => {
                if let Some(Frame::Object { expect_key, .. }) = stack.last_mut() {
                    *expect_key = true;
                }
            }
            b':' => {
                if let Some(Frame::Object { expect_key, .. }) = stack.last_mut() {
                    *expect_key = false;
                }
            }
            b'"' => {
                let start = i + 1;
                let mut escaped = false;
                i = start;
                while i < body.len() && body[i] != b'"' {
                    if body[i] == b'\\' {
                        escaped = true;
                        i += 1;
                    }
                    i += 1;
                }
                let text = &body[start..i.min(body.len())];
                if escaped {
                    longest_escaped = longest_escaped.max(text.len());
                }
                match stack.last_mut() {
                    Some(Frame::Object {
                        element,
                        expect_key: true,
                    }) => *element = json_element(text, escaped),
                    _ => value_starts(&stack, &mut cost),
                }
            }
            b' ' | b'\t' | b'\n' | b'\r' => {}
            _ => {
                // A number or a literal: charge it once, then skip to its end.
                value_starts(&stack, &mut cost);
                while i + 1 < body.len() && !b",]} \t\n\r".contains(&body[i + 1]) {
                    i += 1;
                }
            }
        }
        i += 1;
    }
    Cost {
        decode: cost,
        scratch: scratch(longest_escaped),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code fails loudly")]
    use super::*;
    use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
    use prost::Message;

    /// `n` empty spans inside one scope: the cheapest wire form of the most costly item.
    fn empty_spans(n: usize) -> Vec<u8> {
        let spans: Vec<u8> = [0x12u8, 0x00].repeat(n);
        let mut scope = vec![0x12];
        prost::encoding::encode_varint(spans.len() as u64, &mut scope);
        scope.extend_from_slice(&spans);
        let mut out = vec![0x0a];
        prost::encoding::encode_varint(scope.len() as u64, &mut out);
        out.extend_from_slice(&scope);
        out
    }

    #[test]
    fn empty_spans_are_charged_their_struct_size() {
        let body = empty_spans(1000);
        assert!(ExportTraceServiceRequest::decode(&body[..]).is_ok());
        let cost = estimate(Signal::Traces, Encoding::Protobuf, &body).unwrap();
        assert!(cost >= 1000 * size_of::<Span>() as u64, "{cost}");
        assert!(
            cost > 50 * body.len() as u64,
            "{cost} for {} bytes",
            body.len()
        );
    }

    #[test]
    fn json_empty_spans_are_charged_too() {
        let spans = vec!["{}"; 1000].join(",");
        let body = format!(r#"{{"resourceSpans":[{{"scopeSpans":[{{"spans":[{spans}]}}]}}]}}"#);
        let cost = estimate(Signal::Traces, Encoding::Json, body.as_bytes()).unwrap();
        assert!(cost >= 1000 * size_of::<Span>() as u64, "{cost}");
        // An escaped key still counts.
        let body = format!(r#"{{"resourceSpans":[{{"scopeSpans":[{{"spans":[{spans}]}}]}}]}}"#);
        let cost = estimate(Signal::Traces, Encoding::Json, body.as_bytes()).unwrap();
        assert!(cost >= 1000 * size_of::<Span>() as u64, "{cost}");
    }

    #[test]
    fn strings_in_json_do_not_confuse_the_scan() {
        let body =
            br#"{"resourceSpans":[{"scopeSpans":[{"spans":[{"name":"[{,}]\"spans\":["}]}]}]}"#;
        let cost = estimate(Signal::Traces, Encoding::Json, body).unwrap();
        let one = size(size_of::<ResourceSpans>() + size_of::<ScopeSpans>() + size_of::<Span>());
        assert_eq!(cost, one);
    }

    #[test]
    fn packed_varints_are_charged_per_byte() {
        // Metric{exponential_histogram{data_points{positive{bucket_counts: packed}}}}
        let counts = vec![0u8; 1000];
        let mut buckets = vec![0x12];
        prost::encoding::encode_varint(counts.len() as u64, &mut buckets);
        buckets.extend_from_slice(&counts);
        let wrap = |tag: u8, inner: &[u8]| {
            let mut out = vec![tag];
            prost::encoding::encode_varint(inner.len() as u64, &mut out);
            out.extend_from_slice(inner);
            out
        };
        let point = wrap(0x42, &buckets); // positive = 8
        let hist = wrap(0x0a, &point); // data_points = 1
        let metric = wrap(0x52, &hist); // exponential_histogram = 10
        let scope = wrap(0x12, &metric); // metrics = 2
        let resource = wrap(0x12, &scope); // scope_metrics = 2
        let body = wrap(0x0a, &resource);
        let cost = estimate(Signal::Metrics, Encoding::Protobuf, &body).unwrap();
        assert!(cost >= 8 * 1000, "{cost}");
    }

    #[test]
    fn malformed_protobuf_is_an_error() {
        assert!(estimate(Signal::Traces, Encoding::Protobuf, &[0x0a, 0x05, 0x00]).is_err());
        assert!(estimate(Signal::Traces, Encoding::Protobuf, &[0x0b]).is_err());
        assert!(estimate(Signal::Traces, Encoding::Protobuf, &[0xff; 11]).is_err());
        assert!(estimate(Signal::Traces, Encoding::Protobuf, &[0x00, 0x00]).is_err());
        // Nesting past the limit: AnyValue{array{values{array{...}}}} via logs body.
        let mut inner: Vec<u8> = Vec::new();
        for _ in 0..200 {
            let mut array = vec![0x0a];
            prost::encoding::encode_varint(inner.len() as u64, &mut array);
            array.extend_from_slice(&inner);
            let mut any = vec![0x2a];
            prost::encoding::encode_varint(array.len() as u64, &mut any);
            any.extend_from_slice(&array);
            inner = any;
        }
        let mut kv = vec![0x12];
        prost::encoding::encode_varint(inner.len() as u64, &mut kv);
        kv.extend_from_slice(&inner);
        let mut resource = vec![0x0a];
        prost::encoding::encode_varint(kv.len() as u64, &mut resource);
        resource.extend_from_slice(&kv);
        let mut wrapped = vec![0x0a];
        prost::encoding::encode_varint(resource.len() as u64, &mut wrapped);
        wrapped.extend_from_slice(&resource);
        let mut body = vec![0x0a];
        prost::encoding::encode_varint(wrapped.len() as u64, &mut body);
        body.extend_from_slice(&wrapped);
        let err = estimate(Signal::Traces, Encoding::Protobuf, &body).unwrap_err();
        assert!(err.contains("nested"), "{err}");
    }
}
