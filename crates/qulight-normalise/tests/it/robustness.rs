//! Malformed input, odd trees and the usage-role rules.

use crate::common;

use common::{billable_input, by_name, logs, tokens, traces, wrap_logs, wrap_spans};
use qulight_normalise::model::{ObservationKind, Part, PointKind, Source, TokenType, UsageRole};
use qulight_normalise::{Error, Normaliser, PriceTable, otlp_json};

#[test]
fn rejects_non_json_and_wrong_roots() {
    assert!(matches!(
        otlp_json::parse_traces("not json"),
        Err(Error::Json(_))
    ));
    assert!(otlp_json::parse_traces("[1,2]").is_err());
    assert!(otlp_json::parse_logs("\"x\"").is_err());
    // Empty but valid batches are fine.
    assert_eq!(traces(r#"{"resourceSpans":[]}"#).len(), 0);
    assert_eq!(logs("{}").len(), 0);
}

#[test]
fn bad_values_do_not_break_the_span() {
    let big = "x".repeat(200_000);
    let spans = format!(
        r#"{{"traceId":"0af7651916cd43dd8448eb211c80319c","spanId":"b7ad6b7169203331","name":"chat gpt-4o",
        "attributes":[{{"key":"gen_ai.operation.name","value":{{"stringValue":"chat"}}}},
        {{"key":"gen_ai.request.model","value":{{"intValue":"5"}}}},
        {{"key":"gen_ai.usage.input_tokens","value":{{"stringValue":"12"}}}},
        {{"key":"gen_ai.usage.output_tokens","value":{{"doubleValue":3.0}}}},
        {{"key":"gen_ai.usage.cache_read.input_tokens","value":{{"stringValue":"lots"}}}},
        {{"key":"gen_ai.input.messages","value":{{"stringValue":"[{{\"role\":\"user\",\"parts\":[{{\"type\":\"text\""}}}},
        {{"key":"gen_ai.output.messages","value":{{"stringValue":"{big}"}}}},
        {{"key":"gen_ai.tool.call.arguments","value":{{"stringValue":"{{not json"}}}},
        {{"key":"llm.input_messages.99999999.message.role","value":{{"stringValue":"user"}}}},
        {{"key":"","value":{{}}}}]}}"#
    );
    let s = &traces(&wrap_spans("app", "x", &spans))[0];
    assert_eq!(s.kind, ObservationKind::Llm);
    assert_eq!(s.request_model.as_deref(), Some("5"));
    assert_eq!(tokens(s), (Some(12), Some(3), None, None));
    // Broken JSON text is kept as text, never dropped.
    assert_eq!(s.input.len(), 1);
    assert!(s.input[0].text_content().starts_with("[{\"role\""));
    assert_eq!(s.output[0].text_content().len(), 200_000);
}

#[test]
fn deep_nesting_is_bounded() {
    let mut deep = String::new();
    for _ in 0..5000 {
        deep.push_str("{\"content\":");
    }
    deep.push_str("\"x\"");
    for _ in 0..5000 {
        deep.push('}');
    }
    let escaped = deep.replace('"', "\\\"");
    let spans = format!(
        r#"{{"traceId":"0af7651916cd43dd8448eb211c80319c","spanId":"b7ad6b7169203331","name":"chat",
        "attributes":[{{"key":"gen_ai.input.messages","value":{{"stringValue":"{escaped}"}}}}]}}"#
    );
    // Must return, not overflow the stack.
    let out = traces(&wrap_spans("app", "x", &spans));
    assert_eq!(out.len(), 1);
}

#[test]
fn missing_ids_and_unknown_spans() {
    let spans = wrap_spans(
        "app",
        "x",
        r#"{"name":"mystery","attributes":[{"key":"foo","value":{"stringValue":"bar"}}]},
        {"traceId":"","spanId":"","name":"other"}"#,
    );
    let out = traces(&spans);
    assert_eq!(out.len(), 2);
    for s in &out {
        assert_eq!(s.kind, ObservationKind::Span);
        assert_eq!(s.source, Source::Unknown);
        assert!(s.usage.is_none());
    }
    assert_eq!(
        out[0].attributes.first_text(&["foo"]).as_deref(),
        Some("bar")
    );
}

#[test]
fn made_up_ids_follow_the_place_in_the_request_as_sent() {
    // The id of a span without ids depends on its place among the spans as sent, not on
    // which spans the normaliser keeps: a Logfire placeholder before it (dropped) counts.
    let noid = r#"{"name":"step","startTimeUnixNano":"1000"}"#;
    let pending = r#"{"traceId":"0af7651916cd43dd8448eb211c80319c","spanId":"b7ad6b7169203331","name":"p","attributes":[{"key":"logfire.span_type","value":{"stringValue":"pending_span"}}]}"#;
    let kept =
        r#"{"traceId":"0af7651916cd43dd8448eb211c80319c","spanId":"b7ad6b7169203331","name":"p"}"#;
    let a = traces(&wrap_spans("app", "x", &format!("{pending},{noid}")));
    let b = traces(&wrap_spans("app", "x", &format!("{kept},{noid}")));
    let id = |v: &[qulight_normalise::model::Span]| {
        let s = v.iter().find(|s| s.name == "step").unwrap();
        assert!(s.ids_synthesized);
        (s.trace_id.clone(), s.span_id.clone())
    };
    assert_eq!(a.len(), 1);
    assert_eq!(id(&a), id(&b));
}

#[test]
fn parent_cycle_terminates() {
    let spans = wrap_spans(
        "app",
        "x",
        r#"{"traceId":"0af7651916cd43dd8448eb211c80319c","spanId":"aaaaaaaaaaaaaaaa","parentSpanId":"bbbbbbbbbbbbbbbb","name":"chat gpt-4o",
        "attributes":[{"key":"gen_ai.operation.name","value":{"stringValue":"chat"}},{"key":"gen_ai.usage.input_tokens","value":{"intValue":"1"}}]},
        {"traceId":"0af7651916cd43dd8448eb211c80319c","spanId":"bbbbbbbbbbbbbbbb","parentSpanId":"aaaaaaaaaaaaaaaa","name":"chat gpt-4o",
        "attributes":[{"key":"gen_ai.operation.name","value":{"stringValue":"chat"}},{"key":"gen_ai.usage.input_tokens","value":{"intValue":"1"}}]}"#,
    );
    let out = traces(&spans);
    assert_eq!(out.len(), 2);
    assert!(billable_input(&out) >= 1, "at least one call counted");
}

#[test]
fn nested_llm_spans_count_the_innermost() {
    // LangChain-style LLM span wrapping the provider SDK span, both with usage.
    let spans = wrap_spans(
        "app",
        "x",
        r#"{"traceId":"0af7651916cd43dd8448eb211c80319c","spanId":"aaaaaaaaaaaaaaaa","name":"ChatOpenAI",
        "attributes":[{"key":"openinference.span.kind","value":{"stringValue":"LLM"}},
        {"key":"llm.model_name","value":{"stringValue":"gpt-4o"}},
        {"key":"llm.token_count.prompt","value":{"intValue":"100"}},{"key":"llm.token_count.completion","value":{"intValue":"10"}}]},
        {"traceId":"0af7651916cd43dd8448eb211c80319c","spanId":"bbbbbbbbbbbbbbbb","parentSpanId":"aaaaaaaaaaaaaaaa","name":"openai.chat",
        "attributes":[{"key":"gen_ai.operation.name","value":{"stringValue":"chat"}},
        {"key":"gen_ai.request.model","value":{"stringValue":"gpt-4o"}},
        {"key":"gen_ai.usage.input_tokens","value":{"intValue":"100"}},{"key":"gen_ai.usage.output_tokens","value":{"intValue":"10"}}]}"#,
    );
    let out = traces(&spans);
    assert_eq!(by_name(&out, "ChatOpenAI").usage_role, UsageRole::Aggregate);
    assert_eq!(by_name(&out, "openai.chat").usage_role, UsageRole::Billable);
    assert_eq!(billable_input(&out), 100);
}

#[test]
fn nested_agents_without_llm_spans_count_the_innermost() {
    let spans = wrap_spans(
        "app",
        "x",
        r#"{"traceId":"0af7651916cd43dd8448eb211c80319c","spanId":"aaaaaaaaaaaaaaaa","name":"invoke_agent outer",
        "attributes":[{"key":"gen_ai.operation.name","value":{"stringValue":"invoke_agent"}},
        {"key":"gen_ai.usage.input_tokens","value":{"intValue":"300"}}]},
        {"traceId":"0af7651916cd43dd8448eb211c80319c","spanId":"bbbbbbbbbbbbbbbb","parentSpanId":"aaaaaaaaaaaaaaaa","name":"invoke_agent inner",
        "attributes":[{"key":"gen_ai.operation.name","value":{"stringValue":"invoke_agent"}},
        {"key":"gen_ai.usage.input_tokens","value":{"intValue":"300"}}]}"#,
    );
    let out = traces(&spans);
    assert_eq!(
        by_name(&out, "invoke_agent outer").usage_role,
        UsageRole::Aggregate
    );
    assert_eq!(
        by_name(&out, "invoke_agent inner").usage_role,
        UsageRole::Billable
    );
    assert_eq!(billable_input(&out), 300);
}

#[test]
fn late_child_flips_roles_on_rerun() {
    let n = Normaliser::new();
    let parent = wrap_spans(
        "app",
        "x",
        r#"{"traceId":"0af7651916cd43dd8448eb211c80319c","spanId":"aaaaaaaaaaaaaaaa","name":"invoke_agent a",
        "attributes":[{"key":"gen_ai.operation.name","value":{"stringValue":"invoke_agent"}},{"key":"gen_ai.usage.input_tokens","value":{"intValue":"50"}}]}"#,
    );
    let child = wrap_spans(
        "app",
        "x",
        r#"{"traceId":"0af7651916cd43dd8448eb211c80319c","spanId":"bbbbbbbbbbbbbbbb","parentSpanId":"aaaaaaaaaaaaaaaa","name":"chat m",
        "attributes":[{"key":"gen_ai.operation.name","value":{"stringValue":"chat"}},{"key":"gen_ai.usage.input_tokens","value":{"intValue":"50"}}]}"#,
    );
    let mut all = n.normalise_traces(otlp_json::parse_traces(&parent).unwrap());
    assert_eq!(all[0].usage_role, UsageRole::Billable);
    all.extend(n.normalise_traces(otlp_json::parse_traces(&child).unwrap()));
    qulight_normalise::resolve_trace(&mut all);
    assert_eq!(billable_input(&all), 50);
    assert_eq!(
        by_name(&all, "invoke_agent a").usage_role,
        UsageRole::Aggregate
    );
}

#[test]
fn log_without_session_or_time() {
    let out = logs(&wrap_logs(
        "app",
        "x",
        r#"{"body":{"stringValue":"hello world"}}"#,
    ));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].kind, ObservationKind::Event);
    assert_eq!(out[0].trace_id.len(), 32);
    assert_eq!(out[0].span_id.len(), 16);
    assert!(out[0].ids_synthesized);
}

#[test]
fn blob_and_uri_parts_are_kept() {
    let spans = wrap_spans(
        "app",
        "x",
        r#"{"traceId":"0af7651916cd43dd8448eb211c80319c","spanId":"b7ad6b7169203331","name":"chat gpt-4o",
        "attributes":[{"key":"gen_ai.operation.name","value":{"stringValue":"chat"}},
        {"key":"gen_ai.input.messages","value":{"stringValue":"[{\"role\":\"user\",\"parts\":[{\"type\":\"blob\",\"modality\":\"image\",\"mime_type\":\"image/png\",\"content\":\"iVBORw0KGgo=\"},{\"type\":\"uri\",\"modality\":\"image\",\"uri\":\"https://example.com/a.png\"},{\"type\":\"server_tool_call\",\"name\":\"web_search\"}]}]"}}]}"#,
    );
    let s = &traces(&spans)[0];
    let parts = &s.input[0].parts;
    assert!(matches!(&parts[0], Part::Blob { mime_type: Some(m), .. } if m == "image/png"));
    assert!(matches!(&parts[1], Part::Uri { uri, .. } if uri == "https://example.com/a.png"));
    assert!(matches!(&parts[2], Part::Other { kind, .. } if kind == "server_tool_call"));
}

#[test]
fn genai_metrics_histogram_and_counters() {
    let body = r#"{"resourceMetrics":[{"resource":{"attributes":[{"key":"service.name","value":{"stringValue":"app"}}]},
    "scopeMetrics":[{"scope":{"name":"x"},"metrics":[
     {"name":"gen_ai.client.token.usage","unit":"{token}","histogram":{"aggregationTemporality":2,"dataPoints":[
       {"startTimeUnixNano":"1","timeUnixNano":"2","count":"3","sum":1500,"attributes":[{"key":"gen_ai.token.type","value":{"stringValue":"input"}},{"key":"gen_ai.request.model","value":{"stringValue":"gpt-4o"}}]},
       {"startTimeUnixNano":"1","timeUnixNano":"2","count":"3","attributes":[{"key":"gen_ai.token.type","value":{"stringValue":"output"}}]}]}},
     {"name":"gen_ai.client.inference.usage.cache_write.input_tokens","sum":{"aggregationTemporality":2,"dataPoints":[{"timeUnixNano":"2","asInt":"7"}]}},
     {"name":"codex.turn.cost_microusd","sum":{"aggregationTemporality":1,"dataPoints":[{"timeUnixNano":"2","asInt":"13000"}]}},
     {"name":"gen_ai.client.operation.duration","histogram":{"dataPoints":[]}}]}]}]}"#;
    let out = Normaliser::new().normalise_metrics(otlp_json::parse_metrics(body).unwrap());
    assert_eq!(out.skipped, vec!["gen_ai.client.operation.duration"]);
    assert_eq!(
        out.points.len(),
        3,
        "histogram point without a sum is skipped"
    );
    assert_eq!(out.points[0].kind, PointKind::Tokens(TokenType::Input));
    assert_eq!(out.points[0].value, 1500.0);
    assert_eq!(out.points[0].input_includes_cache, Some(true));
    assert_eq!(out.points[0].model.as_deref(), Some("gpt-4o"));
    assert_eq!(out.points[1].kind, PointKind::Tokens(TokenType::CacheWrite));
    assert_eq!(out.points[2].kind, PointKind::CostUsd);
    assert!((out.points[2].value - 0.013).abs() < 1e-12);
}

#[test]
fn custom_price_table() {
    let table = PriceTable::from_json(
        r#"{"models":[{"id":"my-model","input":1,"output":2,"cache_read":0.5}]}"#,
    )
    .unwrap();
    let n = Normaliser::new().with_prices(table);
    let spans = wrap_spans(
        "app",
        "x",
        r#"{"traceId":"0af7651916cd43dd8448eb211c80319c","spanId":"b7ad6b7169203331","name":"chat my-model",
        "attributes":[{"key":"gen_ai.operation.name","value":{"stringValue":"chat"}},
        {"key":"gen_ai.request.model","value":{"stringValue":"my-model"}},
        {"key":"gen_ai.usage.input_tokens","value":{"intValue":"1000000"}},
        {"key":"gen_ai.usage.output_tokens","value":{"intValue":"1000000"}}]}"#,
    );
    let out = n.normalise_traces(otlp_json::parse_traces(&spans).unwrap());
    assert!((out[0].cost.as_ref().unwrap().total_usd - 3.0).abs() < 1e-9);
}

#[test]
fn cost_follows_the_host_on_the_span() {
    let span = |extra: &str| {
        format!(
            r#"{{"traceId":"0af7651916cd43dd8448eb211c80319c","spanId":"b7ad6b7169203331","name":"chat",
            "attributes":[{{"key":"gen_ai.operation.name","value":{{"stringValue":"chat"}}}},
            {{"key":"gen_ai.request.model","value":{{"stringValue":"openai/gpt-oss-120b"}}}},
            {{"key":"gen_ai.usage.input_tokens","value":{{"intValue":"1000000"}}}},
            {{"key":"gen_ai.usage.output_tokens","value":{{"intValue":"1000000"}}}}{extra}]}}"#
        )
    };
    let attr = |k: &str, v: &str| format!(r#",{{"key":"{k}","value":{{"stringValue":"{v}"}}}}"#);
    let cost = |extra: &str| {
        let spans = wrap_spans("app", "x", &span(extra));
        let out = Normaliser::new().normalise_traces(otlp_json::parse_traces(&spans).unwrap());
        out[0].cost.as_ref().map(|c| c.total_usd)
    };
    let near = |c: Option<f64>, want: f64| c.is_some_and(|c| (c - want).abs() < 1e-9);
    assert!(near(cost(&attr("server.address", "api.groq.com")), 1.04));
    assert!(near(
        cost(&attr("server.address", "api.together.xyz")),
        0.75
    ));
    assert!(near(cost(&attr("gen_ai.provider.name", "groq")), 1.04));
    assert!(near(cost(&attr("gen_ai.system", "together")), 0.75));
    // No host or provider: no guessed price.
    assert_eq!(cost(""), None);
}
