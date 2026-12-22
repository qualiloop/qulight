//! Splitting a large OTLP protobuf request into several smaller ones for the log.
//!
//! One default SDK export batch of large LLM spans is tens of MB. The store reads and
//! decodes one log record at a time, so a record that size would cost the store as much
//! memory again. Before it goes to the log, a large protobuf request is cut into
//! requests of at most [`SPLIT_BYTES`] (one item larger than that stays whole), appended
//! together and acknowledged together.
//!
//! All three OTLP export requests have the same shape: the request holds resources
//! (field 1), a resource holds scopes (field 2) next to its own fields, and a scope holds
//! the items (spans, log records or metrics, field 2) next to its own fields. A piece
//! repeats the resource's and the scope's own fields and takes a run of items. Nothing is
//! copied: a piece is a list of slices of the body plus a few bytes of field headers.
//!
//! OTLP/JSON requests have the same tree under JSON keys (`resourceSpans`, `scopeSpans`,
//! `spans` and their `snake_case` forms, and the same for logs and metrics) and are split
//! the same way by [`split_json`]: a piece is `{`, the object's other members, the child
//! key and `[`, a run of the child array's elements as they lie in the body, then `]}`.

use bytes::Bytes;
use qulight_wal::record::Signal;

/// Requests larger than this are split, into pieces of about this size.
pub(crate) const SPLIT_BYTES: usize = 4 << 20;

/// A piece of the output: a range of the body, or bytes written here (field headers).
#[derive(Debug, Clone)]
enum Part {
    Body(usize, usize),
    Own(Vec<u8>),
    Static(&'static [u8]),
}

#[derive(Debug, Clone, Default)]
struct Piece {
    parts: Vec<Part>,
    len: usize,
}

impl Piece {
    fn push_body(&mut self, start: usize, end: usize) {
        self.len += end - start;
        if let Some(Part::Body(_, e)) = self.parts.last_mut()
            && *e == start
        {
            *e = end;
            return;
        }
        self.parts.push(Part::Body(start, end));
    }

    fn push_own(&mut self, bytes: Vec<u8>) {
        self.len += bytes.len();
        self.parts.push(Part::Own(bytes));
    }

    fn push_static(&mut self, bytes: &'static [u8]) {
        self.len += bytes.len();
        self.parts.push(Part::Static(bytes));
    }

    fn append(&mut self, other: Piece) {
        for p in other.parts {
            match p {
                Part::Body(a, b) => self.push_body(a, b),
                Part::Own(v) => self.push_own(v),
                Part::Static(v) => self.push_static(v),
            }
        }
    }
}

/// One field of a message: where it starts, where its value starts, where it ends, and
/// whether it is the repeated child field this level splits on.
struct Field {
    start: usize,
    value: usize,
    end: usize,
    child: bool,
}

fn varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let mut v = 0u64;
    for shift in (0..64).step_by(7) {
        let b = *buf.get(*pos)?;
        *pos += 1;
        v |= u64::from(b & 0x7f) << shift;
        if b < 0x80 {
            return Some(v);
        }
    }
    None
}

#[allow(
    clippy::cast_possible_truncation,
    reason = "takes the low 7 bits on purpose"
)]
pub(crate) fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// The fields of the message in `buf[start..end]`; `None` for anything this does not
/// understand (groups, a length past the end), in which case the request stays whole.
fn fields(buf: &[u8], start: usize, end: usize, child_no: u64) -> Option<Vec<Field>> {
    let mut out = Vec::new();
    let mut pos = start;
    while pos < end {
        let field_start = pos;
        let key = varint(buf, &mut pos)?;
        let (no, wire) = (key >> 3, key & 7);
        let value = pos;
        match wire {
            0 => {
                varint(buf, &mut pos)?;
            }
            1 => pos += 8,
            2 => {
                let len = usize::try_from(varint(buf, &mut pos)?).ok()?;
                let value_start = pos;
                pos = pos.checked_add(len)?;
                if pos > end {
                    return None;
                }
                out.push(Field {
                    start: field_start,
                    value: value_start,
                    end: pos,
                    child: no == child_no,
                });
                continue;
            }
            5 => pos += 4,
            _ => return None,
        }
        if pos > end {
            return None;
        }
        out.push(Field {
            start: field_start,
            value,
            end: pos,
            child: false,
        });
    }
    Some(out)
}

/// Splits the message in `buf[start..end]` (at `level` 0: the request, 1: a resource, 2: a
/// scope) into messages of at most `limit` bytes where possible. Returns their contents.
fn split_message(
    buf: &[u8],
    start: usize,
    end: usize,
    level: u8,
    limit: usize,
) -> Option<Vec<Piece>> {
    let child_no = if level == 0 { 1 } else { 2 };
    let fields = fields(buf, start, end, child_no)?;
    let mut header = Piece::default();
    for f in fields.iter().filter(|f| !f.child) {
        header.push_body(f.start, f.end);
    }
    let mut out: Vec<Piece> = Vec::new();
    let mut cur = header.clone();
    let mut has_child = false;
    let mut add = |piece: Piece, out: &mut Vec<Piece>, cur: &mut Piece| {
        if has_child && cur.len + piece.len > limit {
            out.push(std::mem::replace(cur, header.clone()));
        }
        cur.append(piece);
        has_child = true;
    };
    for f in fields.iter().filter(|f| f.child) {
        let whole = f.end - f.start;
        if level < 2 && header.len + whole > limit {
            // Too big as a whole: split the child and wrap each of its pieces again.
            // Each piece of the child is wrapped in this message's own fields again, plus
            // a field header of at most 6 bytes.
            let inner = limit.saturating_sub(header.len + 6).max(1);
            for sub in split_message(buf, f.value, f.end, level + 1, inner)? {
                let mut wrapped = Piece::default();
                let mut head = Vec::with_capacity(6);
                put_varint(&mut head, (child_no << 3) | 2);
                put_varint(&mut head, sub.len as u64);
                wrapped.push_own(head);
                wrapped.append(sub);
                add(wrapped, &mut out, &mut cur);
            }
        } else {
            let mut p = Piece::default();
            p.push_body(f.start, f.end);
            add(p, &mut out, &mut cur);
        }
    }
    if has_child || out.is_empty() {
        out.push(cur);
    }
    Some(out)
}

/// Cuts an OTLP protobuf export request (traces, logs or metrics) into requests of about
/// `limit` bytes. `None` when the body is not over `limit` or cannot be split (then it
/// goes to the log whole).
pub(crate) fn split(body: &Bytes, limit: usize) -> Option<Vec<Vec<Bytes>>> {
    if body.len() <= limit {
        return None;
    }
    let pieces = split_message(body, 0, body.len(), 0, limit)?;
    into_bytes(body, pieces)
}

/// Pieces may add up to at most this many times the body. Every piece repeats its
/// resource's and scope's own fields, so a resource near [`SPLIT_BYTES`] would be copied
/// once per span: a 4.5 MiB resource with 40k tiny spans would write about 180 GB to the
/// log. Past this bound the request goes to the log whole instead.
const MAX_SPLIT_GROWTH: usize = 2;

fn into_bytes(body: &Bytes, pieces: Vec<Piece>) -> Option<Vec<Vec<Bytes>>> {
    if pieces.len() < 2 {
        return None;
    }
    let total = pieces.iter().fold(0usize, |n, p| n.saturating_add(p.len));
    if total > body.len().saturating_mul(MAX_SPLIT_GROWTH) {
        return None;
    }
    Some(
        pieces
            .into_iter()
            .map(|p| {
                p.parts
                    .into_iter()
                    .map(|part| match part {
                        Part::Body(a, b) => body.slice(a..b),
                        Part::Own(v) => Bytes::from(v),
                        Part::Static(v) => Bytes::from_static(v),
                    })
                    .collect()
            })
            .collect(),
    )
}

// ---------------------------------------------------------------------------------------
// OTLP/JSON

/// The keys of the arrays a JSON request is split on, per level (request, resource,
/// scope), as the store's JSON reader accepts them.
fn json_keys(signal: Signal) -> [&'static [&'static [u8]]; 3] {
    match signal {
        Signal::Traces => [
            &[b"resourceSpans", b"resource_spans"],
            &[
                b"scopeSpans",
                b"scope_spans",
                b"instrumentationLibrarySpans",
                b"instrumentation_library_spans",
            ],
            &[b"spans"],
        ],
        Signal::Logs => [
            &[b"resourceLogs", b"resource_logs"],
            &[b"scopeLogs", b"scope_logs"],
            &[b"logRecords", b"log_records"],
        ],
        Signal::Metrics => [
            &[b"resourceMetrics", b"resource_metrics"],
            &[b"scopeMetrics", b"scope_metrics"],
            &[b"metrics"],
        ],
    }
}

fn skip_ws(buf: &[u8], mut pos: usize) -> usize {
    while matches!(buf.get(pos), Some(b' ' | b'\t' | b'\n' | b'\r')) {
        pos += 1;
    }
    pos
}

/// Whether `buf[from..end]` is only whitespace.
fn only_ws(buf: &[u8], from: usize, end: usize) -> bool {
    buf.get(from..end)
        .is_some_and(|r| r.iter().all(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r')))
}

/// The end of the string that starts at `pos` (a `"`), and whether it holds an escape.
fn string_end(buf: &[u8], pos: usize) -> Option<(usize, bool)> {
    let mut i = pos + 1;
    let mut escaped = false;
    loop {
        i += buf
            .get(i..)?
            .iter()
            .position(|&b| b == b'"' || b == b'\\')?;
        if buf[i] == b'"' {
            return Some((i + 1, escaped));
        }
        escaped = true;
        i += 2;
    }
}

/// The end of the JSON value that starts at `pos`. Only finds the end: the body was
/// checked before it gets here.
fn value_end(buf: &[u8], pos: usize) -> Option<usize> {
    match *buf.get(pos)? {
        b'"' => string_end(buf, pos).map(|(e, _)| e),
        b'{' | b'[' => {
            let mut depth = 0usize;
            let mut i = pos;
            loop {
                match *buf.get(i)? {
                    b'"' => {
                        i = string_end(buf, i)?.0;
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth = depth.checked_sub(1)?;
                        if depth == 0 {
                            return Some(i + 1);
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
        }
        _ => {
            let len = buf[pos..]
                .iter()
                .position(|b| matches!(b, b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r'))
                .unwrap_or(buf.len() - pos);
            (len > 0).then_some(pos + len)
        }
    }
}

/// The members of the object in `buf[start..end]`; `child` marks a member under one of
/// `keys`. `None` when a key holds an escape (it could spell a child key in another way)
/// or more than one member is a child: then the request stays whole.
fn json_members(buf: &[u8], start: usize, end: usize, keys: &[&[u8]]) -> Option<Vec<Field>> {
    let mut pos = skip_ws(buf, start);
    if buf.get(pos) != Some(&b'{') {
        return None;
    }
    pos = skip_ws(buf, pos + 1);
    let mut out = Vec::new();
    if buf.get(pos) == Some(&b'}') {
        return only_ws(buf, pos + 1, end).then_some(out);
    }
    loop {
        let member = pos;
        if buf.get(pos) != Some(&b'"') {
            return None;
        }
        let (key_end, escaped) = string_end(buf, pos)?;
        if escaped {
            return None;
        }
        let key = &buf[pos + 1..key_end - 1];
        pos = skip_ws(buf, key_end);
        if buf.get(pos) != Some(&b':') {
            return None;
        }
        let value = skip_ws(buf, pos + 1);
        let value_end = value_end(buf, value)?;
        out.push(Field {
            start: member,
            value,
            end: value_end,
            child: keys.contains(&key),
        });
        pos = skip_ws(buf, value_end);
        match buf.get(pos) {
            Some(b',') => pos = skip_ws(buf, pos + 1),
            Some(b'}') => break,
            _ => return None,
        }
    }
    if !only_ws(buf, pos + 1, end) || out.iter().filter(|f| f.child).count() > 1 {
        return None;
    }
    Some(out)
}

/// The elements of the array in `buf[start..end]`, as ranges.
fn json_elements(buf: &[u8], start: usize, end: usize) -> Option<Vec<(usize, usize)>> {
    if buf.get(start) != Some(&b'[') {
        return None;
    }
    let mut pos = skip_ws(buf, start + 1);
    let mut out = Vec::new();
    if buf.get(pos) == Some(&b']') {
        return (pos + 1 == end).then_some(out);
    }
    loop {
        let e = value_end(buf, pos)?;
        out.push((pos, e));
        pos = skip_ws(buf, e);
        match buf.get(pos) {
            Some(b',') => pos = skip_ws(buf, pos + 1),
            Some(b']') => break,
            _ => return None,
        }
    }
    (pos + 1 == end).then_some(out)
}

/// Splits the JSON object in `buf[start..end]` (at `level` 0: the request, 1: a resource,
/// 2: a scope) into objects of at most `limit` bytes where possible.
fn split_json_object(
    buf: &[u8],
    start: usize,
    end: usize,
    level: usize,
    limit: usize,
    keys: &[&[&[u8]]; 3],
) -> Option<Vec<Piece>> {
    let members = json_members(buf, start, end, keys[level])?;
    let Some(child) = members.iter().find(|m| m.child) else {
        let mut whole = Piece::default();
        whole.push_body(skip_ws(buf, start), end);
        return Some(vec![whole]);
    };
    // `{` + the other members + `"key":[`; each piece ends with `]}`.
    let mut head = Piece::default();
    head.push_static(b"{");
    for m in members.iter().filter(|m| !m.child) {
        head.push_body(m.start, m.end);
        head.push_static(b",");
    }
    head.push_body(child.start, child.value);
    head.push_static(b"[");
    let elements = json_elements(buf, child.value, child.end)?;
    let mut out: Vec<Piece> = Vec::new();
    let mut cur = head.clone();
    let mut has_child = false;
    let mut add = |piece: Piece, out: &mut Vec<Piece>, cur: &mut Piece| {
        if has_child && cur.len + 1 + piece.len + 2 > limit {
            let mut done = std::mem::replace(cur, head.clone());
            done.push_static(b"]}");
            out.push(done);
        } else if has_child {
            cur.push_static(b",");
        }
        cur.append(piece);
        has_child = true;
    };
    for (s, e) in elements {
        if level < 2 && head.len + (e - s) + 2 > limit {
            // Each piece of the element is wrapped in this object's own members again.
            let inner = limit.saturating_sub(head.len + 2).max(1);
            for sub in split_json_object(buf, s, e, level + 1, inner, keys)? {
                add(sub, &mut out, &mut cur);
            }
        } else {
            let mut p = Piece::default();
            p.push_body(s, e);
            add(p, &mut out, &mut cur);
        }
    }
    cur.push_static(b"]}");
    out.push(cur);
    Some(out)
}

/// Cuts an OTLP/JSON export request into requests of about `limit` bytes, like [`split`]
/// does for protobuf. `None` when the body is not over `limit` or cannot be split.
pub(crate) fn split_json(body: &Bytes, signal: Signal, limit: usize) -> Option<Vec<Vec<Bytes>>> {
    if body.len() <= limit {
        return None;
    }
    let keys = json_keys(signal);
    let pieces = split_json_object(body, 0, body.len(), 0, limit, &keys)?;
    into_bytes(body, pieces)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code fails loudly")]

    use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
    use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
    use opentelemetry_proto::tonic::common::v1::{InstrumentationScope, KeyValue};
    use opentelemetry_proto::tonic::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
    use opentelemetry_proto::tonic::resource::v1::Resource;
    use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span};
    use prost::Message;

    use super::*;

    fn kv(k: &str, v: &str) -> KeyValue {
        KeyValue {
            key: k.to_owned(),
            key_strindex: 0,
            value: Some(opentelemetry_proto::tonic::common::v1::AnyValue {
                value: Some(
                    opentelemetry_proto::tonic::common::v1::any_value::Value::StringValue(
                        v.to_owned(),
                    ),
                ),
            }),
        }
    }

    fn span(i: u32, size: usize) -> Span {
        Span {
            trace_id: vec![1; 16],
            span_id: i.to_be_bytes().repeat(2),
            name: format!("span {i}"),
            attributes: vec![kv("gen_ai.prompt", &"x".repeat(size))],
            ..Span::default()
        }
    }

    fn traces(resources: &[(usize, usize)], size: usize) -> ExportTraceServiceRequest {
        let mut n = 0;
        ExportTraceServiceRequest {
            resource_spans: resources
                .iter()
                .enumerate()
                .map(|(r, &(scopes, spans))| ResourceSpans {
                    resource: Some(Resource {
                        attributes: vec![kv("service.name", &format!("svc{r}"))],
                        ..Resource::default()
                    }),
                    scope_spans: (0..scopes)
                        .map(|s| ScopeSpans {
                            scope: Some(InstrumentationScope {
                                name: format!("scope{s}"),
                                ..InstrumentationScope::default()
                            }),
                            spans: (0..spans)
                                .map(|_| {
                                    n += 1;
                                    span(n, size)
                                })
                                .collect(),
                            schema_url: "https://example.com/schema".to_owned(),
                        })
                        .collect(),
                    schema_url: String::new(),
                })
                .collect(),
        }
    }

    fn join(piece: &[Bytes]) -> Vec<u8> {
        piece.iter().flat_map(|b| b.iter().copied()).collect()
    }

    /// Every span once, under the same resource and scope, in the same order.
    fn flatten(r: &ExportTraceServiceRequest) -> Vec<(String, String, Vec<u8>)> {
        let mut out = Vec::new();
        for rs in &r.resource_spans {
            let res = format!("{:?}", rs.resource);
            for ss in &rs.scope_spans {
                let scope = format!("{:?}{}", ss.scope, ss.schema_url);
                for s in &ss.spans {
                    out.push((res.clone(), scope.clone(), s.span_id.clone()));
                }
            }
        }
        out
    }

    #[test]
    fn small_requests_stay_whole() {
        let body = Bytes::from(traces(&[(1, 3)], 100).encode_to_vec());
        assert!(split(&body, 1 << 20).is_none());
    }

    #[test]
    fn one_scope_of_many_spans_is_cut_into_pieces_under_the_limit() {
        let req = traces(&[(1, 512)], 1000);
        let body = Bytes::from(req.encode_to_vec());
        let limit = 64 << 10;
        let pieces = split(&body, limit).unwrap();
        assert!(pieces.len() > 5, "{}", pieces.len());
        let mut all = Vec::new();
        for p in &pieces {
            let raw = join(p);
            assert!(raw.len() <= limit, "{} > {limit}", raw.len());
            all.extend(flatten(
                &ExportTraceServiceRequest::decode(&raw[..]).unwrap(),
            ));
        }
        assert_eq!(all, flatten(&req));
    }

    #[test]
    fn many_resources_and_scopes_keep_their_items() {
        let req = traces(&[(3, 40), (1, 1), (2, 90)], 2000);
        let body = Bytes::from(req.encode_to_vec());
        let pieces = split(&body, 50_000).unwrap();
        let mut all = Vec::new();
        for p in &pieces {
            all.extend(flatten(
                &ExportTraceServiceRequest::decode(&join(p)[..]).unwrap(),
            ));
        }
        assert_eq!(all, flatten(&req));
    }

    #[test]
    fn an_item_over_the_limit_goes_alone() {
        let req = traces(&[(1, 4)], 30_000);
        let body = Bytes::from(req.encode_to_vec());
        let pieces = split(&body, 10_000).unwrap();
        assert_eq!(pieces.len(), 4);
        for p in &pieces {
            let r = ExportTraceServiceRequest::decode(&join(p)[..]).unwrap();
            assert_eq!(r.resource_spans[0].scope_spans[0].spans.len(), 1);
        }
    }

    #[test]
    fn logs_split_the_same_way() {
        let req = ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                resource: None,
                scope_logs: vec![ScopeLogs {
                    scope: None,
                    log_records: (0..100)
                        .map(|i| LogRecord {
                            time_unix_nano: i,
                            body: Some(opentelemetry_proto::tonic::common::v1::AnyValue {
                                value: Some(
                                    opentelemetry_proto::tonic::common::v1::any_value::Value::StringValue(
                                        "y".repeat(5000),
                                    ),
                                ),
                            }),
                            ..LogRecord::default()
                        })
                        .collect(),
                    schema_url: String::new(),
                }],
                schema_url: String::new(),
            }],
        };
        let body = Bytes::from(req.encode_to_vec());
        let pieces = split(&body, 100_000).unwrap();
        let times: Vec<u64> = pieces
            .iter()
            .flat_map(|p| {
                ExportLogsServiceRequest::decode(&join(p)[..])
                    .unwrap()
                    .resource_logs
                    .into_iter()
                    .flat_map(|r| r.scope_logs)
                    .flat_map(|s| s.log_records)
                    .map(|l| l.time_unix_nano)
            })
            .collect();
        assert_eq!(times, (0..100).collect::<Vec<_>>());
    }

    /// An OTLP/JSON traces request: per resource, a list of scopes with their span count.
    fn json_traces(resources: &[&[usize]], size: usize, snake: bool) -> String {
        let (rs, ss) = if snake {
            ("resource_spans", "scope_spans")
        } else {
            ("resourceSpans", "scopeSpans")
        };
        let mut n = 0u32;
        let resources: Vec<serde_json::Value> = resources
            .iter()
            .enumerate()
            .map(|(r, scopes)| {
                let scopes: Vec<serde_json::Value> = scopes
                    .iter()
                    .enumerate()
                    .map(|(s, &spans)| {
                        let spans: Vec<serde_json::Value> = (0..spans)
                            .map(|_| {
                                n += 1;
                                serde_json::json!({
                                    "traceId": "0102030405060708090a0b0c0d0e0f10",
                                    "spanId": format!("{n:016x}"),
                                    "name": "chat \"quoted\" ]}",
                                    "attributes": [{"key": "gen_ai.prompt",
                                        "value": {"stringValue": "x".repeat(size)}}]
                                })
                            })
                            .collect();
                        serde_json::json!({"scope": {"name": format!("scope{s}")}, "spans": spans,
                            "schemaUrl": "https://example.com"})
                    })
                    .collect();
                serde_json::json!({
                    "resource": {"attributes": [{"key": "service.name",
                        "value": {"stringValue": format!("svc{r}")}}]},
                    ss: scopes,
                })
            })
            .collect();
        // Pretty printed, so whitespace between tokens is covered too.
        serde_json::to_string_pretty(&serde_json::json!({ rs: resources })).unwrap()
    }

    /// Every span once, as (service, scope, span id), in order.
    fn json_flatten(text: &str) -> Vec<(String, String, String)> {
        let b = qulight_normalise::otlp_json::parse_traces(text).unwrap();
        let mut out = Vec::new();
        for rs in b.resource_spans {
            let svc = format!("{:?}", rs.resource);
            for ss in rs.scope_spans {
                for s in ss.spans {
                    out.push((svc.clone(), ss.scope.name.clone(), s.span_id.clone()));
                }
            }
        }
        out
    }

    #[test]
    fn json_requests_split_like_protobuf() {
        for snake in [false, true] {
            let text = json_traces(&[&[40, 3], &[1], &[90]], 2000, snake);
            let body = Bytes::from(text.clone());
            let limit = 50_000;
            let pieces = split_json(&body, Signal::Traces, limit).unwrap();
            assert!(pieces.len() > 5, "{}", pieces.len());
            let mut all = Vec::new();
            for p in &pieces {
                let raw = String::from_utf8(join(p)).unwrap();
                assert!(raw.len() <= limit, "{} > {limit}", raw.len());
                all.extend(json_flatten(&raw));
            }
            assert_eq!(all, json_flatten(&text));
            assert_eq!(all.len(), 134);
        }
    }

    #[test]
    fn json_small_odd_or_ambiguous_requests_stay_whole() {
        let small = Bytes::from(json_traces(&[&[3]], 10, false));
        assert!(split_json(&small, Signal::Traces, 1 << 20).is_none());
        let big = json_traces(&[&[50]], 1000, false);
        // A key written with an escape could be a child key in disguise.
        let escaped = Bytes::from(big.replacen("\"resourceSpans\"", r#""resource\u0053pans""#, 1));
        assert!(split_json(&escaped, Signal::Traces, 10_000).is_none());
        // Both spellings of the child key in one object.
        let both = big.replacen('{', "{\"resource_spans\": [],", 1);
        assert!(split_json(&Bytes::from(both), Signal::Traces, 10_000).is_none());
        // Not an object, or cut short.
        assert!(split_json(&Bytes::from(vec![b'['; 100]), Signal::Traces, 10).is_none());
        let cut = Bytes::from(big[..big.len() - 3].to_owned());
        assert!(split_json(&cut, Signal::Traces, 10_000).is_none());
    }

    #[test]
    fn json_logs_split_on_log_records() {
        let records: Vec<serde_json::Value> = (0..100)
            .map(|i| serde_json::json!({"timeUnixNano": format!("{i}"), "body": {"stringValue": "y".repeat(5000)}}))
            .collect();
        let text = serde_json::json!({"resourceLogs": [{"scopeLogs": [{"logRecords": records}]}]})
            .to_string();
        let pieces = split_json(&Bytes::from(text), Signal::Logs, 100_000).unwrap();
        let times: Vec<u64> = pieces
            .iter()
            .flat_map(|p| {
                let b = qulight_normalise::otlp_json::parse_logs(
                    std::str::from_utf8(&join(p)).unwrap(),
                )
                .unwrap();
                b.resource_logs
                    .into_iter()
                    .flat_map(|r| r.scope_logs)
                    .flat_map(|s| s.log_records)
                    .map(|l| l.time_unix_nano)
                    .collect::<Vec<_>>()
            })
            .collect();
        assert_eq!(times, (0..100).collect::<Vec<_>>());
    }

    #[test]
    fn garbage_is_left_whole() {
        let body = Bytes::from(vec![0xffu8; 100]);
        assert!(split(&body, 10).is_none());
    }
}

#[cfg(test)]
mod growth_tests {
    #![allow(clippy::unwrap_used, reason = "test code fails loudly")]

    use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
    use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue, any_value};
    use opentelemetry_proto::tonic::resource::v1::Resource;
    use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span};
    use prost::Message;

    use super::*;

    /// A resource bigger than a piece, with many tiny spans under it.
    fn big_resource(spans: u32) -> ExportTraceServiceRequest {
        ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                resource: Some(Resource {
                    attributes: vec![KeyValue {
                        key: "big".to_owned(),
                        key_strindex: 0,
                        value: Some(AnyValue {
                            value: Some(any_value::Value::StringValue(
                                "x".repeat(SPLIT_BYTES + (SPLIT_BYTES >> 3)),
                            )),
                        }),
                    }],
                    ..Resource::default()
                }),
                scope_spans: vec![ScopeSpans {
                    spans: (0..spans)
                        .map(|i| Span {
                            trace_id: vec![1; 16],
                            span_id: i.to_be_bytes().repeat(2),
                            name: "s".to_owned(),
                            ..Span::default()
                        })
                        .collect(),
                    ..ScopeSpans::default()
                }],
                schema_url: String::new(),
            }],
        }
    }

    fn total(pieces: &[Vec<Bytes>]) -> usize {
        pieces.iter().flatten().map(Bytes::len).sum()
    }

    #[test]
    fn a_huge_resource_is_not_copied_into_every_piece() {
        let body = Bytes::from(big_resource(1_000).encode_to_vec());
        if let Some(pieces) = split(&body, SPLIT_BYTES) {
            let n = total(&pieces);
            assert!(n <= 2 * body.len(), "{n} bytes out of {}", body.len());
        }
    }

    #[test]
    fn a_huge_json_resource_is_not_copied_into_every_piece() {
        let spans: Vec<String> = (0..1_000)
            .map(|i| format!(r#"{{"traceId":"01","spanId":"{i:016x}","name":"s"}}"#))
            .collect();
        let body = format!(
            r#"{{"resourceSpans":[{{"resource":{{"attributes":[{{"key":"big","value":{{"stringValue":"{}"}}}}]}},"scopeSpans":[{{"spans":[{}]}}]}}]}}"#,
            "x".repeat(SPLIT_BYTES + (SPLIT_BYTES >> 3)),
            spans.join(",")
        );
        let body = Bytes::from(body);
        if let Some(pieces) = split_json(&body, Signal::Traces, SPLIT_BYTES) {
            let n = total(&pieces);
            assert!(n <= 2 * body.len(), "{n} bytes out of {}", body.len());
        }
    }
}
