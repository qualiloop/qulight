//! Every trace and session view, in every format, either answers within the view bound or
//! refuses with 413: the bound counts what the answer writes, not only distinct content.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::cast_precision_loss,
    reason = "test code fails loudly"
)]

use crate::common;

use common::{Conv, SEC, T0, conversation, engine, get, id8, id16, msg};
use qulight_api::Api;
use qulight_store::SpanRecord;
use qulight_store::record::to_hex;

const LIMIT: usize = 1 << 20;

/// Every view of trace `trace` (session `s1`): (path, status, body bytes).
async fn views(api: &Api, trace: u64) -> Vec<(String, u16, usize)> {
    let tid = to_hex(&id16(trace, 7));
    let mut out = Vec::new();
    for path in [
        format!("/api/v1/traces/{tid}"),
        format!("/api/v1/traces/{tid}?format=markdown"),
        format!("/api/public/traces/{tid}"),
        "/api/v1/sessions/s1".to_owned(),
        "/api/v1/sessions/s1?format=markdown".to_owned(),
        "/api/public/sessions/s1".to_owned(),
    ] {
        let (status, _, body) = get(api, &path).await;
        out.push((path, status, body.len()));
    }
    out
}

fn assert_bounded(v: &[(String, u16, usize)]) {
    for (path, status, len) in v {
        assert!(
            *status == 413 || (*status == 200 && *len <= LIMIT),
            "{path}: {status} with {len} bytes, over the {LIMIT} byte bound"
        );
    }
}

fn status_of(v: &[(String, u16, usize)], path_end: &str) -> u16 {
    v.iter()
        .find(|(p, _, _)| p.ends_with(path_end))
        .map(|(_, s, _)| *s)
        .unwrap()
}

fn api_with(spans: Vec<SpanRecord>) -> (tempfile::TempDir, Api) {
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(dir.path());
    engine.append(1, T0, spans).unwrap();
    engine.flush().unwrap();
    let mut api = Api::new(engine);
    api.set_view_limit(LIMIT);
    (dir, api)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn langfuse_trace_counts_the_trace_input_and_output_too() {
    // One model call with 700 KB of content: each observation writes it, and the trace's
    // own input and output (from that call) write it again.
    let (_d, api) = api_with(conversation(&Conv {
        turns: 1,
        pad: 350_000,
        ..Conv::default()
    }));
    let v = views(&api, 1).await;
    assert_bounded(&v);
    assert_eq!(
        status_of(&v, "/api/v1/traces/00000000000000010000000000000007"),
        200
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_view_counts_content_and_references_together() {
    // 250 calls each sending the history so far: about 600 KB of distinct content and
    // 63k references. Each fits the bound alone; together the answer (1.35 MB) does not.
    let (_d, api) = api_with(conversation(&Conv {
        turns: 250,
        pad: 1_100,
        ..Conv::default()
    }));
    let v = views(&api, 1).await;
    assert_bounded(&v);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn markdown_counts_messages_repeated_across_threads() {
    // 100 calls that share one 15 KB message and then go different ways: 100 threads,
    // each written out with that message, from 16 KB of distinct content.
    let tid = id16(1, 7);
    let shared = msg("in", "user", &"s".repeat(15_000));
    let spans = (0..100u64)
        .map(|k| SpanRecord {
            trace_id: tid,
            span_id: id8(k + 1),
            session: "s1".into(),
            name: "chat".into(),
            kind: "llm".into(),
            model: "m".into(),
            start: T0 + 3600 * SEC + k * SEC,
            end: T0 + 3600 * SEC + k * SEC + SEC / 2,
            status: 1,
            attrs: "{}".into(),
            items: vec![shared.clone(), msg("in", "user", &format!("branch {k}"))],
            ..SpanRecord::default()
        })
        .collect();
    let (_d, api) = api_with(spans);
    let v = views(&api, 1).await;
    assert_bounded(&v);
    // The JSON view stores the message once and stays available.
    assert_eq!(
        status_of(&v, "/api/v1/traces/00000000000000010000000000000007"),
        200
    );
    assert_eq!(status_of(&v, "?format=markdown"), 413);
}
