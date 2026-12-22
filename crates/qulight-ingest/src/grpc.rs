//! OTLP/gRPC on plain hyper: the three unary `Export` methods.
//!
//! gRPC framing for a unary call is small enough to do by hand (a 5-byte prefix per
//! message, status in trailers), which keeps tonic and its dependency tree out of the
//! binary.

use std::sync::Arc;

use http::header::CONTENT_TYPE;
use http::{HeaderMap, HeaderValue, Method, Request, Response};
use hyper::body::Incoming;
use qulight_wal::record::{Encoding, Signal};

use crate::body::{Chunks, Compression, Reservation, RespBody};
use crate::otlp;
use crate::server::{self, Failure, State, code, header_str};

const GRPC_STATUS: &str = "grpc-status";
const GRPC_MESSAGE: &str = "grpc-message";
const GRPC_STATUS_DETAILS: &str = "grpc-status-details-bin";
const GRPC_ENCODING: &str = "grpc-encoding";
const GRPC_ACCEPT_ENCODING: &str = "grpc-accept-encoding";
const ACCEPTED_ENCODINGS: &str = "gzip,zstd,identity";
const PREFIX_LEN: usize = 5;

fn signal_for(path: &str) -> Option<Signal> {
    match path {
        "/opentelemetry.proto.collector.trace.v1.TraceService/Export" => Some(Signal::Traces),
        "/opentelemetry.proto.collector.logs.v1.LogsService/Export" => Some(Signal::Logs),
        "/opentelemetry.proto.collector.metrics.v1.MetricsService/Export" => Some(Signal::Metrics),
        _ => None,
    }
}

pub(crate) async fn handle(state: &State, req: Request<Incoming>) -> Response<RespBody> {
    let Some(signal) = signal_for(req.uri().path()) else {
        return status_only(code::UNIMPLEMENTED, "unknown method");
    };
    if req.method() != Method::POST {
        return status_only(code::UNIMPLEMENTED, "gRPC needs POST");
    }
    match export(state, signal, req).await {
        Ok(message) => ok(&message),
        Err(f) => {
            let mut r = status_only(f.grpc, &f.message);
            if let Some(secs) = f.retry_after
                && let Ok(v) = HeaderValue::from_str(&retry_details(f.grpc, &f.message, secs))
            {
                r.headers_mut().insert(GRPC_STATUS_DETAILS, v);
            }
            r
        }
    }
}

/// `grpc-status-details-bin`: a `google.rpc.Status` with one `google.rpc.RetryInfo`
/// detail, base64 without padding. The OTLP spec has clients retry `RESOURCE_EXHAUSTED`
/// only when it carries retry info, and wait the delay it names.
fn retry_details(code: i32, message: &str, secs: u32) -> String {
    use crate::split::put_varint;
    use base64_otlp::Engine as _;
    fn field(out: &mut Vec<u8>, no: u8, bytes: &[u8]) {
        out.push((no << 3) | 2);
        put_varint(out, bytes.len() as u64);
        out.extend_from_slice(bytes);
    }
    // google.protobuf.Duration { seconds = 1 }
    let mut duration = vec![0x08];
    put_varint(&mut duration, u64::from(secs));
    // google.rpc.RetryInfo { retry_delay = 1 }
    let mut retry_info = Vec::new();
    field(&mut retry_info, 1, &duration);
    // google.protobuf.Any { type_url = 1, value = 2 }
    let mut any = Vec::new();
    field(&mut any, 1, b"type.googleapis.com/google.rpc.RetryInfo");
    field(&mut any, 2, &retry_info);
    // google.rpc.Status { code = 1, message = 2, details = 3 }
    let mut status = vec![0x08];
    put_varint(&mut status, u64::from(code.unsigned_abs()));
    field(&mut status, 2, message.as_bytes());
    field(&mut status, 3, &any);
    base64_otlp::engine::general_purpose::STANDARD_NO_PAD.encode(status)
}

async fn export(state: &State, signal: Signal, req: Request<Incoming>) -> Result<Vec<u8>, Failure> {
    let project = server::authenticate(state, &req)?;
    server::admit(state)?;
    let encoding = header_str(req.headers(), GRPC_ENCODING).map(str::to_owned);
    let max_body = state.config.max_body_bytes + PREFIX_LEN as u64;
    let mut reservation = Reservation::new(Arc::clone(&state.budget), state.budget_total);
    // Read the framed body as sent; with a grpc-encoding it is kept in the frames it came
    // in, so they can be released one by one while the message is decompressed.
    let named = Compression::parse(encoding.as_deref()).is_some_and(|c| c != Compression::None);
    let mut framed = server::read_body(
        state,
        req.into_body(),
        max_body,
        &mut reservation,
        named,
        true,
    )
    .await?;
    let compressed = unframe(&mut framed)?;
    let compression = if compressed {
        match Compression::parse(encoding.as_deref()) {
            Some(Compression::None) => {
                return Err(Failure::new(
                    http::StatusCode::BAD_REQUEST,
                    code::INTERNAL,
                    "compressed flag set without a grpc-encoding",
                ));
            }
            Some(c) => c,
            None => {
                return Err(Failure::new(
                    http::StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    code::UNIMPLEMENTED,
                    format!("unsupported grpc-encoding; use one of {ACCEPTED_ENCODINGS}"),
                ));
            }
        }
    } else {
        Compression::None
    };
    let message = framed;
    let checked = server::ingest(
        state,
        signal,
        Encoding::Protobuf,
        compression,
        &project,
        message,
        reservation,
    )
    .await?;
    Ok(otlp::response(signal, Encoding::Protobuf, &checked))
}

/// Takes the frame header off a unary request body, leaving the single message. Returns
/// whether the message is compressed.
fn unframe(framed: &mut Chunks) -> Result<bool, Failure> {
    let head = framed.head(PREFIX_LEN);
    if head.len() < PREFIX_LEN {
        return Err(Failure::invalid("request has no gRPC message"));
    }
    if head[0] > 1 {
        return Err(Failure::invalid("bad gRPC compressed flag"));
    }
    let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]);
    let len = usize::try_from(len).map_err(|_| Failure::invalid("gRPC message too long"))?;
    if framed.len() - PREFIX_LEN != len {
        return Err(Failure::invalid(
            "a unary call carries exactly one gRPC message",
        ));
    }
    framed.advance(PREFIX_LEN);
    Ok(head[0] == 1)
}

fn base_response(body: RespBody) -> Response<RespBody> {
    let mut r = Response::new(body);
    let h = r.headers_mut();
    h.insert(CONTENT_TYPE, HeaderValue::from_static("application/grpc"));
    h.insert(
        GRPC_ACCEPT_ENCODING,
        HeaderValue::from_static(ACCEPTED_ENCODINGS),
    );
    r
}

fn ok(message: &[u8]) -> Response<RespBody> {
    let len = u32::try_from(message.len()).unwrap_or(u32::MAX);
    let mut framed = Vec::with_capacity(PREFIX_LEN + message.len());
    framed.push(0);
    framed.extend_from_slice(&len.to_be_bytes());
    framed.extend_from_slice(message);
    let mut trailers = HeaderMap::new();
    trailers.insert(GRPC_STATUS, HeaderValue::from_static("0"));
    base_response(RespBody::with_trailers(framed, trailers))
}

/// A "trailers-only" response: the status travels in the only HEADERS frame.
fn status_only(code: i32, message: &str) -> Response<RespBody> {
    let mut r = base_response(RespBody::empty());
    let h = r.headers_mut();
    h.insert(GRPC_STATUS, HeaderValue::from(code));
    if let Ok(v) = HeaderValue::from_str(&percent_encode(message)) {
        h.insert(GRPC_MESSAGE, v);
    }
    r
}

/// `grpc-message` is percent-encoded: everything outside printable ASCII, and `%`.
fn percent_encode(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    for b in message.bytes() {
        if (0x20..=0x7e).contains(&b) && b != b'%' {
            out.push(char::from(b));
        } else {
            out.push('%');
            out.push(char::from(b"0123456789ABCDEF"[usize::from(b >> 4)]));
            out.push(char::from(b"0123456789ABCDEF"[usize::from(b & 0x0f)]));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code fails loudly")]
    use super::*;
    use bytes::Bytes;

    #[test]
    fn framing() {
        let chunks = |b: Vec<u8>| Chunks::whole(Bytes::from(b));
        let mut body = vec![1, 0, 0, 0, 3];
        body.extend_from_slice(b"abc");
        let mut c = chunks(body.clone());
        assert!(unframe(&mut c).unwrap());
        assert_eq!(&c.into_bytes()[..], b"abc");
        body.push(0);
        assert!(unframe(&mut chunks(body)).is_err());
        assert!(unframe(&mut chunks(vec![0, 0])).is_err());
        assert!(unframe(&mut chunks(vec![2, 0, 0, 0, 0])).is_err());
    }

    #[test]
    fn grpc_message_encoding() {
        assert_eq!(percent_encode("plain text"), "plain text");
        assert_eq!(percent_encode("100% é\n"), "100%25 %C3%A9%0A");
    }

    #[test]
    fn methods() {
        assert_eq!(
            signal_for("/opentelemetry.proto.collector.logs.v1.LogsService/Export"),
            Some(Signal::Logs)
        );
        assert_eq!(signal_for("/x.Y/Export"), None);
    }
}
