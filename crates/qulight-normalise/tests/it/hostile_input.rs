//! Hostile numbers, timestamps and trace shapes: no panics, no wrapped counts, no
//! quadratic work.

use crate::common;

use std::time::{Duration, Instant};

use common::{logs, traces, wrap_logs, wrap_spans};

fn chat_with(attrs: &str) -> String {
    wrap_spans(
        "app",
        "x",
        &format!(
            r#"{{"traceId":"0af7651916cd43dd8448eb211c80319c","spanId":"b7ad6b7169203331","name":"chat m",
            "attributes":[{{"key":"gen_ai.operation.name","value":{{"stringValue":"chat"}}}},{attrs}]}}"#
        ),
    )
}

fn str_attr(key: &str, value: &str) -> String {
    format!(r#"{{"key":"{key}","value":{{"stringValue":"{value}"}}}}"#)
}

#[test]
fn huge_token_counts_saturate() {
    let attrs = [
        str_attr("gen_ai.usage.input_tokens", "5"),
        str_attr("gen_ai.usage.output_tokens", &u64::MAX.to_string()),
        str_attr("gen_ai.usage.reasoning_tokens", "1"),
        str_attr(
            "gen_ai.usage.cache_read_input_tokens",
            &u64::MAX.to_string(),
        ),
        str_attr("gen_ai.usage.cache_creation_input_tokens", "1"),
    ]
    .join(",");
    let out = traces(&chat_with(&attrs));
    let usage = out[0].usage.as_ref().expect("usage");
    // Cached tokens larger than the input: input is taken as excluding the cache, and the
    // sum stays at the ceiling instead of wrapping to a small number.
    assert_eq!(usage.input_tokens, Some(u64::MAX));
}

#[test]
fn overflowing_cost_details_are_ignored() {
    let details = r#"{\"a\":1e308,\"b\":1e308}"#;
    let out = traces(&chat_with(&str_attr(
        "langfuse.observation.cost_details",
        details,
    )));
    let cost = out[0].cost.as_ref().map(|c| c.total_usd);
    assert!(cost.is_none_or(f64::is_finite), "cost {cost:?}");
}

#[test]
fn long_timestamp_offset_is_rejected() {
    let record = format!(
        r#"{{"body":{{"stringValue":"x"}},"attributes":[{}]}}"#,
        str_attr(
            "event.timestamp",
            "2026-12-04T10:00:00+00:9223372036854775807"
        )
    );
    let out = logs(&wrap_logs("app", "x", &record));
    assert_eq!(out[0].start_unix_nano, 0);
}

#[test]
fn many_roots_in_one_trace_are_not_quadratic() {
    let mut spans = traces(&chat_with(&str_attr("gen_ai.request.model", "m")));
    let one = spans.pop().expect("span");
    let n = 100_000;
    let mut all: Vec<_> = (0..n)
        .map(|i| {
            let mut s = one.clone();
            s.span_id = format!("{i:016x}");
            s.parent_span_id = None;
            s.start_unix_nano = i;
            s
        })
        .collect();
    let started = Instant::now();
    qulight_normalise::resolve_trace(&mut all);
    // Linear work takes well under a second even in a debug build; the old
    // roots-in-a-Vec check made this n^2 / 2 = 5e9 comparisons.
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "took {:?}",
        started.elapsed()
    );
}
