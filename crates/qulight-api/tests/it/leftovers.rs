//! What the API shows for edge cases of stored data: a prompt sent twice in a chat
//! recorded as prompts only, unknown prices, spans without an end time, and tool results
//! sent twice in two requests.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "test code fails loudly and uses small numbers"
)]

use crate::common;

use common::{SEC, T0, engine, get_json, id8, id16, msg};
use qulight_api::Api;
use qulight_store::SpanRecord;
use qulight_store::record::{
    FLAG_FRAGMENT, FLAG_FROM_LOG, FLAG_NO_END, FLAG_NO_PRICE, canonical, to_hex,
};
use serde_json::{Value as Json, json};

fn prompt(trace: u64, span: u64, at: u64, text: &str, attrs: &str) -> SpanRecord {
    SpanRecord {
        trace_id: id16(trace, 1),
        span_id: id8(span),
        session: "chat".into(),
        name: "codex.user_prompt".into(),
        kind: "event".into(),
        source: "codex".into(),
        flags: FLAG_FROM_LOG,
        start: at,
        end: at,
        attrs: attrs.into(),
        items: vec![msg("in", "user", text)],
        ..SpanRecord::default()
    }
}

fn texts(v: &Json, thread: usize) -> Vec<String> {
    v["threads"][thread]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| {
            v["content"][i.as_u64().unwrap() as usize]["parts"][0]["text"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect()
}

#[tokio::test]
async fn a_prompt_sent_again_in_a_chat_of_prompts_is_shown_again_in_one_conversation() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path());
    let s = T0 + 3600 * SEC;
    let turn = |n: u64| format!(r#"{{"correlation":{{"turn_id":"{n}"}}}}"#);
    e.append(
        1,
        s,
        vec![
            prompt(1, 1, s, "Fix the build.", "{}"),
            prompt(1, 2, s + 60 * SEC, "Thanks. Can you make it shorter?", "{}"),
            // The same prompt in the next turn, a minute later.
            prompt(
                1,
                3,
                s + 120 * SEC,
                "Thanks. Can you make it shorter?",
                "{}",
            ),
            // A second record of that turn's prompt (a span and a log event).
            prompt(
                1,
                4,
                s + 120 * SEC + 300_000_000,
                "Thanks. Can you make it shorter?",
                "{}",
            ),
            // Ids tell the turns apart however close they are.
            prompt(1, 5, s + 200 * SEC, "Go on.", &turn(5)),
            prompt(1, 6, s + 200 * SEC + 1, "Go on.", &turn(6)),
            prompt(1, 7, s + 200 * SEC + 2, "Go on.", &turn(6)),
        ],
    )
    .unwrap();
    let api = Api::new(e);
    let v = get_json(&api, "/api/v1/sessions/chat").await;
    assert_eq!(
        v["threads"].as_array().unwrap().len(),
        1,
        "{}",
        v["threads"]
    );
    assert_eq!(
        texts(&v, 0),
        [
            "Fix the build.",
            "Thanks. Can you make it shorter?",
            "Thanks. Can you make it shorter?",
            "Go on.",
            "Go on."
        ]
    );
}

#[tokio::test]
async fn unknown_cost_and_missing_end_are_null() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path());
    let s = T0 + 3600 * SEC;
    let base = SpanRecord {
        trace_id: id16(9, 1),
        kind: "llm".into(),
        name: "chat".into(),
        tokens: [100, 10, 0, 0, 0],
        start: s,
        end: s + SEC,
        attrs: "{}".into(),
        ..SpanRecord::default()
    };
    e.append(
        1,
        s,
        vec![
            SpanRecord {
                span_id: id8(1),
                cost: 0.25,
                ..base.clone()
            },
            SpanRecord {
                span_id: id8(2),
                flags: FLAG_NO_PRICE,
                ..base.clone()
            },
            SpanRecord {
                span_id: id8(3),
                flags: FLAG_NO_END,
                end: s,
                cost: 0.5,
                ..base.clone()
            },
        ],
    )
    .unwrap();
    let api = Api::new(e);
    let v = get_json(&api, &format!("/api/v1/traces/{}", to_hex(&id16(9, 1)))).await;
    let span = |id: u64| {
        v["spans"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["span_id"] == to_hex(&id8(id)))
            .unwrap()
            .clone()
    };
    assert_eq!(span(1)["cost_usd"], 0.25);
    assert_eq!(span(2)["cost_usd"], Json::Null);
    assert_eq!(span(2)["flags"], json!(["no_price"]));
    assert_eq!(span(3)["end_time"], Json::Null);
    assert_eq!(span(3)["duration_ms"], Json::Null);
    assert_eq!(span(3)["flags"], json!(["no_end_time"]));
    // The trace adds up the prices it knows.
    assert_eq!(v["trace"]["cost_usd"], 0.75);
}

fn result_msg(role: &str, id: &str) -> Vec<u8> {
    canonical(
        &json!({"t": "in", "role": role, "name": null, "finish_reason": null,
        "parts": [{"type": "tool_result", "id": id, "response": "42", "is_error": false}]}),
    )
}

#[tokio::test]
async fn tool_results_sent_twice_in_two_requests_are_shown_once() {
    let dir = tempfile::tempdir().unwrap();
    let e = engine(dir.path());
    let s = T0 + 3600 * SEC;
    let span = SpanRecord {
        trace_id: id16(5, 1),
        span_id: id8(1),
        kind: "llm".into(),
        name: "chat".into(),
        start: s,
        end: s + SEC,
        attrs: "{}".into(),
        items: vec![result_msg("user", "c1")],
        ..SpanRecord::default()
    };
    let frag = SpanRecord {
        flags: FLAG_FRAGMENT | FLAG_FROM_LOG,
        name: "gen_ai.tool.message".into(),
        items: vec![result_msg("tool", "c1")],
        ..span.clone()
    };
    e.append(1, s, vec![span]).unwrap();
    e.flush().unwrap();
    e.append(1, s, vec![frag]).unwrap();
    let api = Api::new(e.clone());
    for sealed in [false, true] {
        if sealed {
            e.seal_all().unwrap();
        }
        let v = get_json(&api, &format!("/api/v1/traces/{}", to_hex(&id16(5, 1)))).await;
        let spans = v["spans"].as_array().unwrap();
        assert_eq!(spans.len(), 1);
        assert_eq!(
            spans[0]["input"].as_array().unwrap().len(),
            1,
            "sealed {sealed}: {v}"
        );
    }
}
