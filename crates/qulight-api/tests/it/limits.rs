//! Query limits and edge cases of counting: a span and its fragment stored on two days
//! count once, a query whose client went away stops, and only one list or usage query
//! reads several days not sealed yet at a time.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::cast_precision_loss,
    reason = "test code fails loudly and uses small numbers"
)]

use crate::common;

use std::time::Duration;

use common::{Conv, SEC, T0, caller, conversation, engine, get, get_json, id8};
use qulight_api::params::format_time;
use qulight_api::{Api, cancel, query};
use qulight_store::SpanRecord;
use qulight_store::record::FLAG_FRAGMENT;

const DAY: u64 = 86_400 * SEC;

/// A fragment of `span` of trace `trace`, `secs` after the start of day 1.
fn fragment(trace: [u8; 16], span: u64, tokens: [u64; 5], cost: f64, status: u8) -> SpanRecord {
    SpanRecord {
        trace_id: trace,
        span_id: id8(span),
        session: "edge".into(),
        name: "details".into(),
        kind: "llm".into(),
        model: "gpt-4o-mini".into(),
        flags: FLAG_FRAGMENT,
        status,
        start: T0 + DAY + 10 * SEC,
        end: T0 + DAY + 11 * SEC,
        tokens,
        cost,
        attrs: "{}".into(),
        items: vec![common::msg("out", "assistant", "late content")],
        ..SpanRecord::default()
    }
}

#[tokio::test]
async fn a_span_and_its_fragment_on_two_days_count_once() {
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(dir.path());
    // A trace just before midnight of day 0: a root, two model calls and a tool span.
    let spans = conversation(&Conv {
        session: "edge",
        trace: 40,
        turns: 2,
        start: T0 + DAY - 20 * SEC,
        ..Conv::default()
    });
    let tid = spans[0].trace_id;
    let mut spans = spans;
    // The second model call has no usage of its own: its fragment's counts.
    spans[2].tokens = [0; 5];
    spans[2].cost = 0.0;
    engine.append(1, T0 + DAY - 20 * SEC, spans).unwrap();
    // Their fragments arrive after midnight (day 1): one repeats the usage of the first
    // model call (with an error status), one carries the usage the second call lacks.
    engine
        .append(
            1,
            T0 + DAY + 10 * SEC,
            vec![
                fragment(tid, 40 * 100 + 1, [100, 20, 0, 0, 0], 0.001, 2),
                fragment(tid, 40 * 100 + 2, [7, 3, 0, 0, 0], 0.07, 0),
            ],
        )
        .unwrap();
    let api = Api::new(engine.clone());
    let from = format_time(T0);
    let to = format_time(T0 + 2 * DAY);
    let check = |v: &serde_json::Value, what: &str| {
        let t = &v["total"];
        // Model calls: 100+20 (the fragment repeats it) and 7+3 (from the fragment).
        assert_eq!(t["usage"]["input_tokens"], 107, "{what}: {v}");
        assert_eq!(t["usage"]["output_tokens"], 23, "{what}: {v}");
        assert_eq!(t["span_count"], 4, "{what}: {v}");
        assert_eq!(t["llm_call_count"], 2, "{what}: {v}");
        assert_eq!(t["error_count"], 0, "{what}: {v}");
        let cost = t["cost_usd"].as_f64().unwrap();
        assert!((cost - 0.071).abs() < 1e-9, "{what}: {v}");
    };
    let total = format!("/api/v1/usage?from={from}&to={to}");
    let by_day = format!("/api/v1/usage?from={from}&to={to}&group_by=day");
    check(&get_json(&api, &total).await, "buffered");
    check(&get_json(&api, &by_day).await, "buffered, by day");
    engine.flush().unwrap();
    check(&get_json(&api, &total).await, "flushed");
    check(&get_json(&api, &by_day).await, "flushed, by day");
    assert!(engine.seal_all().unwrap() >= 2);
    check(&get_json(&api, &total).await, "sealed");
    check(&get_json(&api, &by_day).await, "sealed, by day");
    // Each day's own range: spans count on the day they started. A range without the
    // fragment's day counts the span's own fields (its fragment is not read).
    let day0 = get_json(
        &api,
        &format!("/api/v1/usage?from={from}&to={}", format_time(T0 + DAY)),
    )
    .await;
    assert_eq!(day0["total"]["usage"]["input_tokens"], 100, "{day0}");
    assert_eq!(day0["total"]["span_count"], 4, "{day0}");
    let day1 = get_json(
        &api,
        &format!("/api/v1/usage?from={}&to={to}", format_time(T0 + DAY)),
    )
    .await;
    assert_eq!(day1["total"]["usage"]["input_tokens"], 0, "{day1}");
    assert_eq!(day1["total"]["error_count"], 0, "{day1}");
}

#[tokio::test]
async fn a_cancelled_query_stops() {
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(dir.path());
    for day in 0..3u64 {
        let c = Conv {
            trace: day + 1,
            start: T0 + day * DAY + 3600 * SEC,
            ..Conv::default()
        };
        engine.append(1, c.start, conversation(&c)).unwrap();
    }
    let p = caller().project;
    let q = qulight_api::params::Query::parse(&format!(
        "from={}&to={}",
        format_time(T0),
        format_time(T0 + 3 * DAY)
    ));
    let f = query::Filter::parse(&q, T0 + 3 * DAY).unwrap();
    let token = cancel::Token::new();
    // Not cancelled: answers.
    let page = cancel::with(&token, || query::list_traces(&engine, p, &f, None, 50)).unwrap();
    assert_eq!(page.rows.len(), 3);
    // A guard dropped before the end cancels; a disarmed one does not.
    token.guard().disarm();
    assert!(!token.is_cancelled());
    drop(token.guard());
    assert!(token.is_cancelled());
    for sealed in [false, true] {
        if sealed {
            engine.flush().unwrap();
            assert!(engine.seal_all().unwrap() >= 3);
        }
        let traces = cancel::with(&token, || query::list_traces(&engine, p, &f, None, 50));
        let sessions = cancel::with(&token, || query::list_sessions(&engine, p, &f, None, 50));
        let usage = cancel::with(&token, || {
            query::usage(&engine, p, &f, query::GroupBy::Model, None)
        });
        for (what, failed) in [
            ("traces", traces.is_err()),
            ("sessions", sessions.is_err()),
            ("usage", usage.is_err()),
        ] {
            assert!(failed, "{what} (sealed: {sealed}) did not stop");
        }
    }
    // Outside the token's scope, queries run.
    assert!(query::list_traces(&engine, p, &f, None, 50).is_ok());
}

#[tokio::test]
async fn one_read_of_unsealed_days_at_a_time() {
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(dir.path());
    for day in 0..4u64 {
        let c = Conv {
            trace: day + 1,
            start: T0 + day * DAY + 3600 * SEC,
            ..Conv::default()
        };
        engine.append(1, c.start, conversation(&c)).unwrap();
    }
    let mut api = Api::new(engine.clone());
    let range = |a: u64, b: u64| {
        format!(
            "from={}&to={}",
            format_time(T0 + a * DAY),
            format_time(T0 + b * DAY)
        )
    };
    let slot = api
        .take_row_read_slot(Duration::from_millis(50))
        .await
        .unwrap();
    // Several days not sealed: refused once the wait is over.
    for path in [
        format!("/api/v1/traces?{}", range(0, 4)),
        format!("/api/v1/sessions?{}", range(0, 4)),
        format!("/api/v1/usage?{}", range(0, 4)),
    ] {
        let (route, q) = path.split_once('?').unwrap();
        let reply = api.handle(Some(&caller()), route, q).await;
        assert_eq!(reply.status, 503, "{path}");
        assert!(
            reply
                .headers
                .iter()
                .any(|(k, v)| *k == "retry-after" && v == "5"),
            "{path}"
        );
    }
    // One day, a trace, or another route: not held up.
    let (s, _, _) = get(&api, &format!("/api/v1/traces?{}", range(1, 2))).await;
    assert_eq!(s, 200);
    drop(slot);
    let (s, _, _) = get(&api, &format!("/api/v1/usage?{}", range(0, 4))).await;
    assert_eq!(s, 200);
    // Sealed days are read from digests: not held up either.
    engine.flush().unwrap();
    assert!(engine.seal_all().unwrap() >= 4);
    let _slot = api
        .take_row_read_slot(Duration::from_millis(50))
        .await
        .unwrap();
    let (s, _, _) = get(&api, &format!("/api/v1/usage?{}", range(0, 4))).await;
    assert_eq!(s, 200);
}

#[tokio::test]
async fn waiting_for_catch_up_leaves_detail_queries_a_slot() {
    let dir = tempfile::tempdir().unwrap();
    let api = Api::new(engine(dir.path()));
    let held = api.take_list_sync_slot().await.unwrap();
    // Poll every list once so each is queued before requesting the detail.
    let mut lists = Vec::new();
    for _ in 0..4 {
        let mut list = Box::pin(get(&api, "/api/v1/traces"));
        tokio::select! {
            biased;
            _ = &mut list => panic!("list did not wait for catch-up"),
            () = std::future::ready(()) => {}
        }
        lists.push(list);
    }
    let detail = get(&api, "/api/v1/traces/11111111111111111111111111111111");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), detail)
            .await
            .unwrap()
            .0,
        404
    );
    drop(held);
    for list in lists {
        assert_eq!(list.await.0, 200);
    }
}
