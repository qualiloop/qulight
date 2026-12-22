//! Payloads recorded from real runs against Amazon Bedrock (Nova Micro and Lite), December
//! 2026, scrubbed of keys, account ids and host names. Each fixture is what one demo agent
//! sent over OTLP: the OpenTelemetry Bedrock instrumentation (spans, log events and
//! metrics), OpenLLMetry's Bedrock instrumentation, Strands Agents, and the Vercel AI SDK
//! (current and legacy spans). The inputs are in `tests/fixtures/real_*.json`.

#![allow(clippy::doc_markdown, reason = "prose names products")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::cast_precision_loss,
    reason = "test code on small fixed fixtures"
)]

use crate::common;

use common::{by_name, close, fixture, tokens};
use qulight_normalise::input::StatusCode;
use qulight_normalise::model::{
    ObservationKind, Part, PointKind, Role, Source, Span, TokenType, UsageRole,
};
use qulight_normalise::{Normaliser, otlp_json};

/// Spans of `real_<name>.traces.json`, with `real_<name>.logs.json` when there is one.
fn run(name: &str) -> Vec<Span> {
    let traces = otlp_json::parse_traces(&fixture(&format!("real_{name}.traces.json"))).unwrap();
    let path = format!(
        "{}/tests/fixtures/real_{name}.logs.json",
        env!("CARGO_MANIFEST_DIR")
    );
    match std::fs::read_to_string(path) {
        Ok(logs) => Normaliser::new().normalise_all(traces, otlp_json::parse_logs(&logs).unwrap()),
        Err(_) => Normaliser::new().normalise_traces(traces),
    }
}

fn billable(spans: &[Span]) -> (u64, u64) {
    spans
        .iter()
        .filter(|s| s.usage_role == UsageRole::Billable)
        .filter_map(|s| s.usage.as_ref())
        .fold((0, 0), |(i, o), u| {
            (
                i + u.input_tokens.unwrap_or(0),
                o + u.output_tokens.unwrap_or(0),
            )
        })
}

fn llm(spans: &[Span]) -> Vec<&Span> {
    spans
        .iter()
        .filter(|s| s.kind == ObservationKind::Llm)
        .collect()
}

fn results(m: &qulight_normalise::model::Message) -> usize {
    m.parts
        .iter()
        .filter(|p| matches!(p, Part::ToolResult { .. }))
        .count()
}

#[test]
fn bedrock_nova_is_priced() {
    // Nova Micro: 0.035 in, 0.14 out per million tokens.
    let spans = run("botocore_chat");
    let calls = llm(&spans);
    assert_eq!(calls.len(), 2);
    for s in calls {
        let u = s.usage.as_ref().unwrap();
        let want =
            (u.input_tokens.unwrap() as f64 * 0.035 + u.output_tokens.unwrap() as f64 * 0.14) / 1e6;
        close(
            s.cost.as_ref().expect("cost for Nova Micro").total_usd,
            want,
        );
    }
}

#[test]
fn botocore_converse_log_events_join_the_span() {
    let spans = run("botocore_chat");
    let stream = spans
        .iter()
        .find(|s| s.kind == ObservationKind::Llm && s.input.len() == 3)
        .expect("the second call carries the first answer as history");
    assert_eq!(
        stream.source,
        Source::OtelGenAi(qulight_normalise::model::SemconvGeneration::V1_28)
    );
    assert_eq!(stream.provider.as_deref(), Some("aws.bedrock"));
    assert_eq!(
        stream.request_model.as_deref(),
        Some("us.amazon.nova-micro-v1:0")
    );
    assert_eq!(stream.system.len(), 1);
    assert_eq!(stream.input[2].role, Role::User);
    assert_eq!(stream.output.len(), 1);
    assert_eq!(stream.finish_reasons, vec!["end_turn".to_owned()]);
}

#[test]
fn botocore_tool_results_are_not_doubled() {
    // The instrumentation sends each tool result as a tool message and again inside the
    // user message that carries it to the model; the conversation keeps the latter.
    let spans = run("botocore_tools");
    let calls = llm(&spans);
    assert_eq!(calls.len(), 3);
    let last = calls.iter().max_by_key(|s| s.input.len()).unwrap();
    assert!(
        last.input.iter().all(|m| m.role != Role::Tool),
        "{:?}",
        last.input.iter().map(|m| &m.role).collect::<Vec<_>>()
    );
    let carried: usize = last.input.iter().map(results).sum();
    assert_eq!(carried, 4, "three results, then the calculator result");
    assert_eq!(billable(&spans), (2034, 313));
}

#[test]
fn botocore_errors_keep_type_message_and_no_tokens() {
    let spans = run("botocore_error");
    let bad = by_name(&spans, "chat amazon.nova-nano-v9:0");
    assert_eq!(bad.status.code, StatusCode::Error);
    assert_eq!(bad.error_type.as_deref(), Some("ValidationException"));
    assert!(
        bad.status
            .message
            .as_deref()
            .unwrap()
            .contains("model identifier is invalid")
    );
    assert!(bad.cost.is_none());
    // The reply cut off by max tokens is not an error; its finish reason says so.
    let cut = by_name(&spans, "chat us.amazon.nova-micro-v1:0");
    assert_eq!(cut.status.code, StatusCode::Unset);
    assert_eq!(cut.finish_reasons, vec!["max_tokens".to_owned()]);
    let denied = run("botocore_denied");
    let d = denied
        .iter()
        .find(|s| s.kind == ObservationKind::Llm)
        .unwrap();
    assert_eq!(d.error_type.as_deref(), Some("ResourceNotFoundException"));
    assert_eq!(
        d.request_model.as_deref(),
        Some("us.anthropic.claude-haiku-4-5-20251001-v1:0")
    );
}

#[test]
fn botocore_token_metric_matches_the_spans() {
    let m = otlp_json::parse_metrics(&fixture("real_botocore_chat.metrics.json")).unwrap();
    let out = Normaliser::new().normalise_metrics(m);
    let mut input = 0.0;
    let mut output = 0.0;
    for p in &out.points {
        match p.kind {
            PointKind::Tokens(TokenType::Input) => input = p.value,
            PointKind::Tokens(TokenType::Output) => output = p.value,
            _ => {}
        }
    }
    assert_eq!((input, output), (47.0, 12.0));
}

#[test]
fn openllmetry_bedrock_tool_loop() {
    let spans = run("traceloop_bedrock_tools");
    assert_eq!(spans.len(), 3);
    for s in &spans {
        assert_eq!(s.source, Source::OpenLlmetry);
        assert_eq!(s.kind, ObservationKind::Llm);
        assert_eq!(s.provider.as_deref(), Some("aws.bedrock"));
        assert_eq!(s.tool_definitions.len(), 3);
        assert_eq!(s.session_id.as_deref(), Some("sess-tools-traceloop"));
        assert!(s.cost.is_some(), "Nova Micro cost");
    }
    assert_eq!(billable(&spans), (2034, 313));
    let first = spans.iter().find(|s| tokens(s).0 == Some(502)).unwrap();
    assert!(matches!(first.output[0].parts[0], Part::Text(_)) || !first.output.is_empty());
}

#[test]
fn openllmetry_bedrock_error() {
    let spans = run("traceloop_bedrock_error");
    let bad = by_name(&spans, "chat nova-nano-v9:0");
    assert_eq!(bad.status.code, StatusCode::Error);
    assert_eq!(bad.error_type.as_deref(), Some("ValidationException"));
}

#[test]
fn strands_tool_agent() {
    let spans = run("strands_tools");
    assert_eq!(billable(&spans), (1098, 151));
    for s in &spans {
        assert_eq!(s.session_id.as_deref(), Some("sess-strands-tools"));
    }
    // Strands names itself, not the provider; the Bedrock model id gives the provider.
    assert!(
        llm(&spans)
            .iter()
            .all(|s| s.provider.as_deref() == Some("aws.bedrock"))
    );
    let agent = by_name(&spans, "invoke_agent weather-agent");
    assert_eq!(agent.kind, ObservationKind::Agent);
    assert_eq!(agent.usage_role, UsageRole::Aggregate);
    let tool = spans
        .iter()
        .find(|s| s.name == "execute_tool get_weather")
        .unwrap();
    assert_eq!(tool.kind, ObservationKind::Tool);
    // The call is the input and the result the output; no empty placeholder result.
    assert!(matches!(
        tool.input[0].parts[0],
        Part::ToolCall { ref name, .. } if name == "get_weather"
    ));
    assert!(
        matches!(tool.output[0].parts[0], Part::ToolResult { response: ref r, .. } if !r.is_null())
    );
    assert!(llm(&spans).iter().all(|s| s.cost.is_some()));
}

#[test]
fn strands_planner_hands_to_worker() {
    let spans = run("strands_multi");
    assert_eq!(billable(&spans), (3680, 272));
    let names: Vec<_> = spans
        .iter()
        .filter(|s| s.kind == ObservationKind::Agent)
        .filter_map(|s| s.agent.as_ref().and_then(|a| a.name.clone()))
        .collect();
    assert!(names.contains(&"planner".to_owned()) && names.contains(&"worker".to_owned()));
    // The planner called the worker twice at once; Strands refused the second call.
    let failed: Vec<_> = spans
        .iter()
        .filter(|s| s.status.code == StatusCode::Error)
        .collect();
    assert_eq!(failed.len(), 1);
    assert!(
        failed[0]
            .status
            .message
            .as_deref()
            .unwrap()
            .contains("Concurrent invocations")
    );
}

#[test]
fn vercel_ai_sdk_current_spans() {
    let spans = run("aisdk_modern_tools");
    assert_eq!(billable(&spans), (1194, 150));
    let agent = spans
        .iter()
        .find(|s| s.kind == ObservationKind::Agent)
        .unwrap();
    assert_eq!(
        agent.agent.as_ref().and_then(|a| a.name.as_deref()),
        Some("weather-agent")
    );
    let tools: Vec<_> = spans
        .iter()
        .filter(|s| s.kind == ObservationKind::Tool)
        .collect();
    assert_eq!(tools.len(), 3);
    assert!(
        tools
            .iter()
            .all(|t| t.tool.as_ref().is_some_and(|c| c.result.is_some()))
    );
    assert!(
        llm(&spans)
            .iter()
            .all(|s| s.cost.is_some() && s.tool_definitions.len() == 2)
    );
}

#[test]
fn vercel_ai_sdk_legacy_spans_keep_the_session() {
    let spans = run("aisdk_legacy_rag");
    assert_eq!(billable(&spans), (111, 23));
    assert!(
        spans
            .iter()
            .all(|s| s.session_id.as_deref() == Some("sess-aisdk-rag"))
    );
    let call = llm(&spans)[0];
    assert!(call.cost.is_some());
    assert_eq!(call.output.len(), 1);
}
