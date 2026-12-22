//! The routes the web UI added: the live tail (Server-Sent Events), `/api/v1/me`, and usage
//! grouped by two fields.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::cast_precision_loss,
    reason = "test code fails loudly"
)]

use crate::common;

use std::time::Duration;

use common::{Conv, SEC, T0, caller, conversation, engine, get, get_json};
use qulight_api::{Api, Body, Stream};
use serde_json::Value as Json;

async fn open_tail(api: &Api, q: &str) -> Stream {
    let r = api.handle(Some(&caller()), "/api/v1/tail", q).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.content_type, "text/event-stream");
    let Body::Stream(mut rx) = r.body else {
        panic!("a tail streams")
    };
    let first = tokio::time::timeout(Duration::from_secs(5), rx.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(String::from_utf8_lossy(&first).starts_with("retry: "));
    rx
}

/// Reads events until `want` spans came (or `wait` passed); returns them and the lost count.
async fn spans_within(rx: &mut Stream, want: usize, limit: Duration) -> (Vec<Json>, u64) {
    let mut out = Vec::new();
    let mut lost = 0;
    let deadline = tokio::time::Instant::now() + limit;
    while out.len() < want {
        let Ok(Some(Ok(chunk))) = tokio::time::timeout_at(deadline, rx.next()).await else {
            break;
        };
        let text = String::from_utf8(chunk.to_vec()).unwrap();
        for event in text.split("\n\n").filter(|e| !e.is_empty()) {
            let name = event
                .lines()
                .find_map(|l| l.strip_prefix("event: "))
                .unwrap_or("");
            let Some(data) = event.lines().find_map(|l| l.strip_prefix("data: ")) else {
                continue;
            };
            let v: Json = serde_json::from_str(data).unwrap();
            match name {
                "spans" => out.extend(v.as_array().unwrap().iter().cloned()),
                "lost" => lost += v["spans"].as_u64().unwrap(),
                other => panic!("unexpected event {other}"),
            }
        }
    }
    (out, lost)
}

async fn spans(rx: &mut Stream, want: usize) -> (Vec<Json>, u64) {
    spans_within(rx, want, Duration::from_secs(5)).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tail_sends_new_spans_of_the_project_that_match() {
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(dir.path());
    let api = Api::new(engine.clone());
    let mut all = open_tail(&api, "").await;
    let mut sonnet = open_tail(&api, "model=claude-sonnet-4-5&kind=llm").await;
    let mut errors = open_tail(&api, "status=error").await;
    assert_eq!(api.tail_listeners(), 3);

    // Old spans (start time a month ago) still count: the tail is about arrival.
    let a = conversation(&Conv::default());
    let b = conversation(&Conv {
        trace: 2,
        turns: 2,
        model: "claude-sonnet-4-5",
        error_at: Some(1),
        start: T0 + 5 * SEC,
        ..Conv::default()
    });
    let (na, nb) = (a.len(), b.len());
    engine.append(1, T0, a).unwrap();
    engine.append(1, T0, b).unwrap();
    // Another project: never sent to project 1's tails.
    engine
        .append(
            2,
            T0,
            conversation(&Conv {
                trace: 9,
                ..Conv::default()
            }),
        )
        .unwrap();

    let (got, lost) = spans(&mut all, na + nb).await;
    assert_eq!((got.len(), lost), (na + nb, 0));
    let llm = got.iter().find(|s| s["kind"] == "llm").unwrap();
    for k in [
        "trace_id",
        "span_id",
        "parent_span_id",
        "name",
        "model",
        "start_time",
        "duration_ms",
        "input_tokens",
        "cost_usd",
        "status",
    ] {
        assert!(llm.get(k).is_some(), "{k} missing: {llm}");
    }
    assert!(llm.get("metadata").is_none(), "no metadata in a tail");
    let (got, _) = spans(&mut sonnet, 2).await;
    assert_eq!(got.len(), 2);
    assert!(got.iter().all(|s| s["model"] == "claude-sonnet-4-5"));
    let (got, _) = spans(&mut errors, 1).await;
    assert_eq!(got.len(), 1);
    assert_eq!(got[0]["status"], "error");
    // Nothing more arrives for project 2's spans.
    let (more, _) = spans_within(&mut all, 1, Duration::from_millis(800)).await;
    assert!(more.is_empty(), "{more:?}");

    // A closed client is dropped at the next span sent to it.
    drop(all);
    engine
        .append(
            1,
            T0,
            conversation(&Conv {
                trace: 3,
                ..Conv::default()
            }),
        )
        .unwrap();
    for _ in 0..50 {
        if api.tail_listeners() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(api.tail_listeners(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tail_limits_and_bad_parameters() {
    let dir = tempfile::tempdir().unwrap();
    let api = Api::new(engine(dir.path()));
    // Text search and time ranges are not tail filters.
    for q in ["q=hello", "from=2026-12-01", "status=maybe"] {
        let (status, _, _) = get(&api, &format!("/api/v1/tail?{q}")).await;
        assert_eq!(status, 400, "{q}");
    }
    assert_eq!(
        api.handle(None, "/api/v1/tail", "").await.status,
        401,
        "a tail needs a key like every read"
    );
    let mut open = Vec::new();
    for _ in 0..qulight_api::tail::MAX_LISTENERS {
        open.push(open_tail(&api, "").await);
    }
    let r = api.handle(Some(&caller()), "/api/v1/tail", "").await;
    assert_eq!(r.status, 503);
    // Closing (server shutdown) ends every stream and refuses new ones.
    api.close();
    for mut rx in open {
        let end = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(c) = rx.next().await {
                c.unwrap();
            }
        })
        .await;
        assert!(end.is_ok(), "a tail stream did not end on close");
    }
    let r = api.handle(Some(&caller()), "/api/v1/tail", "").await;
    assert_eq!(r.status, 503);
}

#[tokio::test]
async fn me_and_usage_by_two_fields() {
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(dir.path());
    let api = Api::new(engine.clone());
    let me = get_json(&api, "/api/v1/me").await;
    assert_eq!(me["project"], "app");
    assert_eq!(me["project_id"], 1);
    assert!(me["version"].is_string());

    engine
        .append(1, T0, conversation(&Conv::default()))
        .unwrap();
    engine
        .append(
            1,
            T0 + 86_400 * SEC + 60 * SEC,
            conversation(&Conv {
                trace: 2,
                model: "claude-sonnet-4-5",
                start: T0 + 86_400 * SEC + 60 * SEC,
                ..Conv::default()
            }),
        )
        .unwrap();
    let range = "from=2026-12-01&to=2026-12-05";
    let u = get_json(&api, &format!("/api/v1/usage?{range}&group_by=day,model")).await;
    assert_eq!(u["group_by"], "day,model");
    let keys: Vec<(String, String)> = u["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| {
            (
                g["key"].as_str().unwrap().to_owned(),
                g["key2"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert!(keys.contains(&("2026-12-01".into(), "gpt-4o-mini".into())));
    assert!(keys.contains(&("2026-12-02".into(), "claude-sonnet-4-5".into())));
    let llm: u64 = u["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["llm_call_count"].as_u64().unwrap())
        .sum();
    assert_eq!(llm, 6);
    // One field: no key2, as before.
    let u = get_json(&api, &format!("/api/v1/usage?{range}&group_by=model")).await;
    assert!(u["groups"][0].get("key2").is_none());
    for bad in ["day,model,kind", "day,color"] {
        let (status, _, _) = get(&api, &format!("/api/v1/usage?group_by={bad}")).await;
        assert_eq!(status, 400, "{bad}");
    }
}
