//! Shared helpers for the fixture tests.

#![allow(dead_code, reason = "each test file uses a different subset")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test helpers fail loudly on bad fixtures"
)]

use qulight_normalise::model::{Message, Part, Span, UsageRole};
use qulight_normalise::{Normaliser, otlp_json};

/// Reads a fixture from `tests/fixtures`.
pub(crate) fn fixture(name: &str) -> String {
    let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

/// Normalises an OTLP/JSON trace body.
pub(crate) fn traces(body: &str) -> Vec<Span> {
    Normaliser::new().normalise_traces(otlp_json::parse_traces(body).unwrap())
}

/// Normalises an OTLP/JSON log body.
pub(crate) fn logs(body: &str) -> Vec<Span> {
    Normaliser::new().normalise_logs(otlp_json::parse_logs(body).unwrap())
}

/// Wraps bare span objects in one resource and scope.
pub(crate) fn wrap_spans(service: &str, scope: &str, spans: &str) -> String {
    format!(
        r#"{{"resourceSpans":[{{"resource":{{"attributes":[{{"key":"service.name","value":{{"stringValue":"{service}"}}}}]}},"scopeSpans":[{{"scope":{{"name":"{scope}"}},"spans":[{spans}]}}]}}]}}"#
    )
}

/// Wraps bare log records in one resource and scope.
pub(crate) fn wrap_logs(service: &str, scope: &str, records: &str) -> String {
    format!(
        r#"{{"resourceLogs":[{{"resource":{{"attributes":[{{"key":"service.name","value":{{"stringValue":"{service}"}}}}]}},"scopeLogs":[{{"scope":{{"name":"{scope}"}},"logRecords":[{records}]}}]}}]}}"#
    )
}

/// The span with this name.
pub(crate) fn by_name<'a>(spans: &'a [Span], name: &str) -> &'a Span {
    spans.iter().find(|s| s.name == name).unwrap_or_else(|| {
        panic!(
            "no span {name}; have {:?}",
            spans.iter().map(|s| &s.name).collect::<Vec<_>>()
        )
    })
}

/// Text of the first text part of a message.
pub(crate) fn text(m: &Message) -> String {
    m.text_content()
}

/// Input, output, cache read, cache write tokens.
pub(crate) fn tokens(s: &Span) -> (Option<u64>, Option<u64>, Option<u64>, Option<u64>) {
    let u = s.usage.as_ref().expect("usage");
    (
        u.input_tokens,
        u.output_tokens,
        u.cache_read_tokens,
        u.cache_write_tokens,
    )
}

/// Sum of billable input tokens.
pub(crate) fn billable_input(spans: &[Span]) -> u64 {
    spans
        .iter()
        .filter(|s| s.usage_role == UsageRole::Billable)
        .filter_map(|s| s.usage.as_ref().and_then(|u| u.input_tokens))
        .sum()
}

/// The first tool call part of a message list.
pub(crate) fn first_tool_call(msgs: &[Message]) -> (Option<String>, String, serde_json::Value) {
    msgs.iter()
        .flat_map(|m| m.parts.iter())
        .find_map(|p| match p {
            Part::ToolCall {
                id,
                name,
                arguments,
            } => Some((id.clone(), name.clone(), arguments.clone())),
            _ => None,
        })
        .expect("tool call part")
}

/// Asserts two floats are close.
pub(crate) fn close(a: f64, b: f64) {
    assert!((a - b).abs() < 1e-9, "{a} != {b}");
}
