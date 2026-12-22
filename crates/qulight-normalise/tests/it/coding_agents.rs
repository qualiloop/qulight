//! Coding agents: Claude Code, Codex CLI, Gemini CLI, Cursor, Copilot,
//! Cline, OpenCode.

#![allow(clippy::doc_markdown, reason = "prose names products")]

use crate::common;

use common::{
    billable_input, by_name, close, first_tool_call, fixture, logs, text, tokens, traces,
    wrap_logs, wrap_spans,
};
use qulight_normalise::input::{StatusCode, Temporality};
use qulight_normalise::model::{
    CacheConvention, CostSource, ObservationKind, Origin, Part, PointKind, Role, Source, Span,
    TokenType, UsageRole,
};
use qulight_normalise::{Normaliser, otlp_json};
use serde_json::json;

fn by_event<'a>(spans: &'a [Span], name: &str) -> Vec<&'a Span> {
    spans
        .iter()
        .filter(|s| s.origin == Origin::LogRecord(name.to_owned()))
        .collect()
}

#[test]
fn claude_code_log_events() {
    let spans = logs(&fixture("claude_code_logs.json"));
    assert_eq!(spans.len(), 10);
    let trace = &spans[0].trace_id;
    for s in &spans {
        assert_eq!(s.source, Source::ClaudeCode);
        assert!(s.ids_synthesized);
        assert_eq!(&s.trace_id, trace, "one prompt, one trace");
        assert_eq!(
            s.session_id.as_deref(),
            Some("00893aaf-19fa-41d2-8238-13269b9b3ca0")
        );
        assert_eq!(s.user_id.as_deref(), Some("acct-1"));
        assert_eq!(
            s.correlation.prompt_id.as_deref(),
            Some("550e8400-e29b-41d4-a716-446655440000")
        );
    }

    let requests = by_event(&spans, "claude_code.api_request");
    assert_eq!(requests.len(), 2);
    let main = requests[0];
    assert_eq!(main.kind, ObservationKind::Llm);
    assert_eq!(main.provider.as_deref(), Some("anthropic"));
    // Claude Code input excludes cache: 12 + 18000 + 2200.
    assert_eq!(
        tokens(main),
        (Some(20212), Some(480), Some(18000), Some(2200))
    );
    let u = main.usage.as_ref().unwrap();
    assert_eq!(u.input_convention, CacheConvention::Separate);
    assert_eq!(u.cache_write_long_tokens, Some(1000));
    let cost = main.cost.as_ref().unwrap();
    close(cost.total_usd, 0.0123);
    assert_eq!(cost.source, CostSource::Reported("cost_usd".into()));
    assert_eq!(main.correlation.request_id.as_deref(), Some("req_011CXYZ"));
    assert_eq!(main.end_unix_nano - main.start_unix_nano, 2_310_000_000);
    assert_eq!(main.usage_role, UsageRole::Billable);

    // Sub-agent request: lenient string numbers, agent ids, computed cost.
    let sub = requests[1];
    assert_eq!(tokens(sub), (Some(300), Some(60), Some(0), Some(0)));
    let agent = sub.agent.as_ref().unwrap();
    assert_eq!(
        (agent.id.as_deref(), agent.parent_id.as_deref()),
        (Some("agent_7"), Some("main"))
    );
    let cost = sub.cost.as_ref().unwrap();
    assert_eq!(cost.source, CostSource::Computed("claude-haiku-4-5".into()));
    close(cost.total_usd, (300.0 * 1.0 + 60.0 * 5.0) / 1e6);

    let body = by_event(&spans, "claude_code.api_request_body")[0];
    assert_eq!(body.kind, ObservationKind::Event);
    assert_eq!(body.system, vec![Part::Text("You are Claude Code.".into())]);
    assert_eq!(text(&body.input[0]), "fix the failing test");
    assert_eq!(body.tool_definitions[0].name, "Bash");
    assert_eq!(
        body.request_model.as_deref(),
        Some("claude-sonnet-4-5-20250929")
    );

    let resp = by_event(&spans, "claude_code.api_response_body")[0];
    assert_eq!(resp.usage_role, UsageRole::Duplicate);
    assert!(resp.usage.is_none(), "usage counted once, on api_request");
    assert!(matches!(&resp.output[0].parts[0], Part::Reasoning(t) if t == "Run the tests first."));
    let (id, name, args) = first_tool_call(&resp.output);
    assert_eq!(
        (id.as_deref(), name.as_str()),
        (Some("toolu_01ABC"), "Bash")
    );
    assert_eq!(args, json!({"command": "npm test"}));

    let prompt = by_event(&spans, "claude_code.user_prompt")[0];
    assert_eq!(prompt.input[0].role, Role::User);
    assert_eq!(text(&prompt.input[0]), "fix the failing test");
    let answer = by_event(&spans, "claude_code.assistant_response")[0];
    assert_eq!(text(&answer.output[0]), "Fixed the off-by-one in parse().");

    let tool = by_event(&spans, "claude_code.tool_result")[0];
    assert_eq!(tool.kind, ObservationKind::Tool);
    let call = tool.tool.as_ref().unwrap();
    assert_eq!(call.name.as_deref(), Some("Bash"));
    assert_eq!(call.id.as_deref(), Some("toolu_01ABC"));
    assert_eq!(call.arguments, Some(json!({"command": "npm test"})));
    assert_eq!(call.success, Some(false));
    assert_eq!(tool.status.code, StatusCode::Error);
    assert_eq!(tool.status.message.as_deref(), Some("exit code 1"));

    let done = by_event(&spans, "claude_code.subagent_completed")[0];
    assert_eq!(done.kind, ObservationKind::Agent);
    assert_eq!(
        done.agent.as_ref().unwrap().name.as_deref(),
        Some("Explore")
    );
    assert!(done.usage.is_none());

    let err = by_event(&spans, "claude_code.api_error")[0];
    assert_eq!(err.kind, ObservationKind::Llm);
    assert_eq!(err.status.code, StatusCode::Error);
    assert_eq!(err.error_type.as_deref(), Some("529"));

    assert_eq!(
        by_event(&spans, "claude_code.tool_decision")[0].kind,
        ObservationKind::Event
    );
    assert_eq!(billable_input(&spans), 20212 + 300);
}

#[test]
fn claude_code_metrics() {
    let out = Normaliser::new()
        .normalise_metrics(otlp_json::parse_metrics(&fixture("claude_code_metrics.json")).unwrap());
    assert_eq!(out.skipped, vec!["claude_code.code_edit_tool.decision"]);
    assert_eq!(out.points.len(), 8);
    let kinds: Vec<&PointKind> = out.points.iter().map(|p| &p.kind).collect();
    assert_eq!(
        &kinds[..4],
        &[
            &PointKind::Tokens(TokenType::Input),
            &PointKind::Tokens(TokenType::Output),
            &PointKind::Tokens(TokenType::CacheRead),
            &PointKind::Tokens(TokenType::CacheWrite)
        ]
    );
    let input = &out.points[0];
    assert_eq!(input.source, Source::ClaudeCode);
    assert_eq!(input.temporality, Temporality::Delta);
    assert_eq!(input.input_includes_cache, Some(false));
    assert_eq!(input.model.as_deref(), Some("claude-sonnet-4-5"));
    assert_eq!(
        input.session_id.as_deref(),
        Some("00893aaf-19fa-41d2-8238-13269b9b3ca0")
    );
    assert_eq!(input.user_id.as_deref(), Some("acct-1"));
    let cost = out
        .points
        .iter()
        .find(|p| p.kind == PointKind::CostUsd)
        .unwrap();
    close(cost.value, 0.0123);
    assert_eq!(cost.temporality, Temporality::Delta);
    assert!(
        out.points
            .iter()
            .any(|p| p.kind == PointKind::Sessions && (p.value - 1.0).abs() < 1e-9)
    );
    assert!(
        out.points
            .iter()
            .any(|p| p.kind == PointKind::LinesOfCode && (p.value - 42.0).abs() < 1e-9)
    );
    assert!(
        out.points
            .iter()
            .any(|p| p.kind == PointKind::ActiveSeconds)
    );
}

#[test]
fn claude_code_beta_traces_with_sub_agent() {
    let body = wrap_spans(
        "claude-code",
        "com.anthropic.claude_code.tracing",
        r#"{"traceId":"aaaa0000aaaa0000aaaa0000aaaa0000","spanId":"a000000000000001","name":"claude_code.interaction","kind":1,
        "attributes":[{"key":"session.id","value":{"stringValue":"s-1"}}]},
        {"traceId":"aaaa0000aaaa0000aaaa0000aaaa0000","spanId":"a000000000000002","parentSpanId":"a000000000000001","name":"claude_code.llm_request","kind":3,
        "attributes":[{"key":"gen_ai.system","value":{"stringValue":"anthropic"}},
         {"key":"gen_ai.request.model","value":{"stringValue":"claude-opus-4-8"}},
         {"key":"input_tokens","value":{"intValue":"5"}},{"key":"output_tokens","value":{"intValue":"100"}},
         {"key":"cache_read_tokens","value":{"intValue":"10000"}},{"key":"cache_creation_tokens","value":{"intValue":"500"}},
         {"key":"ttft_ms","value":{"intValue":"640"}},{"key":"stop_reason","value":{"stringValue":"tool_use"}}]},
        {"traceId":"aaaa0000aaaa0000aaaa0000aaaa0000","spanId":"a000000000000003","parentSpanId":"a000000000000001","name":"claude_code.tool","kind":1,
        "attributes":[{"key":"tool_name","value":{"stringValue":"Agent"}},{"key":"tool_use_id","value":{"stringValue":"toolu_9"}},
         {"key":"subagent_type","value":{"stringValue":"Explore"}}]},
        {"traceId":"aaaa0000aaaa0000aaaa0000aaaa0000","spanId":"a000000000000004","parentSpanId":"a000000000000003","name":"claude_code.llm_request","kind":3,
        "attributes":[{"key":"gen_ai.request.model","value":{"stringValue":"claude-haiku-4-5"}},
         {"key":"input_tokens","value":{"intValue":"40"}},{"key":"output_tokens","value":{"intValue":"10"}},
         {"key":"agent_id","value":{"stringValue":"agent_7"}},{"key":"parent_agent_id","value":{"stringValue":"main"}}]}"#,
    );
    let spans = traces(&body);
    let root = by_name(&spans, "claude_code.interaction");
    assert_eq!(root.kind, ObservationKind::Agent);
    let main = spans
        .iter()
        .find(|s| s.span_id == "a000000000000002")
        .unwrap();
    assert_eq!(main.kind, ObservationKind::Llm);
    assert_eq!(
        tokens(main),
        (Some(10505), Some(100), Some(10000), Some(500))
    );
    close(main.time_to_first_token_ms.unwrap(), 640.0);
    assert_eq!(main.finish_reasons, vec!["tool_use"]);
    let tool = by_name(&spans, "claude_code.tool");
    assert_eq!(tool.kind, ObservationKind::Tool);
    assert_eq!(
        tool.agent.as_ref().unwrap().name.as_deref(),
        Some("Explore")
    );
    let sub = spans
        .iter()
        .find(|s| s.span_id == "a000000000000004")
        .unwrap();
    assert_eq!(
        sub.agent.as_ref().unwrap().parent_id.as_deref(),
        Some("main")
    );
    assert_eq!(sub.session_id.as_deref(), Some("s-1"));
    assert_eq!(billable_input(&spans), 10505 + 40);
}

#[test]
fn same_request_seen_twice_is_counted_once() {
    // A model call recorded by two instrumentations under one trace.
    let body = wrap_spans(
        "app",
        "x",
        r#"{"traceId":"bbbb0000bbbb0000bbbb0000bbbb0000","spanId":"b000000000000001","name":"chat gpt-4o",
        "attributes":[{"key":"gen_ai.operation.name","value":{"stringValue":"chat"}},
        {"key":"gen_ai.request.model","value":{"stringValue":"gpt-4o"}},
        {"key":"gen_ai.response.id","value":{"stringValue":"chatcmpl-1"}},
        {"key":"gen_ai.usage.input_tokens","value":{"intValue":"100"}},{"key":"gen_ai.usage.output_tokens","value":{"intValue":"5"}}]},
        {"traceId":"bbbb0000bbbb0000bbbb0000bbbb0000","spanId":"b000000000000002","name":"ChatCompletion",
        "attributes":[{"key":"openinference.span.kind","value":{"stringValue":"LLM"}},
        {"key":"llm.model_name","value":{"stringValue":"gpt-4o"}},
        {"key":"gen_ai.response.id","value":{"stringValue":"chatcmpl-1"}},
        {"key":"llm.token_count.prompt","value":{"intValue":"100"}},{"key":"llm.token_count.completion","value":{"intValue":"5"}},
        {"key":"llm.cost.total","value":{"doubleValue":0.0003}}]}"#,
    );
    let spans = traces(&body);
    assert_eq!(billable_input(&spans), 100);
    let kept = spans
        .iter()
        .find(|s| s.usage_role == UsageRole::Billable)
        .unwrap();
    assert_eq!(
        kept.name, "ChatCompletion",
        "the record with a reported cost wins"
    );
}

#[test]
fn codex_cli_log_events() {
    let records = r#"
    {"timeUnixNano":"1764849600000000000","attributes":[{"key":"event.name","value":{"stringValue":"codex.user_prompt"}},
     {"key":"conversation.id","value":{"stringValue":"5973b6c0"}},{"key":"model","value":{"stringValue":"gpt-5.5"}},
     {"key":"prompt_length","value":{"intValue":"20"}},{"key":"prompt","value":{"stringValue":"fix the failing test"}}]},
    {"timeUnixNano":"1764849601000000000","attributes":[{"key":"event.name","value":{"stringValue":"codex.sse_event"}},
     {"key":"conversation.id","value":{"stringValue":"5973b6c0"}},{"key":"model","value":{"stringValue":"gpt-5.5"}},
     {"key":"event.kind","value":{"stringValue":"response.output_text.delta"}},{"key":"duration_ms","value":{"intValue":"3"}}]},
    {"timeUnixNano":"1764849602000000000","attributes":[{"key":"event.name","value":{"stringValue":"codex.sse_event"}},
     {"key":"conversation.id","value":{"stringValue":"5973b6c0"}},{"key":"model","value":{"stringValue":"gpt-5.5"}},
     {"key":"event.kind","value":{"stringValue":"response.completed"}},{"key":"duration_ms","value":{"intValue":"2000"}},
     {"key":"input_token_count","value":{"intValue":"5000"}},{"key":"output_token_count","value":{"intValue":"200"}},
     {"key":"cached_token_count","value":{"intValue":"4000"}},{"key":"reasoning_token_count","value":{"intValue":"50"}},
     {"key":"tool_token_count","value":{"intValue":"0"}},{"key":"ttft_ms","value":{"intValue":"350"}}]},
    {"timeUnixNano":"1764849603000000000","attributes":[{"key":"event.name","value":{"stringValue":"codex.tool_result"}},
     {"key":"conversation.id","value":{"stringValue":"5973b6c0"}},{"key":"tool_name","value":{"stringValue":"shell"}},
     {"key":"call_id","value":{"stringValue":"call_77"}},{"key":"success","value":{"stringValue":"true"}},
     {"key":"arguments","value":{"stringValue":"{\"command\":[\"npm\",\"test\"]}"}},{"key":"output","value":{"stringValue":"All tests passed"}}]},
    {"timeUnixNano":"1764849604000000000","attributes":[{"key":"event.name","value":{"stringValue":"codex.turn_cost"}},
     {"key":"conversation.id","value":{"stringValue":"5973b6c0"}},{"key":"turn.id","value":{"stringValue":"12"}},
     {"key":"usage.estimated_usd","value":{"doubleValue":0.013}}]}"#;
    let spans = logs(&wrap_logs("codex_cli_rs", "codex_otel", records));
    assert!(spans.iter().all(|s| s.source == Source::CodexCli));
    assert!(
        spans
            .iter()
            .all(|s| s.session_id.as_deref() == Some("5973b6c0"))
    );
    let sse = by_event(&spans, "codex.sse_event");
    assert_eq!(sse.len(), 2);
    assert_eq!(sse[0].kind, ObservationKind::Event);
    assert!(sse[0].usage.is_none());
    let done = sse[1];
    assert_eq!(done.kind, ObservationKind::Llm);
    assert_eq!(tokens(done), (Some(5000), Some(200), Some(4000), None));
    assert_eq!(done.usage.as_ref().unwrap().reasoning_tokens, Some(50));
    close(done.time_to_first_token_ms.unwrap(), 350.0);
    // gpt-5.5: 5 in, 0.5 cached, 30 out.
    close(
        done.cost.as_ref().unwrap().total_usd,
        (1000.0 * 5.0 + 4000.0 * 0.5 + 200.0 * 30.0) / 1e6,
    );

    let tool = by_event(&spans, "codex.tool_result")[0];
    let call = tool.tool.as_ref().unwrap();
    assert_eq!(call.id.as_deref(), Some("call_77"));
    assert_eq!(call.arguments, Some(json!({"command": ["npm", "test"]})));
    assert_eq!(call.result, Some(json!("All tests passed")));
    assert_eq!(call.success, Some(true));

    let turn = by_event(&spans, "codex.turn_cost")[0];
    assert_eq!(turn.kind, ObservationKind::Event);
    assert_eq!(turn.usage_role, UsageRole::Aggregate);
    close(turn.cost.as_ref().unwrap().total_usd, 0.013);
    assert_eq!(turn.correlation.turn_id.as_deref(), Some("12"));

    let prompt = by_event(&spans, "codex.user_prompt")[0];
    assert_eq!(text(&prompt.input[0]), "fix the failing test");
    assert_eq!(billable_input(&spans), 5000);
}

#[test]
fn gemini_cli_logs_count_api_response_once() {
    let records = r#"
    {"timeUnixNano":"1764849600000000000","body":{"stringValue":"API response from gemini-3-flash-preview."},
     "attributes":[{"key":"event.name","value":{"stringValue":"gemini_cli.api_response"}},
     {"key":"session.id","value":{"stringValue":"7f0c"}},{"key":"prompt_id","value":{"stringValue":"p-1"}},
     {"key":"model","value":{"stringValue":"gemini-3-flash-preview"}},{"key":"duration_ms","value":{"intValue":"900"}},
     {"key":"input_token_count","value":{"intValue":"1000"}},{"key":"output_token_count","value":{"intValue":"100"}},
     {"key":"cached_content_token_count","value":{"intValue":"600"}},{"key":"thoughts_token_count","value":{"intValue":"50"}},
     {"key":"tool_token_count","value":{"intValue":"0"}},{"key":"total_token_count","value":{"intValue":"1150"}},
     {"key":"response_text","value":{"stringValue":"Hello"}}]},
    {"timeUnixNano":"1764849600000000000","body":{"stringValue":"GenAI operation details from gemini-3-flash-preview."},
     "attributes":[{"key":"event.name","value":{"stringValue":"gen_ai.client.inference.operation.details"}},
     {"key":"session.id","value":{"stringValue":"7f0c"}},{"key":"prompt_id","value":{"stringValue":"p-1"}},
     {"key":"gen_ai.request.model","value":{"stringValue":"gemini-3-flash-preview"}},
     {"key":"gen_ai.provider.name","value":{"stringValue":"gcp.gemini"}},
     {"key":"gen_ai.input.messages","value":{"stringValue":"[{\"role\":\"user\",\"parts\":[{\"type\":\"text\",\"content\":\"Hi\"}]}]"}},
     {"key":"gen_ai.output.messages","value":{"stringValue":"[{\"role\":\"assistant\",\"parts\":[{\"type\":\"text\",\"content\":\"Hello\"}]}]"}},
     {"key":"gen_ai.usage.input_tokens","value":{"intValue":"1000"}},{"key":"gen_ai.usage.output_tokens","value":{"intValue":"100"}}]},
    {"timeUnixNano":"1764849601000000000","attributes":[{"key":"event.name","value":{"stringValue":"gemini_cli.tool_call"}},
     {"key":"session.id","value":{"stringValue":"7f0c"}},{"key":"prompt_id","value":{"stringValue":"p-1"}},
     {"key":"function_name","value":{"stringValue":"run_shell_command"}},{"key":"function_args","value":{"stringValue":"{\"command\":\"npm test\"}"}},
     {"key":"success","value":{"boolValue":true}},{"key":"duration_ms","value":{"intValue":"5000"}}]},
    {"timeUnixNano":"1764849602000000000","attributes":[{"key":"event.name","value":{"stringValue":"gemini_cli.agent.finish"}},
     {"key":"session.id","value":{"stringValue":"7f0c"}},{"key":"agent_id","value":{"stringValue":"sub-1"}},
     {"key":"agent_name","value":{"stringValue":"codebase_investigator"}},{"key":"turn_count","value":{"intValue":"3"}}]}"#;
    let spans = logs(&wrap_logs("gemini-cli", "gemini-cli", records));
    assert!(spans.iter().all(|s| s.source == Source::GeminiCli));
    let resp = by_event(&spans, "gemini_cli.api_response")[0];
    assert_eq!(resp.kind, ObservationKind::Llm);
    assert_eq!(resp.usage_role, UsageRole::Billable);
    // Thoughts are reported beside the output count: 100 + 50.
    assert_eq!(tokens(resp), (Some(1000), Some(150), Some(600), None));
    assert_eq!(resp.provider.as_deref(), Some("gcp.gemini"));
    assert_eq!(text(&resp.output[0]), "Hello");
    close(
        resp.cost.as_ref().unwrap().total_usd,
        (400.0 * 0.5 + 600.0 * 0.05 + 150.0 * 3.0) / 1e6,
    );

    let details = by_event(&spans, "gen_ai.client.inference.operation.details")[0];
    assert_eq!(details.usage_role, UsageRole::Duplicate);
    assert_eq!(text(&details.input[0]), "Hi");
    assert_eq!(billable_input(&spans), 1000);

    let tool = by_event(&spans, "gemini_cli.tool_call")[0];
    assert_eq!(
        tool.tool.as_ref().unwrap().name.as_deref(),
        Some("run_shell_command")
    );
    assert_eq!(
        tool.tool.as_ref().unwrap().arguments,
        Some(json!({"command": "npm test"}))
    );
    let agent = by_event(&spans, "gemini_cli.agent.finish")[0];
    assert_eq!(agent.kind, ObservationKind::Agent);
    assert_eq!(
        agent.agent.as_ref().unwrap().name.as_deref(),
        Some("codebase_investigator")
    );
}

#[test]
fn cursor_logs_and_metrics() {
    let records = r#"
    {"timeUnixNano":"1764849600000000000","body":{"stringValue":"api_request"},
     "attributes":[{"key":"cursor.event.id","value":{"stringValue":"ev-1"}},
     {"key":"cursor.conversation.id","value":{"stringValue":"c1d2"}},{"key":"cursor.request.id","value":{"stringValue":"r-1"}},
     {"key":"cursor.model.name","value":{"stringValue":"claude-opus-4-7"}},
     {"key":"cursor.api.request.input_tokens","value":{"intValue":"100"}},
     {"key":"cursor.api.request.output_tokens","value":{"intValue":"40"}},
     {"key":"cursor.api.request.cache_read_tokens","value":{"intValue":"5000"}},
     {"key":"cursor.api.request.cache_creation_tokens","value":{"intValue":"0"}}]},
    {"timeUnixNano":"1764849600000000000","body":{"stringValue":"Please fix the test"},
     "attributes":[{"key":"event.name","value":{"stringValue":"cursor.conversation.user_message"}},
     {"key":"cursor.event.id","value":{"stringValue":"ev-2"}},{"key":"cursor.conversation.id","value":{"stringValue":"c1d2"}}]}"#;
    let body = format!(
        r#"{{"resourceLogs":[{{"resource":{{"attributes":[{{"key":"service.name","value":{{"stringValue":"cursor"}}}},
        {{"key":"cursor.user.email","value":{{"stringValue":"dev@example.com"}}}}]}},
        "scopeLogs":[{{"scope":{{"name":"cursor.telemetry","version":"0.1.0"}},"logRecords":[{records}]}}]}}]}}"#
    );
    let spans = logs(&body);
    let call = by_event(&spans, "cursor.api_request")[0];
    assert_eq!(call.source, Source::Cursor);
    assert_eq!(call.kind, ObservationKind::Llm);
    assert_eq!(call.session_id.as_deref(), Some("c1d2"));
    assert_eq!(call.user_id.as_deref(), Some("dev@example.com"));
    // Undocumented convention: cache read above input means input excludes it.
    assert_eq!(tokens(call), (Some(5100), Some(40), Some(5000), Some(0)));
    assert_eq!(
        call.usage.as_ref().unwrap().input_convention,
        CacheConvention::Separate
    );
    let msg = by_event(&spans, "cursor.conversation.user_message")[0];
    assert_eq!(text(&msg.input[0]), "Please fix the test");

    let metrics = r#"{"resourceMetrics":[{"resource":{"attributes":[{"key":"service.name","value":{"stringValue":"cursor"}}]},
    "scopeMetrics":[{"scope":{"name":"cursor.telemetry"},"metrics":[
     {"name":"cursor.token.usage","sum":{"aggregationTemporality":1,"dataPoints":[
       {"timeUnixNano":"1764849600000000000","asInt":"5000","attributes":[{"key":"cursor.token.type","value":{"stringValue":"cache_read"}},{"key":"cursor.model.name","value":{"stringValue":"claude-opus-4-7"}}]}]}},
     {"name":"cursor.cost.usage","sum":{"aggregationTemporality":1,"dataPoints":[{"timeUnixNano":"1764849600000000000","asDouble":0.01}]}},
     {"name":"cursor.tool.calls","sum":{"aggregationTemporality":1,"dataPoints":[{"timeUnixNano":"1764849600000000000","asInt":"2"}]}}]}]}]}"#;
    let out = Normaliser::new().normalise_metrics(otlp_json::parse_metrics(metrics).unwrap());
    assert_eq!(out.points.len(), 3);
    assert_eq!(out.points[0].kind, PointKind::Tokens(TokenType::CacheRead));
    assert_eq!(out.points[0].model.as_deref(), Some("claude-opus-4-7"));
    assert_eq!(out.points[1].kind, PointKind::CostUsd);
    assert_eq!(out.points[2].kind, PointKind::ToolCalls);
}

#[test]
fn copilot_vs_code_and_cli_cache_keys() {
    let vscode = wrap_spans(
        "copilot-chat",
        "copilot-chat",
        r#"{"traceId":"cccc0000cccc0000cccc0000cccc0000","spanId":"c000000000000001","name":"chat gpt-5","kind":3,"attributes":[
 {"key":"gen_ai.operation.name","value":{"stringValue":"chat"}},
 {"key":"gen_ai.conversation.id","value":{"stringValue":"sess-123"}},
 {"key":"gen_ai.request.model","value":{"stringValue":"gpt-5"}},
 {"key":"gen_ai.usage.input_tokens","value":{"intValue":"5400"}},
 {"key":"gen_ai.usage.output_tokens","value":{"intValue":"320"}},
 {"key":"gen_ai.usage.cache_read.input_tokens","value":{"intValue":"4096"}},
 {"key":"gen_ai.usage.cache_creation.input_tokens","value":{"intValue":"100"}},
 {"key":"github.copilot.nano_aiu","value":{"intValue":"1200000"}}]}"#,
    );
    let cli = wrap_spans(
        "github-copilot",
        "github.copilot",
        r#"{"traceId":"dddd0000dddd0000dddd0000dddd0000","spanId":"d000000000000001","name":"invoke_agent","kind":1,"attributes":[
 {"key":"gen_ai.operation.name","value":{"stringValue":"invoke_agent"}},
 {"key":"gen_ai.conversation.id","value":{"stringValue":"sess-123"}},
 {"key":"enduser.pseudo.id","value":{"stringValue":"pseudo-1"}},
 {"key":"gen_ai.usage.input_tokens","value":{"intValue":"5400"}},
 {"key":"gen_ai.usage.output_tokens","value":{"intValue":"320"}},
 {"key":"gen_ai.usage.cache_read.input_tokens","value":{"intValue":"4096"}},
 {"key":"gen_ai.usage.cache_write.input_tokens","value":{"intValue":"100"}},
 {"key":"github.copilot.cost","value":{"doubleValue":1.0}},
 {"key":"github.copilot.nano_aiu","value":{"intValue":"1200000"}}]},
 {"traceId":"dddd0000dddd0000dddd0000dddd0000","spanId":"d000000000000002","parentSpanId":"d000000000000001","name":"chat gpt-5","kind":3,"attributes":[
 {"key":"gen_ai.operation.name","value":{"stringValue":"chat"}},
 {"key":"gen_ai.request.model","value":{"stringValue":"gpt-5"}},
 {"key":"gen_ai.usage.input_tokens","value":{"intValue":"5400"}},
 {"key":"gen_ai.usage.output_tokens","value":{"intValue":"320"}},
 {"key":"gen_ai.usage.cache_read.input_tokens","value":{"intValue":"4096"}},
 {"key":"gen_ai.usage.cache_write.input_tokens","value":{"intValue":"100"}}]}"#,
    );
    let a = traces(&vscode);
    let b = traces(&cli);
    assert_eq!(a[0].source, Source::Copilot);
    assert_eq!(b[0].source, Source::Copilot);
    let vs = &a[0];
    let cl = by_name(&b, "chat gpt-5");
    assert_eq!(tokens(vs), tokens(cl));
    assert_eq!(tokens(vs), (Some(5400), Some(320), Some(4096), Some(100)));
    assert!(
        matches!(vs.cost.as_ref().unwrap().source, CostSource::Computed(_)),
        "nano AIU is not USD"
    );
    let root = by_name(&b, "invoke_agent");
    assert_eq!(root.usage_role, UsageRole::Aggregate);
    assert!(matches!(
        root.cost,
        None | Some(qulight_normalise::model::Cost {
            source: CostSource::Computed(_),
            ..
        })
    ));
    assert_eq!(root.user_id.as_deref(), Some("pseudo-1"));
    assert_eq!(billable_input(&b), 5400);
}

#[test]
fn cline_task_events() {
    let records = r#"
    {"timeUnixNano":"1764849600000000000","attributes":[{"key":"event","value":{"stringValue":"task.tokens"}},
     {"key":"task_id","value":{"stringValue":"task_1234567890"}},{"key":"tokens_in","value":{"intValue":"2500"}},
     {"key":"tokens_out","value":{"intValue":"850"}},{"key":"cached_tokens","value":{"intValue":"1200"}},
     {"key":"cost","value":{"doubleValue":0.0043}},{"key":"model","value":{"stringValue":"claude-sonnet-4"}},
     {"key":"provider","value":{"stringValue":"anthropic"}}]},
    {"timeUnixNano":"1764849600000000000","attributes":[{"key":"event","value":{"stringValue":"task.conversation_turn"}},
     {"key":"task_id","value":{"stringValue":"task_1234567890"}},{"key":"role","value":{"stringValue":"assistant"}},
     {"key":"tokens_in","value":{"intValue":"2500"}},{"key":"tokens_out","value":{"intValue":"850"}}]}"#;
    let body = format!(
        r#"{{"resourceLogs":[{{"resource":{{"attributes":[{{"key":"service_name","value":{{"stringValue":"cline"}}}}]}},
        "scopeLogs":[{{"scope":{{"name":"cline"}},"logRecords":[{records}]}}]}}]}}"#
    );
    let spans = logs(&body);
    let tok = by_event(&spans, "task.tokens")[0];
    assert_eq!(tok.source, Source::Cline);
    assert_eq!(tok.kind, ObservationKind::Llm);
    assert_eq!(tok.session_id.as_deref(), Some("task_1234567890"));
    assert_eq!(tok.provider.as_deref(), Some("anthropic"));
    // Anthropic-style: input excludes cache.
    assert_eq!(tokens(tok), (Some(3700), Some(850), Some(1200), None));
    close(tok.cost.as_ref().unwrap().total_usd, 0.0043);
    let turn = by_event(&spans, "task.conversation_turn")[0];
    assert_eq!(turn.usage_role, UsageRole::Duplicate);
    assert!(turn.usage.is_none());
    assert_eq!(billable_input(&spans), 3700);
}

#[test]
fn opencode_span_with_cost() {
    let body = wrap_spans(
        "opencode",
        "opencode",
        r#"{"traceId":"eeee0000eeee0000eeee0000eeee0000","spanId":"e000000000000001","name":"LLM.stream","kind":1,"attributes":[
 {"key":"gen_ai.provider.name","value":{"stringValue":"anthropic"}},
 {"key":"gen_ai.request.model","value":{"stringValue":"claude-sonnet-4-5"}},
 {"key":"gen_ai.agent.name","value":{"stringValue":"build"}},
 {"key":"gen_ai.response.finish_reasons","value":{"arrayValue":{"values":[{"stringValue":"stop"}]}}},
 {"key":"gen_ai.usage.input_tokens","value":{"intValue":"900"}},
 {"key":"gen_ai.usage.output_tokens","value":{"intValue":"80"}},
 {"key":"gen_ai.usage.cache_read.input_tokens","value":{"intValue":"700"}},
 {"key":"gen_ai.usage.cache_creation.input_tokens","value":{"intValue":"50"}},
 {"key":"opencode.usage.cost_usd","value":{"doubleValue":0.0021}},
 {"key":"opencode.llm.first_output_ms","value":{"doubleValue":420}}]}"#,
    );
    let s = &traces(&body)[0];
    assert_eq!(s.source, Source::OpenCode);
    assert_eq!(s.kind, ObservationKind::Llm);
    assert_eq!(tokens(s), (Some(900), Some(80), Some(700), Some(50)));
    close(s.cost.as_ref().unwrap().total_usd, 0.0021);
    close(s.time_to_first_token_ms.unwrap(), 420.0);
    assert_eq!(s.agent.as_ref().unwrap().name.as_deref(), Some("build"));
}
