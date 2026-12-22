//! One model call recorded by two instrumentations that send it in separate requests:
//! the Anthropic SDK 2.x's own span and the `OpenLLMetry` span, with batching off (recorded
//! against a local fake model server). The
//! two spans are in different traces and share only the response id: the call is counted
//! once.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test code fails loudly"
)]

use crate::common;

use common::{config, open_wal, payload, write_log};
use qulight_store::fault::Faults;
use qulight_store::{Engine, SpanRecord, SpanStore};

fn fixture(i: usize) -> String {
    std::fs::read_to_string(format!(
        "{}/tests/fixtures/anthropic_unbatched.{i}.json",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

/// Records of the four requests' traces.
fn stored(e: &Engine, records: &[SpanRecord]) -> Vec<SpanRecord> {
    let mut ids: Vec<[u8; 16]> = records.iter().map(|r| r.trace_id).collect();
    ids.sort_unstable();
    ids.dedup();
    let mut got = Vec::new();
    for t in ids {
        e.trace(1, &t, &mut |s| {
            got.push(s);
            Ok(())
        })
        .unwrap();
    }
    got
}

/// Input and output tokens over the records that count.
fn billed(recs: &[SpanRecord]) -> (u64, u64, usize) {
    let b: Vec<&SpanRecord> = recs.iter().filter(|r| r.usage_role == 0).collect();
    (
        b.iter().map(|r| r.tokens[0]).sum(),
        b.iter().map(|r| r.tokens[1]).sum(),
        b.len(),
    )
}

#[test]
fn reused_response_ids_do_not_erase_unrelated_calls() {
    for batched in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let wal = open_wal(&dir.path().join("wal"));
        let first = fixture(0);
        let mut body: serde_json::Value = serde_json::from_str(&first).unwrap();
        let spans = body["resourceSpans"][0]["scopeSpans"][0]["spans"]
            .as_array_mut()
            .unwrap();
        let mut second = spans[0].clone();
        second["traceId"] = serde_json::json!("33333333333333333333333333333333");
        second["spanId"] = serde_json::json!("4444444444444444");
        if batched {
            spans.push(second);
        } else {
            spans[0] = second;
        }
        let at = 1_796_921_762_800_000_000;
        let mut want = Vec::new();
        if !batched {
            want.extend(
                write_log(&wal, &[payload(1, at, &first)])
                    .into_values()
                    .flatten(),
            );
        }
        want.extend(
            write_log(&wal, &[payload(1, at + 1, &body.to_string())])
                .into_values()
                .flatten(),
        );
        let (e, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
        e.sync().unwrap();
        assert_eq!(billed(&stored(&e, &want)), (324, 46, 2));
    }
}

#[test]
fn a_call_sent_in_two_requests_counts_once() {
    let dir = tempfile::tempdir().unwrap();
    let wal = open_wal(&dir.path().join("wal"));
    // Received in the order sent: the SDK span of a call, then its OpenLLMetry span.
    let at = 1_796_921_762_800_000_000;
    let mut want = Vec::new();
    for i in 0..4 {
        let w = write_log(&wal, &[payload(1, at + i as u64 * 50_000_000, &fixture(i))]);
        want.extend(w.into_values().flatten());
    }
    assert_eq!(want.len(), 4);
    let (e, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    e.sync().unwrap();
    let got = stored(&e, &want);
    assert_eq!(got.len(), 4, "every span is kept");
    // Two calls: 162 and 160 tokens in; out 23 and 21 (the SDK's spans, sent first).
    assert_eq!(billed(&got), (322, 44, 2));
    // Resent (an exporter retry): the same spans, still counted once.
    write_log(&wal, &[payload(1, at + 300_000_000, &fixture(0))]);
    write_log(&wal, &[payload(1, at + 350_000_000, &fixture(1))]);
    e.sync().unwrap();
    let got = stored(&e, &want);
    assert_eq!(got.len(), 4);
    assert_eq!(billed(&got), (322, 44, 2));
    // And after a seal.
    e.seal_all().unwrap();
    assert_eq!(billed(&stored(&e, &want)), (322, 44, 2));
}

#[test]
fn calls_with_other_response_ids_or_far_apart_count_apiece() {
    let dir = tempfile::tempdir().unwrap();
    let wal = open_wal(&dir.path().join("wal"));
    let at = 1_796_921_762_800_000_000;
    // The SDK span of the first call only, then the OpenLLMetry span of it 2 minutes
    // later (past the window): both count, as before.
    let mut want = Vec::new();
    for (i, t) in [(0, at), (2, at + 1), (1, at + 120_000_000_000)] {
        want.extend(
            write_log(&wal, &[payload(1, t, &fixture(i))])
                .into_values()
                .flatten(),
        );
    }
    let (e, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    e.sync().unwrap();
    assert_eq!(
        billed(&stored(&e, &want)),
        (162 + 160 + 162, 23 + 21 + 23, 3)
    );
}

/// The batched LangChain-on-Anthropic recording (`OpenLLMetry`), each instrumentation's spans
/// sent in a request of its own, as with batching off.
fn langchain_split() -> Vec<String> {
    let body = std::fs::read_to_string(format!(
        "{}/../qulight-normalise/tests/fixtures/sdk_langchain_anthropic_traceloop_chat.traces.json",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap();
    let j: serde_json::Value = serde_json::from_str(&body).unwrap();
    let mut out = Vec::new();
    for rs in j["resourceSpans"].as_array().unwrap() {
        for ss in rs["scopeSpans"].as_array().unwrap() {
            let mut one = rs.clone();
            one["scopeSpans"] = serde_json::json!([ss]);
            out.push(serde_json::json!({"resourceSpans": [one]}).to_string());
        }
    }
    out
}

#[test]
fn langchain_on_anthropic_counts_a_call_once_only_where_both_spans_name_it() {
    let dir = tempfile::tempdir().unwrap();
    let wal = open_wal(&dir.path().join("wal"));
    let at = 1_796_921_775_700_000_000;
    let mut want = Vec::new();
    for (i, b) in langchain_split().iter().enumerate() {
        want.extend(
            write_log(&wal, &[payload(1, at + i as u64, b)])
                .into_values()
                .flatten(),
        );
    }
    let (e, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    e.sync().unwrap();
    // Two calls: 145 in and 23 out, then 143 in and 21 out (streamed). The SDK spans are
    // in other traces than the LangChain spans. The first call's LangChain span has the
    // response id, so it counts once; the streamed call's LangChain span has none (and 0
    // tokens in), so that call still counts twice: no safe rule tells it from a second
    // call made at the same time. `docs/send-data.md` gives the setting that avoids it.
    assert_eq!(billed(&stored(&e, &want)), (145 + 143, 23 + 21 + 21, 3));
}
