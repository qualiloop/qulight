//! Checking and counting a request in place, without decoding it into owned structs.
//!
//! Most requests are valid and have nothing to reject: then the write-ahead log keeps the
//! body as received and all that is needed is a yes and a count. Decoding into the
//! `opentelemetry-proto` structs for that costs dozens of allocations per span, and under
//! concurrency the allocator, not the CPU, sets the pace. So the body is walked as it
//! lies:
//!
//! - protobuf: a wire-format walk over the OTLP schema that applies the same rules as
//!   `prost` (wire types per field, UTF-8 strings, varint limits, nesting limit, last
//!   value wins for singular fields, oneof replacement) without allocating;
//! - JSON (traces and logs): `serde` mirror types with the same field names, attributes
//!   and value rules as the `opentelemetry-proto` types, whose strings and lists are
//!   checked and counted but never stored.
//!
//! The walk only ever answers "accepted, this many items" or "take the full path": any
//! error, any rejected item and anything it does not handle (JSON metrics, JSON
//! `bytesValue`) goes to the full decode, which then gives the answer and the error text.
//! So the fast path can only be wrong by accepting something the full decode refuses;
//! the differential tests at the end of this file guard exactly that.

use qulight_wal::record::{Encoding, Signal};

/// Items in a request that passed in place, or `None` when the full decode must decide
/// (invalid body, rejected items, or a shape this walk does not handle).
pub(crate) fn accepted(signal: Signal, encoding: Encoding, body: &[u8]) -> Option<u64> {
    match encoding {
        Encoding::Protobuf => proto::accepted(signal, body),
        Encoding::Json => json::accepted(signal, body),
    }
}

/// Whether [`accepted`] can answer for this kind of request at all.
pub(crate) fn handles(signal: Signal, encoding: Encoding) -> bool {
    !matches!((signal, encoding), (Signal::Metrics, Encoding::Json))
}

mod proto {
    use qulight_wal::record::Signal;

    /// `prost`'s recursion limit: messages nested deeper than this do not decode.
    const RECURSION_LIMIT: usize = 100;

    /// OTLP message types (traces, logs, metrics and what they share).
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
        Status,
        LogRecord,
        Metric,
        Gauge,
        Sum,
        Histogram,
        ExpHistogram,
        Summary,
        NumberPoint,
        HistogramPoint,
        ExpHistogramPoint,
        Buckets,
        SummaryPoint,
        ValueAtQuantile,
        Exemplar,
        KeyValue,
        AnyValue,
        ArrayValue,
        KeyValueList,
    }

    /// What a known field holds, as far as its wire format goes.
    #[derive(Debug, Clone, Copy)]
    enum Kind {
        /// int32, int64, uint32, uint64, sint32, bool, enum: wire type 0.
        Varint,
        /// fixed64, sfixed64, double: wire type 1.
        Fixed64,
        /// fixed32, float: wire type 5.
        Fixed32,
        /// string: wire type 2, valid UTF-8.
        Str,
        /// bytes: wire type 2.
        Bytes,
        /// A message, singular or repeated: wire type 2.
        Msg(Ty),
        /// Repeated varint: wire type 0, or 2 when packed.
        RepVarint,
        /// Repeated fixed64 or double: wire type 1, or 2 when packed.
        RepFixed64,
    }

    /// The field table, from the `opentelemetry-proto` 0.33 message definitions.
    #[allow(
        clippy::match_same_arms,
        clippy::unnested_or_patterns,
        reason = "one (message, field) pair per row reads like the proto files"
    )]
    fn field(ty: Ty, number: u32) -> Option<Kind> {
        use Kind::{Bytes, Fixed32, Fixed64, Msg, RepFixed64, RepVarint, Str, Varint};
        Some(match (ty, number) {
            (Ty::TraceRequest, 1) => Msg(Ty::ResourceSpans),
            (Ty::LogsRequest, 1) => Msg(Ty::ResourceLogs),
            (Ty::MetricsRequest, 1) => Msg(Ty::ResourceMetrics),

            (Ty::ResourceSpans | Ty::ResourceLogs | Ty::ResourceMetrics, 1) => Msg(Ty::Resource),
            (Ty::ResourceSpans, 2) => Msg(Ty::ScopeSpans),
            (Ty::ResourceLogs, 2) => Msg(Ty::ScopeLogs),
            (Ty::ResourceMetrics, 2) => Msg(Ty::ScopeMetrics),
            (Ty::ResourceSpans | Ty::ResourceLogs | Ty::ResourceMetrics, 3) => Str,

            (Ty::Resource, 1) => Msg(Ty::KeyValue),
            (Ty::Resource, 2) => Varint,
            (Ty::Resource, 3) => Msg(Ty::EntityRef),
            (Ty::EntityRef, 1..=4) => Str,

            (Ty::ScopeSpans | Ty::ScopeLogs | Ty::ScopeMetrics, 1) => Msg(Ty::Scope),
            (Ty::ScopeSpans, 2) => Msg(Ty::Span),
            (Ty::ScopeLogs, 2) => Msg(Ty::LogRecord),
            (Ty::ScopeMetrics, 2) => Msg(Ty::Metric),
            (Ty::ScopeSpans | Ty::ScopeLogs | Ty::ScopeMetrics, 3) => Str,

            (Ty::Scope, 1 | 2) => Str,
            (Ty::Scope, 3) => Msg(Ty::KeyValue),
            (Ty::Scope, 4) => Varint,

            (Ty::Span, 1 | 2 | 4) => Bytes,
            (Ty::Span, 3 | 5) => Str,
            (Ty::Span, 6 | 10 | 12 | 14) => Varint,
            (Ty::Span, 7 | 8) => Fixed64,
            (Ty::Span, 9) => Msg(Ty::KeyValue),
            (Ty::Span, 11) => Msg(Ty::Event),
            (Ty::Span, 13) => Msg(Ty::Link),
            (Ty::Span, 15) => Msg(Ty::Status),
            (Ty::Span, 16) => Fixed32,

            (Ty::Event, 1) => Fixed64,
            (Ty::Event, 2) => Str,
            (Ty::Event, 3) => Msg(Ty::KeyValue),
            (Ty::Event, 4) => Varint,

            (Ty::Link, 1 | 2) => Bytes,
            (Ty::Link, 3) => Str,
            (Ty::Link, 4) => Msg(Ty::KeyValue),
            (Ty::Link, 5) => Varint,
            (Ty::Link, 6) => Fixed32,

            (Ty::Status, 2) => Str,
            (Ty::Status, 3) => Varint,

            (Ty::LogRecord, 1 | 11) => Fixed64,
            (Ty::LogRecord, 2 | 7) => Varint,
            (Ty::LogRecord, 3 | 12) => Str,
            (Ty::LogRecord, 5) => Msg(Ty::AnyValue),
            (Ty::LogRecord, 6) => Msg(Ty::KeyValue),
            (Ty::LogRecord, 8) => Fixed32,
            (Ty::LogRecord, 9 | 10) => Bytes,

            (Ty::Metric, 1..=3) => Str,
            (Ty::Metric, 12) => Msg(Ty::KeyValue),
            (Ty::Metric, 5) => Msg(Ty::Gauge),
            (Ty::Metric, 7) => Msg(Ty::Sum),
            (Ty::Metric, 9) => Msg(Ty::Histogram),
            (Ty::Metric, 10) => Msg(Ty::ExpHistogram),
            (Ty::Metric, 11) => Msg(Ty::Summary),

            (Ty::Gauge | Ty::Sum, 1) => Msg(Ty::NumberPoint),
            (Ty::Sum, 2 | 3) => Varint,
            (Ty::Histogram, 1) => Msg(Ty::HistogramPoint),
            (Ty::ExpHistogram, 1) => Msg(Ty::ExpHistogramPoint),
            (Ty::Histogram | Ty::ExpHistogram, 2) => Varint,
            (Ty::Summary, 1) => Msg(Ty::SummaryPoint),

            (Ty::NumberPoint, 7) => Msg(Ty::KeyValue),
            (Ty::NumberPoint, 2 | 3 | 4 | 6) => Fixed64,
            (Ty::NumberPoint, 5) => Msg(Ty::Exemplar),
            (Ty::NumberPoint, 8) => Varint,

            (Ty::HistogramPoint, 9) => Msg(Ty::KeyValue),
            (Ty::HistogramPoint, 2 | 3 | 4 | 5 | 11 | 12) => Fixed64,
            (Ty::HistogramPoint, 6 | 7) => RepFixed64,
            (Ty::HistogramPoint, 8) => Msg(Ty::Exemplar),
            (Ty::HistogramPoint, 10) => Varint,

            (Ty::ExpHistogramPoint, 1) => Msg(Ty::KeyValue),
            (Ty::ExpHistogramPoint, 2 | 3 | 4 | 5 | 7 | 12 | 13 | 14) => Fixed64,
            (Ty::ExpHistogramPoint, 6 | 10) => Varint,
            (Ty::ExpHistogramPoint, 8 | 9) => Msg(Ty::Buckets),
            (Ty::ExpHistogramPoint, 11) => Msg(Ty::Exemplar),
            (Ty::Buckets, 1) => Varint,
            (Ty::Buckets, 2) => RepVarint,

            (Ty::SummaryPoint, 7) => Msg(Ty::KeyValue),
            (Ty::SummaryPoint, 2..=5) => Fixed64,
            (Ty::SummaryPoint, 6) => Msg(Ty::ValueAtQuantile),
            (Ty::SummaryPoint, 8) => Varint,
            (Ty::ValueAtQuantile, 1 | 2) => Fixed64,

            (Ty::Exemplar, 7) => Msg(Ty::KeyValue),
            (Ty::Exemplar, 2 | 3 | 6) => Fixed64,
            (Ty::Exemplar, 4 | 5) => Bytes,

            (Ty::KeyValue, 1) => Str,
            (Ty::KeyValue, 2) => Msg(Ty::AnyValue),
            (Ty::KeyValue, 3) => Varint,
            (Ty::AnyValue, 1) => Str,
            (Ty::AnyValue, 2 | 3 | 8) => Varint,
            (Ty::AnyValue, 4) => Fixed64,
            (Ty::AnyValue, 5) => Msg(Ty::ArrayValue),
            (Ty::AnyValue, 6) => Msg(Ty::KeyValueList),
            (Ty::AnyValue, 7) => Bytes,
            (Ty::ArrayValue, 1) => Msg(Ty::AnyValue),
            (Ty::KeyValueList, 1) => Msg(Ty::KeyValue),

            _ => return None,
        })
    }

    /// The body is not something `prost` would decode, or not something this walk
    /// answers for. The full path decides.
    struct Slow;

    /// A varint as `prost` reads it: at most 10 bytes, and a 10th byte of 0 or 1.
    fn varint(buf: &[u8], pos: &mut usize) -> Result<u64, Slow> {
        let mut value = 0u64;
        for count in 0..10 {
            let &byte = buf.get(*pos).ok_or(Slow)?;
            *pos += 1;
            value |= u64::from(byte & 0x7f) << (count * 7);
            if byte < 0x80 {
                if count == 9 && byte >= 2 {
                    return Err(Slow);
                }
                return Ok(value);
            }
        }
        Err(Slow)
    }

    fn take<'a>(buf: &'a [u8], pos: &mut usize, n: u64) -> Result<&'a [u8], Slow> {
        let start = *pos;
        let end = usize::try_from(n)
            .ok()
            .and_then(|n| start.checked_add(n))
            .filter(|&end| end <= buf.len())
            .ok_or(Slow)?;
        *pos = end;
        Ok(&buf[start..end])
    }

    /// What a message adds up to: accepted items below it, or for a data point
    /// container (gauge, sum, ...) its number of points.
    struct Out {
        items: u64,
    }

    fn valid_id(id: &[u8], len: usize) -> bool {
        id.len() == len && id.iter().any(|&b| b != 0)
    }

    fn valid_optional_id(id: &[u8], len: usize) -> bool {
        id.is_empty() || id.len() == len
    }

    /// Walks one message. `depth` is how many messages enclose it.
    #[allow(
        clippy::too_many_lines,
        reason = "one loop over the wire format, with the per-type bookkeeping inline"
    )]
    fn walk(buf: &[u8], ty: Ty, depth: usize) -> Result<Out, Slow> {
        let mut items = 0u64;
        // Singular bytes and string fields: the last occurrence wins, as in prost.
        let (mut first, mut second): (&[u8], &[u8]) = (&[], &[]);
        // Metric data oneof: the field number of the current variant and its points.
        let (mut variant, mut points) = (0u32, 0u64);
        let mut pos = 0;
        while pos < buf.len() {
            let key = varint(buf, &mut pos)?;
            if key > u64::from(u32::MAX) {
                return Err(Slow);
            }
            let wire = key & 7;
            #[allow(
                clippy::cast_possible_truncation,
                reason = "key fits in u32, checked above"
            )]
            let number = (key as u32) >> 3;
            if number == 0 {
                return Err(Slow);
            }
            let kind = field(ty, number);
            match (wire, kind) {
                (0, None | Some(Kind::Varint | Kind::RepVarint)) => {
                    varint(buf, &mut pos)?;
                }
                (1, None | Some(Kind::Fixed64 | Kind::RepFixed64)) => {
                    take(buf, &mut pos, 8)?;
                }
                (5, None | Some(Kind::Fixed32)) => {
                    take(buf, &mut pos, 4)?;
                }
                (2, _) => {
                    let len = varint(buf, &mut pos)?;
                    let inner = take(buf, &mut pos, len)?;
                    match kind {
                        None | Some(Kind::Bytes) => {}
                        Some(Kind::Str) => {
                            std::str::from_utf8(inner).map_err(|_| Slow)?;
                        }
                        Some(Kind::RepVarint) => {
                            let mut p = 0;
                            while p < inner.len() {
                                varint(inner, &mut p)?;
                            }
                        }
                        Some(Kind::RepFixed64) => {
                            if !inner.len().is_multiple_of(8) {
                                return Err(Slow);
                            }
                        }
                        Some(Kind::Varint | Kind::Fixed64 | Kind::Fixed32) => return Err(Slow),
                        Some(Kind::Msg(child)) => {
                            if depth >= RECURSION_LIMIT {
                                return Err(Slow);
                            }
                            let out = walk(inner, child, depth + 1)?;
                            match (ty, number) {
                                (Ty::Metric, 5 | 7 | 9 | 10 | 11) => {
                                    // prost merges a repeat of the same variant and
                                    // replaces a different one.
                                    if variant == number {
                                        points += out.items;
                                    } else {
                                        (variant, points) = (number, out.items);
                                    }
                                }
                                (
                                    Ty::Gauge
                                    | Ty::Sum
                                    | Ty::Histogram
                                    | Ty::ExpHistogram
                                    | Ty::Summary,
                                    1,
                                ) => items += 1,
                                _ => items += out.items,
                            }
                        }
                    }
                    match (ty, number) {
                        (Ty::Span | Ty::Metric, 1) | (Ty::LogRecord, 9) => first = inner,
                        (Ty::Span, 2) | (Ty::LogRecord, 10) => second = inner,
                        _ => {}
                    }
                }
                // Groups (3, 4) are refused by the cost scan; 6 and 7 are not wire types;
                // anything else is a known field with the wrong wire type.
                _ => return Err(Slow),
            }
        }
        match ty {
            Ty::Span => {
                if !(valid_id(first, 16) && valid_id(second, 8)) {
                    return Err(Slow);
                }
                items = 1;
            }
            Ty::LogRecord => {
                if !(valid_optional_id(first, 16) && valid_optional_id(second, 8)) {
                    return Err(Slow);
                }
                items = 1;
            }
            Ty::Metric => {
                // A nameless metric is rejected or dropped: the full path handles that.
                if first.is_empty() {
                    return Err(Slow);
                }
                items = points;
            }
            _ => {}
        }
        Ok(Out { items })
    }

    pub(super) fn accepted(signal: Signal, body: &[u8]) -> Option<u64> {
        let ty = match signal {
            Signal::Traces => Ty::TraceRequest,
            Signal::Logs => Ty::LogsRequest,
            Signal::Metrics => Ty::MetricsRequest,
        };
        walk(body, ty, 0).ok().map(|out| out.items)
    }
}

mod json {
    //! Mirrors of the `opentelemetry-proto` 0.33 serde types for traces and logs. Field
    //! names, order, `rename_all`, `default` and the `deserialize_with` rules are copied
    //! from the generated types, so `serde` accepts and refuses exactly the same input;
    //! only the storage differs: strings and lists are checked and counted, not kept.

    #![allow(
        dead_code,
        reason = "mirror fields exist so serde checks them; most are never read"
    )]
    #![allow(
        clippy::struct_field_names,
        reason = "field names must match the mirrored types for serde"
    )]

    use std::fmt;
    use std::marker::PhantomData;

    use qulight_wal::record::Signal;
    use serde::Deserialize;
    use serde::de::{self, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};

    /// Accepted items under a value, and whether any item would be rejected.
    #[derive(Debug, Default, Clone, Copy)]
    pub(super) struct Tally {
        items: u64,
        rejected: bool,
    }

    impl std::ops::AddAssign for Tally {
        fn add_assign(&mut self, other: Self) {
            self.items += other.items;
            self.rejected |= other.rejected;
        }
    }

    trait Tallied {
        fn tally(&self) -> Tally {
            Tally::default()
        }
    }

    /// A `String` field: checked to be a string, not kept.
    #[derive(Debug, Default)]
    struct Str;

    impl<'de> Deserialize<'de> for Str {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl Visitor<'_> for V {
                type Value = Str;
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a string")
                }
                fn visit_str<E: de::Error>(self, _: &str) -> Result<Str, E> {
                    Ok(Str)
                }
                fn visit_bytes<E: de::Error>(self, v: &[u8]) -> Result<Str, E> {
                    std::str::from_utf8(v)
                        .map(|_| Str)
                        .map_err(|_| E::invalid_value(de::Unexpected::Bytes(v), &self))
                }
            }
            d.deserialize_string(V)
        }
    }

    impl Tallied for Str {}

    /// A `Vec<T>` field: every element is deserialized, tallied and dropped.
    struct Seq<T> {
        tally: Tally,
        element: PhantomData<fn() -> T>,
    }

    impl<T> Default for Seq<T> {
        fn default() -> Self {
            Self {
                tally: Tally::default(),
                element: PhantomData,
            }
        }
    }

    impl<'de, T: Deserialize<'de> + Tallied> Deserialize<'de> for Seq<T> {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V<T>(PhantomData<fn() -> T>);
            impl<'de, T: Deserialize<'de> + Tallied> Visitor<'de> for V<T> {
                type Value = Seq<T>;
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a sequence")
                }
                fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Seq<T>, A::Error> {
                    let mut out = Seq::default();
                    while let Some(item) = seq.next_element::<T>()? {
                        out.tally += item.tally();
                    }
                    Ok(out)
                }
            }
            d.deserialize_seq(V(PhantomData))
        }
    }

    impl<T> Tallied for Seq<T> {
        fn tally(&self) -> Tally {
            self.tally
        }
    }

    impl<T: Tallied> Tallied for Option<T> {
        fn tally(&self) -> Tally {
            self.as_ref().map_or_else(Tally::default, Tallied::tally)
        }
    }

    /// A hex id: its decoded length and whether any byte is non-zero.
    #[derive(Debug, Default, Clone, Copy)]
    struct Id {
        len: usize,
        nonzero: bool,
    }

    /// As `deserialize_from_hex_string` (`const_hex::decode`): even length counting an
    /// optional `0x` or `0X` prefix, then hex digits only.
    fn hex_id<'de, D: Deserializer<'de>>(d: D) -> Result<Id, D::Error> {
        struct V;
        impl Visitor<'_> for V {
            type Value = Id;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a string representing hex-encoded bytes")
            }
            fn visit_str<E: de::Error>(self, value: &str) -> Result<Id, E> {
                let bytes = value.as_bytes();
                if !bytes.len().is_multiple_of(2) {
                    return Err(E::custom("odd number of digits"));
                }
                let digits = match bytes {
                    [b'0', b'x' | b'X', rest @ ..] => rest,
                    _ => bytes,
                };
                if !digits.iter().all(u8::is_ascii_hexdigit) {
                    return Err(E::custom("invalid hex character"));
                }
                Ok(Id {
                    len: digits.len() / 2,
                    nonzero: digits.iter().any(|&b| b != b'0'),
                })
            }
        }
        d.deserialize_str(V)
    }

    /// As `deserialize_string_to_u64`.
    fn string_to_u64<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
        struct V;
        impl Visitor<'_> for V {
            type Value = u64;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a u64 integer or a string containing a u64 integer")
            }
            fn visit_u64<E: de::Error>(self, value: u64) -> Result<u64, E> {
                Ok(value)
            }
            fn visit_i64<E: de::Error>(self, value: i64) -> Result<u64, E> {
                u64::try_from(value).map_err(|_| E::custom("i64 value is out of range for u64"))
            }
            fn visit_str<E: de::Error>(self, value: &str) -> Result<u64, E> {
                value.parse::<u64>().map_err(de::Error::custom)
            }
        }
        d.deserialize_any(V)
    }

    /// `intValue`: an untagged `i64` or string holding an `i64`.
    struct Int;

    impl<'de> Deserialize<'de> for Int {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl Visitor<'_> for V {
                type Value = Int;
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("an i64 or a string holding one")
                }
                fn visit_i64<E: de::Error>(self, _: i64) -> Result<Int, E> {
                    Ok(Int)
                }
                fn visit_u64<E: de::Error>(self, v: u64) -> Result<Int, E> {
                    i64::try_from(v)
                        .map(|_| Int)
                        .map_err(|_| E::custom("out of range"))
                }
                fn visit_str<E: de::Error>(self, v: &str) -> Result<Int, E> {
                    v.parse::<i64>().map(|_| Int).map_err(de::Error::custom)
                }
            }
            d.deserialize_any(V)
        }
    }

    /// `bytesValue`: a string that `base64` 0.22's standard engine decodes, as in
    /// `deserialize_from_value`. Checked a slice at a time into a stack buffer: a
    /// middle slice is whole 4-character groups without padding, which always decode, so
    /// only the last slice can fail on length, padding or trailing bits, as the whole
    /// string would.
    struct Base64;

    fn valid_base64(text: &[u8]) -> bool {
        use base64_otlp::Engine as _;
        const SLICE: usize = 1024;
        let mut out = [0u8; SLICE / 4 * 3];
        let mut rest = text;
        while rest.len() > SLICE {
            let (head, tail) = rest.split_at(SLICE);
            if head.contains(&b'=') {
                return false;
            }
            if base64_otlp::engine::general_purpose::STANDARD
                .decode_slice(head, &mut out)
                .is_err()
            {
                return false;
            }
            rest = tail;
        }
        base64_otlp::engine::general_purpose::STANDARD
            .decode_slice(rest, &mut out)
            .is_ok()
    }

    impl<'de> Deserialize<'de> for Base64 {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl Visitor<'_> for V {
                type Value = Base64;
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a base64 string")
                }
                fn visit_str<E: de::Error>(self, v: &str) -> Result<Base64, E> {
                    if valid_base64(v.as_bytes()) {
                        Ok(Base64)
                    } else {
                        Err(E::custom("invalid base64"))
                    }
                }
                fn visit_bytes<E: de::Error>(self, v: &[u8]) -> Result<Base64, E> {
                    match std::str::from_utf8(v) {
                        Ok(s) => self.visit_str(s),
                        Err(_) => Err(E::invalid_value(de::Unexpected::Bytes(v), &self)),
                    }
                }
            }
            d.deserialize_string(V)
        }
    }

    /// `AnyValue`. The generated type flattens `deserialize_from_value`, which reads the
    /// object's entries in order, keeps the last recognised one that is not null and
    /// skips unknown keys. The same here, streaming.
    struct AnyValue;

    enum AnyKey {
        String,
        Bool,
        Int,
        Double,
        Array,
        Kvlist,
        Bytes,
        Other,
    }

    impl<'de> Deserialize<'de> for AnyKey {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl Visitor<'_> for V {
                type Value = AnyKey;
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a key")
                }
                fn visit_str<E: de::Error>(self, v: &str) -> Result<AnyKey, E> {
                    Ok(match v {
                        "stringValue" => AnyKey::String,
                        "boolValue" => AnyKey::Bool,
                        "intValue" => AnyKey::Int,
                        "doubleValue" => AnyKey::Double,
                        "arrayValue" => AnyKey::Array,
                        "kvlistValue" => AnyKey::Kvlist,
                        "bytesValue" => AnyKey::Bytes,
                        _ => AnyKey::Other,
                    })
                }
            }
            d.deserialize_string(V)
        }
    }

    impl<'de> Deserialize<'de> for AnyValue {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = AnyValue;
                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a JSON object for AnyValue")
                }
                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<AnyValue, A::Error> {
                    while let Some(key) = map.next_key::<AnyKey>()? {
                        match key {
                            AnyKey::String => {
                                map.next_value::<Option<Str>>()?;
                            }
                            AnyKey::Bool => {
                                map.next_value::<Option<bool>>()?;
                            }
                            AnyKey::Int => {
                                map.next_value::<Option<Int>>()?;
                            }
                            AnyKey::Double => {
                                map.next_value::<Option<f64>>()?;
                            }
                            AnyKey::Array => {
                                map.next_value::<Option<ArrayValue>>()?;
                            }
                            AnyKey::Kvlist => {
                                map.next_value::<Option<KeyValueList>>()?;
                            }
                            AnyKey::Bytes => {
                                map.next_value::<Option<Base64>>()?;
                            }
                            AnyKey::Other => {
                                map.next_value::<IgnoredAny>()?;
                            }
                        }
                    }
                    Ok(AnyValue)
                }
            }
            d.deserialize_map(V)
        }
    }

    impl Tallied for AnyValue {}

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct ArrayValue {
        values: Seq<AnyValue>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct KeyValueList {
        values: Seq<KeyValue>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct KeyValue {
        key: Str,
        value: Option<AnyValue>,
        #[serde(default)]
        key_strindex: i32,
    }

    impl Tallied for KeyValue {}

    #[derive(Deserialize, Default)]
    #[serde(rename_all = "camelCase")]
    #[serde(default)]
    struct InstrumentationScope {
        name: Str,
        version: Str,
        attributes: Seq<KeyValue>,
        dropped_attributes_count: u32,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct EntityRef {
        schema_url: Str,
        r#type: Str,
        id_keys: Seq<Str>,
        description_keys: Seq<Str>,
    }

    impl Tallied for EntityRef {}

    #[derive(Deserialize, Default)]
    #[serde(rename_all = "camelCase")]
    #[serde(default)]
    struct Resource {
        attributes: Seq<KeyValue>,
        dropped_attributes_count: u32,
        entity_refs: Seq<EntityRef>,
    }

    #[derive(Deserialize, Default)]
    #[serde(rename_all = "camelCase")]
    #[serde(default)]
    pub(super) struct ExportTraceServiceRequest {
        resource_spans: Seq<ResourceSpans>,
    }

    #[derive(Deserialize, Default)]
    #[serde(rename_all = "camelCase")]
    #[serde(default)]
    struct ResourceSpans {
        resource: Option<Resource>,
        scope_spans: Seq<ScopeSpans>,
        schema_url: Str,
    }

    impl Tallied for ResourceSpans {
        fn tally(&self) -> Tally {
            self.scope_spans.tally()
        }
    }

    #[derive(Deserialize, Default)]
    #[serde(rename_all = "camelCase")]
    #[serde(default)]
    struct ScopeSpans {
        scope: Option<InstrumentationScope>,
        spans: Seq<Span>,
        schema_url: Str,
    }

    impl Tallied for ScopeSpans {
        fn tally(&self) -> Tally {
            self.spans.tally()
        }
    }

    #[derive(Deserialize, Default)]
    #[serde(rename_all = "camelCase")]
    #[serde(default)]
    struct Span {
        #[serde(deserialize_with = "hex_id")]
        trace_id: Id,
        #[serde(deserialize_with = "hex_id")]
        span_id: Id,
        trace_state: Str,
        #[serde(deserialize_with = "hex_id")]
        parent_span_id: Id,
        flags: u32,
        name: Str,
        kind: i32,
        #[serde(deserialize_with = "string_to_u64")]
        start_time_unix_nano: u64,
        #[serde(deserialize_with = "string_to_u64")]
        end_time_unix_nano: u64,
        attributes: Seq<KeyValue>,
        dropped_attributes_count: u32,
        events: Seq<Event>,
        dropped_events_count: u32,
        links: Seq<Link>,
        dropped_links_count: u32,
        status: Option<Status>,
    }

    impl Tallied for Span {
        fn tally(&self) -> Tally {
            let ok = self.trace_id.len == 16
                && self.trace_id.nonzero
                && self.span_id.len == 8
                && self.span_id.nonzero;
            Tally {
                items: u64::from(ok),
                rejected: !ok,
            }
        }
    }

    #[derive(Deserialize, Default)]
    #[serde(rename_all = "camelCase")]
    #[serde(default)]
    struct Event {
        #[serde(deserialize_with = "string_to_u64")]
        time_unix_nano: u64,
        name: Str,
        attributes: Seq<KeyValue>,
        dropped_attributes_count: u32,
    }

    impl Tallied for Event {}

    #[derive(Deserialize, Default)]
    #[serde(rename_all = "camelCase")]
    #[serde(default)]
    struct Link {
        #[serde(deserialize_with = "hex_id")]
        trace_id: Id,
        #[serde(deserialize_with = "hex_id")]
        span_id: Id,
        trace_state: Str,
        attributes: Seq<KeyValue>,
        dropped_attributes_count: u32,
        flags: u32,
    }

    impl Tallied for Link {}

    #[derive(Deserialize, Default)]
    #[serde(rename_all = "camelCase")]
    #[serde(default)]
    struct Status {
        message: Str,
        code: i32,
    }

    #[derive(Deserialize, Default)]
    #[serde(rename_all = "camelCase")]
    #[serde(default)]
    pub(super) struct ExportLogsServiceRequest {
        resource_logs: Seq<ResourceLogs>,
    }

    #[derive(Deserialize, Default)]
    #[serde(rename_all = "camelCase")]
    #[serde(default)]
    struct ResourceLogs {
        resource: Option<Resource>,
        scope_logs: Seq<ScopeLogs>,
        schema_url: Str,
    }

    impl Tallied for ResourceLogs {
        fn tally(&self) -> Tally {
            self.scope_logs.tally()
        }
    }

    #[derive(Deserialize, Default)]
    #[serde(rename_all = "camelCase")]
    #[serde(default)]
    struct ScopeLogs {
        scope: Option<InstrumentationScope>,
        log_records: Seq<LogRecord>,
        schema_url: Str,
    }

    impl Tallied for ScopeLogs {
        fn tally(&self) -> Tally {
            self.log_records.tally()
        }
    }

    #[derive(Deserialize, Default)]
    #[serde(rename_all = "camelCase")]
    #[serde(default)]
    struct LogRecord {
        #[serde(deserialize_with = "string_to_u64")]
        time_unix_nano: u64,
        #[serde(deserialize_with = "string_to_u64")]
        observed_time_unix_nano: u64,
        severity_number: i32,
        severity_text: Str,
        body: Option<AnyValue>,
        attributes: Seq<KeyValue>,
        dropped_attributes_count: u32,
        flags: u32,
        #[serde(deserialize_with = "hex_id")]
        trace_id: Id,
        #[serde(deserialize_with = "hex_id")]
        span_id: Id,
        event_name: Str,
    }

    impl Tallied for LogRecord {
        fn tally(&self) -> Tally {
            let ok = (self.trace_id.len == 0 || self.trace_id.len == 16)
                && (self.span_id.len == 0 || self.span_id.len == 8);
            Tally {
                items: u64::from(ok),
                rejected: !ok,
            }
        }
    }

    pub(super) fn accepted(signal: Signal, body: &[u8]) -> Option<u64> {
        let tally = match signal {
            Signal::Traces => serde_json::from_slice::<ExportTraceServiceRequest>(body)
                .ok()?
                .resource_spans
                .tally(),
            Signal::Logs => serde_json::from_slice::<ExportLogsServiceRequest>(body)
                .ok()?
                .resource_logs
                .tally(),
            Signal::Metrics => return None,
        };
        (!tally.rejected).then_some(tally.items)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code fails loudly")]

    use super::*;
    use crate::otlp;
    use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
    use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
    use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
    use opentelemetry_proto::tonic::common::v1::{
        AnyValue, ArrayValue, KeyValue, KeyValueList, any_value,
    };
    use opentelemetry_proto::tonic::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
    use opentelemetry_proto::tonic::metrics::v1::{
        Gauge, Metric, NumberDataPoint, ResourceMetrics, ScopeMetrics, Sum, metric::Data,
    };
    use opentelemetry_proto::tonic::trace::v1::span::{Event, Link};
    use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span, Status};
    use proptest::prelude::*;
    use prost::Message;

    const SIGNALS: [Signal; 3] = [Signal::Traces, Signal::Logs, Signal::Metrics];
    const ENCODINGS: [Encoding; 2] = [Encoding::Protobuf, Encoding::Json];

    /// The full path's answer: accepted count when nothing is rejected, else `None`.
    fn full(signal: Signal, encoding: Encoding, body: &[u8]) -> Option<u64> {
        if crate::cost::estimate(signal, encoding, body).is_err() {
            return None;
        }
        let c = otlp::check(signal, encoding, body, |_| Ok::<(), ()>(())).ok()?;
        (c.rejected == 0 && c.filtered.is_none()).then_some(c.accepted)
    }

    /// The fast path never accepts what the full path refuses, and agrees on the count.
    fn agree(signal: Signal, encoding: Encoding, body: &[u8]) -> Result<(), TestCaseError> {
        if let Some(n) = accepted(signal, encoding, body) {
            prop_assert_eq!(
                full(signal, encoding, body),
                Some(n),
                "{:?} {:?} {}",
                signal,
                encoding,
                String::from_utf8_lossy(body)
            );
        }
        Ok(())
    }

    fn agree_all(body: &[u8]) -> Result<(), TestCaseError> {
        for signal in SIGNALS {
            for encoding in ENCODINGS {
                agree(signal, encoding, body)?;
            }
        }
        Ok(())
    }

    fn any_value() -> impl Strategy<Value = AnyValue> {
        let leaf = prop_oneof![
            "[ -~]{0,8}".prop_map(any_value::Value::StringValue),
            any::<bool>().prop_map(any_value::Value::BoolValue),
            any::<i64>().prop_map(any_value::Value::IntValue),
            (-1e6f64..1e6).prop_map(any_value::Value::DoubleValue),
            prop::collection::vec(any::<u8>(), 0..4).prop_map(any_value::Value::BytesValue),
        ]
        .prop_map(|v| AnyValue { value: Some(v) });
        leaf.prop_recursive(3, 12, 3, |inner| {
            prop_oneof![
                prop::collection::vec(inner.clone(), 0..3).prop_map(|values| AnyValue {
                    value: Some(any_value::Value::ArrayValue(ArrayValue { values })),
                }),
                prop::collection::vec(("[a-z]{0,4}", inner), 0..3).prop_map(|kvs| AnyValue {
                    value: Some(any_value::Value::KvlistValue(KeyValueList {
                        values: kvs
                            .into_iter()
                            .map(|(key, v)| KeyValue {
                                key,
                                value: Some(v),
                                ..KeyValue::default()
                            })
                            .collect(),
                    })),
                }),
            ]
        })
    }

    fn attributes() -> impl Strategy<Value = Vec<KeyValue>> {
        prop::collection::vec(
            ("[a-z.]{0,8}", prop::option::of(any_value())).prop_map(|(key, value)| KeyValue {
                key,
                value,
                ..KeyValue::default()
            }),
            0..3,
        )
    }

    fn id(len: usize) -> impl Strategy<Value = Vec<u8>> {
        prop_oneof![
            6 => prop::collection::vec(any::<u8>(), len..=len),
            1 => Just(vec![0; len]),
            1 => prop::collection::vec(any::<u8>(), 0..20),
        ]
    }

    fn span() -> impl Strategy<Value = Span> {
        (
            id(16),
            id(8),
            "[ -~]{0,8}",
            attributes(),
            0usize..2,
            0usize..2,
            any::<u64>(),
        )
            .prop_map(
                |(trace_id, span_id, name, attributes, events, links, t)| Span {
                    trace_id: trace_id.clone(),
                    span_id: span_id.clone(),
                    name,
                    attributes,
                    start_time_unix_nano: t,
                    events: vec![
                        Event {
                            name: "e".to_owned(),
                            ..Event::default()
                        };
                        events
                    ],
                    links: vec![
                        Link {
                            trace_id,
                            span_id,
                            ..Link::default()
                        };
                        links
                    ],
                    status: Some(Status {
                        message: "m".to_owned(),
                        code: 2,
                    }),
                    ..Span::default()
                },
            )
    }

    fn traces() -> impl Strategy<Value = ExportTraceServiceRequest> {
        prop::collection::vec(prop::collection::vec(span(), 0..4), 0..3).prop_map(|scopes| {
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

    fn logs() -> impl Strategy<Value = ExportLogsServiceRequest> {
        prop::collection::vec(
            (
                prop_oneof![Just(Vec::new()), id(16)],
                prop_oneof![Just(Vec::new()), id(8)],
                prop::option::of(any_value()),
                attributes(),
            ),
            0..5,
        )
        .prop_map(|recs| ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                scope_logs: vec![ScopeLogs {
                    log_records: recs
                        .into_iter()
                        .map(|(trace_id, span_id, body, attributes)| LogRecord {
                            trace_id,
                            span_id,
                            body,
                            attributes,
                            ..LogRecord::default()
                        })
                        .collect(),
                    ..ScopeLogs::default()
                }],
                ..ResourceLogs::default()
            }],
        })
    }

    fn metrics() -> impl Strategy<Value = ExportMetricsServiceRequest> {
        prop::collection::vec(("[a-z]{0,3}", 0usize..4, any::<bool>()), 0..5).prop_map(|ms| {
            ExportMetricsServiceRequest {
                resource_metrics: vec![ResourceMetrics {
                    scope_metrics: vec![ScopeMetrics {
                        metrics: ms
                            .into_iter()
                            .map(|(name, n, gauge)| Metric {
                                name,
                                data: Some(if gauge {
                                    Data::Gauge(Gauge {
                                        data_points: vec![NumberDataPoint::default(); n],
                                    })
                                } else {
                                    Data::Sum(Sum {
                                        data_points: vec![NumberDataPoint::default(); n],
                                        ..Sum::default()
                                    })
                                }),
                                ..Metric::default()
                            })
                            .collect(),
                        ..ScopeMetrics::default()
                    }],
                    ..ResourceMetrics::default()
                }],
            }
        })
    }

    /// Small edits that keep JSON mostly well formed but bend its types.
    fn json_edits() -> impl Strategy<Value = Vec<(prop::sample::Index, &'static str)>> {
        prop::collection::vec(
            (
                any::<prop::sample::Index>(),
                prop::sample::select(vec![
                    "null",
                    "0",
                    "-1",
                    "1.5",
                    "\"\"",
                    "\"0x\"",
                    "[]",
                    "{}",
                    "true",
                    "\"zz\"",
                    "\"18446744073709551616\"",
                    "9223372036854775808",
                    "\"+5\"",
                    ",",
                    "]",
                    "}",
                    "\"x\":1,",
                    "\"name\":\"a\",",
                    "\"bytesValue\":\"AA==\",",
                    "\"intValue\":\"7\",",
                    "\"traceId\":\"00\",",
                ]),
            ),
            1..4,
        )
    }

    fn edit(body: &[u8], edits: &[(prop::sample::Index, &str)]) -> Vec<u8> {
        let mut out = body.to_vec();
        for (at, text) in edits {
            let i = at.index(out.len() + 1);
            out.splice(i..i, text.bytes());
        }
        out
    }

    #[test]
    fn corpus_bodies_pass_and_agree() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/corpus");
        let mut seen = 0;
        let mut stack = vec![root];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                let signal = match name.as_str() {
                    "traces.json" => Signal::Traces,
                    "logs.json" => Signal::Logs,
                    _ => continue,
                };
                let body = std::fs::read(&path).unwrap();
                let full = full(signal, Encoding::Json, &body);
                assert_eq!(
                    accepted(signal, Encoding::Json, &body),
                    full,
                    "{}",
                    path.display()
                );
                seen += 1;
            }
        }
        assert!(seen > 5, "corpus not found");
    }

    #[test]
    fn rejected_items_take_the_full_path() {
        let bad = |trace: &[u8]| ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans: vec![Span {
                        trace_id: trace.to_vec(),
                        span_id: vec![1; 8],
                        ..Span::default()
                    }],
                    ..ScopeSpans::default()
                }],
                ..ResourceSpans::default()
            }],
        };
        for encoding in ENCODINGS {
            let body = |r: &ExportTraceServiceRequest| match encoding {
                Encoding::Protobuf => r.encode_to_vec(),
                Encoding::Json => serde_json::to_vec(r).unwrap(),
            };
            assert_eq!(
                accepted(Signal::Traces, encoding, &body(&bad(&[1; 16]))),
                Some(1)
            );
            assert_eq!(
                accepted(Signal::Traces, encoding, &body(&bad(&[0; 16]))),
                None
            );
            assert_eq!(
                accepted(Signal::Traces, encoding, &body(&bad(&[1; 15]))),
                None
            );
        }
    }

    #[test]
    fn protobuf_last_id_wins_and_oneof_replaces() {
        // Span with trace_id twice: first bad, then good.
        let mut span = Vec::new();
        for (tag, value) in [
            (0x0a, vec![0u8; 16]),
            (0x0a, vec![1; 16]),
            (0x12, vec![1; 8]),
        ] {
            span.push(tag);
            prost::encoding::encode_varint(value.len() as u64, &mut span);
            span.extend_from_slice(&value);
        }
        let wrap = |tag: u8, inner: &[u8]| {
            let mut out = vec![tag];
            prost::encoding::encode_varint(inner.len() as u64, &mut out);
            out.extend_from_slice(inner);
            out
        };
        let body = wrap(0x0a, &wrap(0x12, &wrap(0x12, &span)));
        assert_eq!(full(Signal::Traces, Encoding::Protobuf, &body), Some(1));
        assert_eq!(accepted(Signal::Traces, Encoding::Protobuf, &body), Some(1));

        // Metric: gauge with 2 points, then sum with 1 point: prost keeps the sum.
        let point = wrap(0x0a, &[]);
        let gauge = wrap(0x2a, &[point.clone(), point.clone()].concat());
        let sum = wrap(0x3a, &point);
        let metric = [wrap(0x0a, b"m"), gauge.clone(), sum, gauge].concat();
        let body = wrap(0x0a, &wrap(0x12, &wrap(0x12, &metric)));
        let n = full(Signal::Metrics, Encoding::Protobuf, &body);
        assert_eq!(n, Some(2));
        assert_eq!(accepted(Signal::Metrics, Encoding::Protobuf, &body), n);
    }

    #[test]
    fn json_any_value_rules() {
        let wrap = |value: &str| {
            format!(
                r#"{{"resourceSpans":[{{"scopeSpans":[{{"spans":[{{"traceId":"5b8efff798038103d269b633813fc60c","spanId":"eee19b7ec3c1b174","attributes":[{{"key":"k","value":{value}}}]}}]}}]}}]}}"#
            )
        };
        for value in [
            r#"{"stringValue":"a","stringValue":null}"#,
            r#"{"intValue":"12"}"#,
            r#"{"intValue":12}"#,
            r#"{"intValue":"x"}"#,
            r#"{"intValue":1.5}"#,
            r#"{"intValue":9223372036854775808}"#,
            r#"{"doubleValue":"NaN"}"#,
            r#"{"doubleValue":3}"#,
            r#"{"unknown":[1,{"a":2}],"boolValue":true}"#,
            r#"{"arrayValue":{"values":[{"intValue":1},{}]}}"#,
            r#"{"arrayValue":{}}"#,
            r#"{"kvlistValue":{"values":[{"key":"a"}]}}"#,
            r#"{"kvlistValue":{"values":[{"value":{}}]}}"#,
            r#"{"bytesValue":"AAE="}"#,
            r#"{"bytesValue":"AAE"}"#,
            r#"{"bytesValue":"AB=="}"#,
            r#"{"bytesValue":"===="}"#,
            r#"{"bytesValue":""}"#,
            r#"{"bytesValue":null}"#,
            r#"{"bytesValue":"AA=="}"#,
            "[]",
            "null",
            "{}",
        ] {
            let body = wrap(value);
            let full = full(Signal::Traces, Encoding::Json, body.as_bytes());
            let fast = accepted(Signal::Traces, Encoding::Json, body.as_bytes());
            assert_eq!(fast, full, "{value}");
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]

        #[test]
        fn valid_requests_agree(t in traces(), l in logs(), m in metrics()) {
            // A nameless metric is dropped even with no points to reject: the fast path
            // leaves that to the full path, so it may say less there.
            let nameless = m.resource_metrics.iter()
                .flat_map(|r| &r.scope_metrics)
                .flat_map(|s| &s.metrics)
                .any(|m| m.name.is_empty());
            if nameless {
                agree(Signal::Metrics, Encoding::Protobuf, &m.encode_to_vec())?;
            }
            for (signal, pb, json) in [
                (Signal::Traces, t.encode_to_vec(), serde_json::to_vec(&t).unwrap()),
                (Signal::Logs, l.encode_to_vec(), serde_json::to_vec(&l).unwrap()),
                (Signal::Metrics, m.encode_to_vec(), serde_json::to_vec(&m).unwrap()),
            ] {
                if signal == Signal::Metrics && nameless {
                    continue;
                }
                // Protobuf: the fast path answers whenever nothing is rejected.
                prop_assert_eq!(
                    accepted(signal, Encoding::Protobuf, &pb),
                    full(signal, Encoding::Protobuf, &pb)
                );
                agree(signal, Encoding::Json, &json)?;
            }
        }

        #[test]
        fn damaged_protobuf_never_fools_it(
            t in traces(),
            flips in prop::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 1..6),
            cut in any::<prop::sample::Index>(),
        ) {
            let mut body = t.encode_to_vec();
            if !body.is_empty() {
                for (at, byte) in &flips {
                    let i = at.index(body.len());
                    body[i] = *byte;
                }
                agree_all(&body)?;
                body.truncate(cut.index(body.len()));
                agree_all(&body)?;
            }
        }

        #[test]
        fn bent_json_never_fools_it(t in traces(), l in logs(), edits in json_edits()) {
            for body in [serde_json::to_vec(&t).unwrap(), serde_json::to_vec(&l).unwrap()] {
                agree_all(&edit(&body, &edits))?;
            }
        }

        #[test]
        fn base64_rules_match(text in "[A-Za-z0-9+/=]{0,8}", long in 0usize..3000, pad in "={0,3}") {
            for s in [text, format!("{}{pad}", "QUJD".repeat(long / 4)), "A".repeat(long)] {
                let body = format!(
                    r#"{{"resourceLogs":[{{"scopeLogs":[{{"logRecords":[{{"body":{{"bytesValue":"{s}"}}}}]}}]}}]}}"#
                );
                prop_assert_eq!(
                    accepted(Signal::Logs, Encoding::Json, body.as_bytes()),
                    full(Signal::Logs, Encoding::Json, body.as_bytes()),
                    "{}", s
                );
            }
        }

        #[test]
        fn random_bytes_never_fool_it(body in prop::collection::vec(any::<u8>(), 0..512)) {
            agree_all(&body)?;
        }

        #[test]
        fn json_like_text_never_fools_it(
            body in r#"[\[\]{}",:a-zA-Z0-9\\ ]{0,256}"#,
        ) {
            agree_all(body.as_bytes())?;
        }
    }
}
