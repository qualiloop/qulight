//! Synthetic sessions for the API tests and the export benchmark (no model calls).

#![allow(dead_code, reason = "each test file uses a different part")]

use std::sync::Arc;

use qulight_api::{Api, Caller};
use qulight_store::fault::Faults;
use qulight_store::record::canonical;
use qulight_store::{Engine, SpanRecord, StoreConfig};
use serde_json::{Value as Json, json};

/// 2026-12-01T00:00:00Z in ns.
pub(crate) const T0: u64 = 1_796_083_200_000_000_000;
pub(crate) const SEC: u64 = 1_000_000_000;

pub(crate) fn engine(dir: &std::path::Path) -> Arc<Engine> {
    let mut cfg = StoreConfig::new(dir.join("store"), dir.join("wal"));
    cfg.background = false;
    cfg.faults = Arc::new(Faults::none());
    cfg.clock = Arc::new(|| T0 + 40 * 86_400 * SEC);
    // Day digests in several passes, as large days get them.
    cfg.digest_pass_rows = 16;
    Arc::new(Engine::open(cfg).unwrap().0)
}

pub(crate) fn msg(tag: &str, role: &str, text: &str) -> Vec<u8> {
    canonical(&json!({
        "t": tag,
        "role": role,
        "parts": [{"type": "text", "text": text}],
        "name": null,
        "finish_reason": if tag == "out" { json!("stop") } else { Json::Null },
    }))
}

pub(crate) fn system(text: &str) -> Vec<u8> {
    canonical(&json!({"t": "system", "parts": [{"type": "text", "text": text}]}))
}

pub(crate) fn tool_call(name: &str, args: &Json, result: &Json) -> Vec<u8> {
    canonical(
        &json!({"t": "tool", "name": name, "id": "call_1", "arguments": args, "result": result, "success": true}),
    )
}

pub(crate) fn id16(a: u64, b: u64) -> [u8; 16] {
    let mut t = [0u8; 16];
    t[..8].copy_from_slice(&a.to_be_bytes());
    t[8..].copy_from_slice(&b.to_be_bytes());
    t
}

pub(crate) fn id8(a: u64) -> [u8; 8] {
    a.to_be_bytes()
}

/// What a synthetic conversation looks like.
pub(crate) struct Conv<'a> {
    pub(crate) session: &'a str,
    pub(crate) trace: u64,
    pub(crate) turns: usize,
    pub(crate) start: u64,
    pub(crate) model: &'a str,
    pub(crate) agent: &'a str,
    pub(crate) user: &'a str,
    pub(crate) error_at: Option<usize>,
    /// Bytes of filler per message (to make big sessions).
    pub(crate) pad: usize,
}

impl Default for Conv<'_> {
    fn default() -> Self {
        Self {
            session: "s1",
            trace: 1,
            turns: 3,
            start: T0 + 3600 * SEC,
            model: "gpt-4o-mini",
            agent: "planner",
            user: "u1",
            error_at: None,
            pad: 0,
        }
    }
}

/// One trace: an agent root span, one model call per turn (each sending the whole history
/// so far), and a tool span.
pub(crate) fn conversation(c: &Conv<'_>) -> Vec<SpanRecord> {
    let tid = id16(c.trace, 7);
    let attrs = canonical(&json!({"agent": {"name": c.agent}, "user_id": c.user}));
    let attrs = String::from_utf8(attrs).unwrap();
    let filler = "x".repeat(c.pad);
    let root = SpanRecord {
        trace_id: tid,
        span_id: id8(c.trace * 100),
        session: c.session.to_owned(),
        name: format!("invoke_agent {}", c.agent),
        service: "app".into(),
        source: "otel-genai".into(),
        kind: "agent".into(),
        start: c.start,
        end: c.start + (c.turns as u64 + 2) * SEC,
        status: 1,
        attrs: attrs.clone(),
        ..SpanRecord::default()
    };
    let mut out = vec![root];
    let mut history: Vec<Vec<u8>> = vec![];
    for k in 0..c.turns {
        history.push(msg(
            "in",
            "user",
            &format!("question {k} of trace {}{filler}", c.trace),
        ));
        let reply = format!("answer {k} of trace {}{filler}", c.trace);
        let mut items = vec![system("You are a careful assistant.")];
        items.extend(history.iter().cloned());
        items.push(msg("out", "assistant", &reply));
        out.push(SpanRecord {
            trace_id: tid,
            span_id: id8(c.trace * 100 + 1 + k as u64),
            parent_id: id8(c.trace * 100),
            session: c.session.to_owned(),
            name: format!("chat {}", c.model),
            service: "app".into(),
            source: "otel-genai".into(),
            kind: "llm".into(),
            operation: "chat".into(),
            provider: "openai".into(),
            model: c.model.to_owned(),
            span_kind: 3,
            status: if c.error_at == Some(k) { 2 } else { 1 },
            start: c.start + (k as u64 + 1) * SEC,
            end: c.start + (k as u64 + 1) * SEC + SEC / 2,
            tokens: [100 * (k as u64 + 1), 20, 0, 0, 0],
            cost: 0.001 * (k as f64 + 1.0),
            attrs: attrs.clone(),
            items,
            ..SpanRecord::default()
        });
        history.push(msg("in", "assistant", &reply));
    }
    out.push(SpanRecord {
        trace_id: tid,
        span_id: id8(c.trace * 100 + 99),
        parent_id: id8(c.trace * 100),
        session: c.session.to_owned(),
        name: "execute_tool search".into(),
        service: "app".into(),
        source: "otel-genai".into(),
        kind: "tool".into(),
        start: c.start + (c.turns as u64 + 1) * SEC,
        end: c.start + (c.turns as u64 + 1) * SEC + SEC / 4,
        status: 1,
        attrs,
        items: vec![tool_call(
            "search",
            &json!({"q": "qulight"}),
            &json!("3 hits"),
        )],
        ..SpanRecord::default()
    });
    out
}

pub(crate) fn caller() -> Caller {
    Caller {
        project: 1,
        project_name: "app".into(),
        access: "read",
    }
}

pub(crate) async fn get(api: &Api, path_and_query: &str) -> (u16, String, Vec<u8>) {
    let (path, q) = path_and_query
        .split_once('?')
        .unwrap_or((path_and_query, ""));
    let c = caller();
    let reply = api.handle(Some(&c), path, q).await;
    let body = match reply.body {
        qulight_api::Body::Full(b) => b.to_vec(),
        qulight_api::Body::Stream(mut rx) => {
            let mut all = Vec::new();
            while let Some(b) = rx.next().await {
                let b = b.unwrap_or_else(|e| unreachable!("{e}"));
                all.extend_from_slice(&b);
            }
            all
        }
    };
    (reply.status, reply.content_type.to_owned(), body)
}

pub(crate) async fn get_json(api: &Api, path_and_query: &str) -> Json {
    let (status, _, body) = get(api, path_and_query).await;
    let v: Json = serde_json::from_slice(&body).unwrap_or(Json::Null);
    assert_eq!(status, 200, "{path_and_query}: {v}");
    v
}
