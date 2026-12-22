//! Payloads recorded from real SDKs and tracing libraries talking to a local fake model
//! server in December 2026:
//! OpenAI Python SDK 3.66 and Anthropic SDK 2.19 traced by OpenLLMetry (traceloop-sdk
//! 0.63.1), OpenTelemetry GenAI openai-v2 2.4b0 and OpenInference; LangChain and LlamaIndex
//! on top. The fake server's answers and token counts are known, so the numbers below are
//! exact. No real model was called.

#![allow(clippy::doc_markdown, reason = "prose names products")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::cast_precision_loss,
    reason = "test code on small fixed fixtures"
)]

use crate::common;

use common::{close, fixture};
use qulight_normalise::input::StatusCode;
use qulight_normalise::model::{ObservationKind, Part, Source, Span, UsageRole};
use qulight_normalise::{Normaliser, otlp_json};

fn run(name: &str) -> Vec<Span> {
    let traces = otlp_json::parse_traces(&fixture(&format!("sdk_{name}.traces.json"))).unwrap();
    let path = format!(
        "{}/tests/fixtures/sdk_{name}.logs.json",
        env!("CARGO_MANIFEST_DIR")
    );
    match std::fs::read_to_string(path) {
        Ok(logs) => Normaliser::new().normalise_all(traces, otlp_json::parse_logs(&logs).unwrap()),
        Err(_) => Normaliser::new().normalise_traces(traces),
    }
}

/// Input, output, cache read, cache write, reasoning and cost over the billable spans.
fn billable(spans: &[Span]) -> (u64, u64, u64, u64, u64, f64) {
    let mut t = (0, 0, 0, 0, 0, 0.0);
    for s in spans.iter().filter(|s| s.usage_role == UsageRole::Billable) {
        if let Some(u) = &s.usage {
            t.0 += u.input_tokens.unwrap_or(0);
            t.1 += u.output_tokens.unwrap_or(0);
            t.2 += u.cache_read_tokens.unwrap_or(0);
            t.3 += u.cache_write_tokens.unwrap_or(0);
            t.4 += u.reasoning_tokens.unwrap_or(0);
        }
        t.5 += s.cost.as_ref().map_or(0.0, |c| c.total_usd);
    }
    t
}

fn llm(spans: &[Span]) -> Vec<&Span> {
    spans
        .iter()
        .filter(|s| s.kind == ObservationKind::Llm && s.usage_role == UsageRole::Billable)
        .collect()
}

fn has_tool_call(spans: &[Span], name: &str) -> bool {
    spans.iter().flat_map(|s| &s.output).any(|m| {
        m.parts
            .iter()
            .any(|p| matches!(p, Part::ToolCall { name: n, .. } if n == name))
    })
}

/// gpt-4o-mini: 0.15 in, 0.075 cached in, 0.6 out per million tokens.
fn gpt4o_mini(input: u64, cached: u64, output: u64) -> f64 {
    ((input - cached) as f64 * 0.15 + cached as f64 * 0.075 + output as f64 * 0.6) / 1e6
}

/// claude-haiku-4-5: 1 in, 0.1 cache read, 1.25 cache write, 5 out per million tokens.
fn haiku(input: u64, read: u64, write: u64, output: u64) -> f64 {
    ((input - read - write) as f64 + read as f64 * 0.1 + write as f64 * 1.25 + output as f64 * 5.0)
        / 1e6
}

#[test]
fn openllmetry_openai_tool_loop() {
    let spans = run("openai_traceloop_tools");
    assert_eq!(llm(&spans).len(), 3);
    let (i, o, ..) = billable(&spans);
    assert_eq!((i, o), (1000, 21));
    assert!(has_tool_call(&spans, "get_weather") && has_tool_call(&spans, "add"));
    assert!(spans.iter().all(|s| s.source == Source::OpenLlmetry));
    assert!(spans.iter().all(|s| s.session_id.is_some()));
}

#[test]
fn otel_genai_openai_spans_and_events_agree() {
    // Same run, content on the spans (SPAN_ONLY) and in log events (EVENT_ONLY).
    for name in ["openai_otelgenai_tools", "openai_otelgenai_events"] {
        let spans = run(name);
        let (i, o, cr, ..) = billable(&spans);
        assert_eq!((i, o, cr), (1000, 21, 0), "{name}");
        assert!(has_tool_call(&spans, "get_weather"), "{name}");
        let last = llm(&spans)
            .into_iter()
            .find(|s| s.finish_reasons == ["stop"])
            .unwrap();
        assert!(last.output[0].text_content().contains("The tool returned"));
        assert!(!last.system.is_empty(), "{name}: system prompt");
    }
}

#[test]
fn openinference_openai_error_keeps_model_and_message() {
    // The failed call has no response, and OpenInference sets no model name on it: the
    // model is only in llm.invocation_parameters.
    let spans = run("openai_oi_errors");
    let bad = spans
        .iter()
        .find(|s| s.status.code == StatusCode::Error)
        .unwrap();
    assert_eq!(bad.request_model.as_deref(), Some("gpt-4o-mini"));
    assert!(
        bad.status
            .message
            .as_deref()
            .unwrap()
            .contains("rate limit error")
    );
    let cut = spans
        .iter()
        .find(|s| s.finish_reasons == ["length"])
        .expect("the cut-off reply");
    assert_eq!(cut.status.code, StatusCode::Ok);
}

#[test]
fn openinference_reasoning_tokens_are_inside_the_output() {
    let spans = run("openai_oi_reason");
    let (i, o, _, _, r, cost) = billable(&spans);
    assert_eq!((i, o, r), (152, 34, 11));
    // o4-mini: 1.1 in, 4.4 out per million; reasoning is billed as output.
    close(cost, (152.0 * 1.1 + 34.0 * 4.4) / 1e6);
}

#[test]
fn openllmetry_responses_api_counts_cached_tokens() {
    let spans = run("openai_resp_traceloop_chat");
    let (i, o, cr, w, _, cost) = billable(&spans);
    assert_eq!((i, o, cr, w), (288, 44, 125, 0));
    close(cost, gpt4o_mini(143, 125, 21) + gpt4o_mini(145, 0, 23));
}

#[test]
fn openinference_responses_api_tool_loop() {
    let spans = run("openai_resp_oi_tools");
    let (i, o, cr, ..) = billable(&spans);
    assert_eq!((i, o, cr), (920, 21, 250));
    assert!(has_tool_call(&spans, "add"));
}

#[test]
fn anthropic_sdk_span_and_openllmetry_span_count_once() {
    // The Anthropic SDK 2.x traces its own calls; OpenLLMetry adds a second record of each
    // call with the same response id. Both arrive in one export: one is counted.
    let spans = run("anthropic_traceloop_chat");
    assert_eq!(
        spans
            .iter()
            .filter(|s| s.usage_role == UsageRole::Duplicate)
            .count(),
        2
    );
    // The SDK's own span has the stop reason only as anthropic.message.stop_reason.
    assert!(
        spans
            .iter()
            .filter(|s| s.name == "anthropic.messages.create")
            .all(|s| s.finish_reasons == ["end_turn"])
    );
    let (i, o, cr, w, _, cost) = billable(&spans);
    assert_eq!((i, o, cr, w), (322, 44, 125, 125));
    close(cost, haiku(160, 125, 0, 21) + haiku(162, 0, 125, 23));
}

#[test]
fn openinference_anthropic_tool_loop_with_cache() {
    let spans = run("anthropic_oi_tools");
    let (i, o, cr, w, _, cost) = billable(&spans);
    assert_eq!((i, o, cr, w), (977, 21, 250, 125));
    assert!(cost > 0.0);
    assert!(has_tool_call(&spans, "get_weather"));
}

#[test]
fn langchain_streamed_anthropic_has_no_empty_finish_reason() {
    // LangChain sends "" as the finish reason of a streamed reply.
    let spans = run("langchain_anthropic_traceloop_chat");
    for s in &spans {
        assert!(
            s.finish_reasons.iter().all(|r| !r.is_empty()),
            "{}: {:?}",
            s.name,
            s.finish_reasons
        );
    }
}

#[test]
fn llamaindex_rag_spans_are_typed() {
    for name in ["llamaindex_oi_rag", "llamaindex_traceloop_rag"] {
        let spans = run(name);
        assert!(
            spans.iter().any(|s| s.kind == ObservationKind::Embedding),
            "{name}"
        );
        let answered = spans
            .iter()
            .filter(|s| s.kind == ObservationKind::Llm)
            .any(|s| {
                s.usage
                    .as_ref()
                    .is_some_and(|u| u.input_tokens == Some(386))
            });
        assert!(answered, "{name}: the query-engine call, 386 in");
    }
}

#[test]
fn openinference_langgraph_agents_take_their_graph_names() {
    // A planner graph whose tool calls a worker graph (LangGraph, OpenAI, OpenInference;
    // the recording without its content). OpenInference names each graph's model node
    // "agent"; the graphs' own runs are named "planner" and "worker".
    let spans = run("langgraph_oi_multi");
    let mut names: Vec<(&str, &str)> = spans
        .iter()
        .filter(|s| s.kind == ObservationKind::Agent)
        .map(|s| {
            let parent = s.parent_span_id.as_deref().unwrap_or_default();
            let graph = spans.iter().find(|p| p.span_id == parent).unwrap();
            (
                graph.name.as_str(),
                s.agent.as_ref().and_then(|a| a.name.as_deref()).unwrap(),
            )
        })
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            ("planner", "planner"),
            ("planner", "planner"),
            ("worker", "worker"),
            ("worker", "worker")
        ]
    );
}
