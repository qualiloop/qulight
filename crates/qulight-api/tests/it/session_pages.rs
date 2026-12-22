//! A session view read in pages (`limit` and `cursor`): the pages put together give the
//! whole view, each page stays within the view bound, and a session too large for one
//! answer opens that way.

use std::collections::HashMap;

use crate::common;

use common::{Conv, SEC, T0, conversation, engine, get, get_json, id8, id16, msg};
use qulight_api::Api;
use qulight_store::SpanRecord;
use serde_json::{Value as Json, json};

/// One trace of a coding agent's prompt log: a span with the user's prompt only.
fn prompt(session: &str, trace: u64, start: u64, text: &str) -> SpanRecord {
    SpanRecord {
        trace_id: id16(trace, 9),
        span_id: id8(trace * 1000),
        session: session.to_owned(),
        name: "user_prompt".into(),
        source: "claude-code".into(),
        kind: "event".into(),
        start,
        end: start,
        status: 1,
        attrs: json!({"correlation": {"prompt_id": format!("p{trace}")}}).to_string(),
        items: vec![msg("in", "user", text)],
        ..SpanRecord::default()
    }
}

/// A session of `traces` agent traces (each call sends the history so far, `pad` bytes
/// per message) with a prompt record before each, as coding agents log them.
fn session(name: &str, traces: u64, turns: usize, pad: usize) -> Vec<SpanRecord> {
    let mut spans = Vec::new();
    for t in 0..traces {
        let start = T0 + 3600 * SEC + t * 60 * SEC;
        spans.push(prompt(name, 500 + t, start, &format!("prompt {t}")));
        spans.extend(conversation(&Conv {
            session: name,
            trace: t + 1,
            turns,
            start: start + SEC,
            pad,
            ..Conv::default()
        }));
    }
    spans
}

/// An API over the spans with the view bound set to `limit`.
fn api_with(spans: Vec<SpanRecord>, limit: usize) -> (tempfile::TempDir, Api) {
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(dir.path());
    engine.append(1, T0, spans).unwrap();
    engine.flush().unwrap();
    let mut api = Api::new(engine);
    api.set_view_limit(limit);
    (dir, api)
}

/// Every page of a session view, and the largest page in bytes.
async fn pages(api: &Api, path: &str, limit: usize) -> (Vec<Json>, usize) {
    let mut out = Vec::new();
    let mut biggest = 0;
    let mut cursor: Option<String> = None;
    loop {
        let url = match &cursor {
            Some(c) => format!("{path}?limit={limit}&cursor={c}"),
            None => format!("{path}?limit={limit}"),
        };
        let (status, _, body) = get(api, &url).await;
        let page: Json = serde_json::from_slice(&body).unwrap();
        assert_eq!(status, 200, "{url}: {page}");
        biggest = biggest.max(body.len());
        cursor = page["next_cursor"].as_str().map(str::to_owned);
        out.push(page);
        if cursor.is_none() {
            return (out, biggest);
        }
        assert!(out.len() < 1000, "pages do not end");
    }
}

/// A view with content written out in place of indexes: spans (sorted as the server
/// sorts them) and threads of messages as (role, parts), the form a message has in the
/// history and in the reply alike.
fn resolved(spans: &[Json], content: &dyn Fn(&Json) -> Json, threads: &[Vec<Json>]) -> Json {
    let mut spans: Vec<Json> = spans
        .iter()
        .map(|sp| {
            let mut sp = sp.clone();
            for k in ["system", "tool_call", "input_value", "output_value"] {
                if !sp[k].is_null() {
                    sp[k] = content(&sp[k]);
                }
            }
            for k in ["tool_definitions", "input", "output"] {
                if let Some(a) = sp[k].as_array() {
                    sp[k] = Json::Array(a.iter().map(content).collect());
                }
            }
            sp
        })
        .collect();
    let key = |s: &Json| {
        (
            s["start_unix_nano"]
                .as_str()
                .unwrap()
                .parse::<u64>()
                .unwrap(),
            s["trace_id"].as_str().unwrap().to_owned(),
            s["span_id"].as_str().unwrap().to_owned(),
        )
    };
    spans.sort_by_key(key);
    let threads: Vec<Json> = threads
        .iter()
        .map(|t| {
            Json::Array(
                t.iter()
                    .map(|i| {
                        let m = content(i);
                        json!([m["role"], m["parts"]])
                    })
                    .collect(),
            )
        })
        .collect();
    json!({"spans": spans, "threads": threads})
}

fn whole(v: &Json) -> Json {
    let content = v["content"].as_array().unwrap().clone();
    let at = |i: &Json| content[usize::try_from(i.as_u64().unwrap()).unwrap()].clone();
    let threads: Vec<Vec<Json>> = v["threads"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["messages"].as_array().unwrap().clone())
        .collect();
    resolved(v["spans"].as_array().unwrap(), &at, &threads)
}

/// Pages put together as the web UI does: content by id, each thread by its place.
fn joined(pages: &[Json]) -> Json {
    let mut content: Vec<Json> = Vec::new();
    let mut by_id: HashMap<String, usize> = HashMap::new();
    let mut spans = Vec::new();
    let mut threads: Vec<Vec<Json>> = Vec::new();
    for p in pages {
        let map: Vec<usize> = p["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| {
                let id = x["id"].as_str().unwrap().to_owned();
                *by_id.entry(id).or_insert_with(|| {
                    content.push(x.clone());
                    content.len() - 1
                })
            })
            .collect();
        let local = |i: &Json| json!(map[usize::try_from(i.as_u64().unwrap()).unwrap()]);
        for sp in p["spans"].as_array().unwrap() {
            let mut sp = sp.clone();
            for k in ["system", "tool_call", "input_value", "output_value"] {
                if !sp[k].is_null() {
                    sp[k] = local(&sp[k]);
                }
            }
            for k in ["tool_definitions", "input", "output"] {
                if let Some(a) = sp[k].as_array() {
                    sp[k] = Json::Array(a.iter().map(local).collect());
                }
            }
            spans.push(sp);
        }
        for (j, t) in p["threads"].as_array().unwrap().iter().enumerate() {
            if threads.len() <= j {
                threads.push(Vec::new());
            }
            threads[j].extend(t["messages"].as_array().unwrap().iter().map(local));
        }
    }
    let at = |i: &Json| content[usize::try_from(i.as_u64().unwrap()).unwrap()].clone();
    resolved(&spans, &at, &threads)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pages_put_together_give_the_whole_view() {
    // 12 traces of 4 calls with 3 KB messages: about 400 KB of content, a 1 MiB bound
    // keeps about 340 KB per page.
    let spans = session("s1", 12, 4, 3_000);
    let (_d, api) = api_with(spans, 1 << 20);
    let all = get_json(&api, "/api/v1/sessions/s1").await;
    let (ps, biggest) = pages(&api, "/api/v1/sessions/s1", 10_000).await;
    assert!(ps.len() > 1, "one page only");
    assert!(biggest <= 1 << 20, "a page of {biggest} bytes");
    assert_eq!(whole(&all), joined(&ps));
    for p in &ps {
        assert_eq!(p["session"], all["session"]);
        assert_eq!(p["traces"], all["traces"]);
    }
    // The prompts of all pages are one conversation, as in the whole view.
    let prompts = whole(&all)["threads"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| t[0][1][0]["text"] == "prompt 0")
        .count();
    assert_eq!(prompts, 1);

    // A page of fewer traces than fit.
    let (ps, _) = pages(&api, "/api/v1/sessions/s1", 1).await;
    assert_eq!(ps.len(), 24, "12 prompt traces and 12 agent traces");
    assert_eq!(whole(&all), joined(&ps));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_over_the_bound_opens_in_pages() {
    // 40 traces with 20 KB messages: about 6 MB of distinct content, over the 2 MiB bound.
    let spans = session("big", 40, 3, 20_000);
    let n = spans.len();
    let (_d, api) = api_with(spans, 2 << 20);
    let (status, _, _) = get(&api, "/api/v1/sessions/big").await;
    assert_eq!(status, 413);
    let (ps, biggest) = pages(&api, "/api/v1/sessions/big", 10_000).await;
    assert!(ps.len() >= 3, "{} pages", ps.len());
    assert!(biggest <= 2 << 20, "a page of {biggest} bytes");
    let got: usize = ps
        .iter()
        .map(|p| p["spans"].as_array().unwrap().len())
        .sum();
    assert_eq!(got, n);
    assert_eq!(ps[0]["session"]["span_count"], n);
    // Every message is on the page of its span, in full.
    for p in &ps {
        for c in p["content"].as_array().unwrap() {
            assert_ne!(c["type"], "unknown");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_trace_over_the_bound_is_refused_in_pages_too() {
    let spans = conversation(&Conv {
        session: "one",
        turns: 6,
        pad: 200_000,
        ..Conv::default()
    });
    let (_d, api) = api_with(spans, 1 << 20);
    let (status, _, body) = get(&api, "/api/v1/sessions/one?limit=10").await;
    assert_eq!(status, 413, "{}", String::from_utf8_lossy(&body));
    assert!(String::from_utf8_lossy(&body).contains("export"));
}

/// Timing of a normal and a big session view, whole and in pages. Ignored by default; run
/// in release:
///
/// ```text
/// cargo test --release -p qulight-api --test it -- session_pages::bench --ignored --nocapture
/// ```
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "benchmark: run in release with --ignored"]
async fn bench_session_view() {
    // Normal: 12 traces, 1 KB messages. Big: 170 traces, 18 KB messages, about 37 MB of
    // distinct content (the size of a long coding agent session).
    for (name, traces, pad) in [("normal", 12, 1_000), ("big", 170, 18_000)] {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path());
        engine.append(1, T0, session(name, traces, 4, pad)).unwrap();
        engine.flush().unwrap();
        engine.seal_all().unwrap();
        let api = Api::new(engine);
        let path = format!("/api/v1/sessions/{name}");
        for _ in 0..3 {
            let t = std::time::Instant::now();
            let (status, _, body) = get(&api, &path).await;
            let whole = t.elapsed();
            let t = std::time::Instant::now();
            let (ps, biggest) = pages(&api, &path, 10_000).await;
            let paged = t.elapsed();
            println!(
                "{name}: whole {status} {} bytes in {whole:.2?}; {} pages (largest {biggest} bytes) in {paged:.2?}",
                body.len(),
                ps.len()
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn page_parameters_are_checked() {
    let (_d, api) = api_with(session("s1", 2, 2, 10), 1 << 20);
    for (path, want) in [
        ("/api/v1/sessions/s1?limit=0", 400),
        ("/api/v1/sessions/s1?limit=10001", 400),
        ("/api/v1/sessions/s1?cursor=nope", 400),
        ("/api/v1/sessions/s1?limit=5&format=markdown", 400),
        ("/api/v1/sessions/nope?limit=5", 404),
        ("/api/v1/sessions/s1?limit=5", 200),
    ] {
        let (status, _, body) = get(&api, path).await;
        assert_eq!(status, want, "{path}: {}", String::from_utf8_lossy(&body));
    }
    // A cursor past the last trace gives an empty last page.
    let p = get_json(
        &api,
        "/api/v1/sessions/s1?cursor=18446744073709551615-ffffffffffffffffffffffffffffffff",
    )
    .await;
    assert_eq!(p["spans"], json!([]));
    assert_eq!(p["next_cursor"], Json::Null);
}
