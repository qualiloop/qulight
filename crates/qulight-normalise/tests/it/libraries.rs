//! Library shapes: OpenLLMetry, OpenInference, Vercel AI SDK, Langfuse, Logfire, Pydantic AI.

#![allow(clippy::doc_markdown, reason = "prose names products")]

use crate::common;

use common::{
    billable_input, by_name, close, first_tool_call, fixture, logs, text, tokens, traces,
    wrap_logs, wrap_spans,
};
use qulight_normalise::model::{
    CacheConvention, CostSource, ObservationKind, Part, Role, Source, UsageRole,
};
use serde_json::json;

#[test]
fn openllmetry_migrated_and_workflow() {
    let spans = traces(&fixture("openllmetry_traces.json"));
    let chat = by_name(&spans, "openai.chat");
    assert_eq!(chat.source, Source::OpenLlmetry);
    assert_eq!(chat.kind, ObservationKind::Llm);
    assert_eq!(chat.system, vec![Part::Text("You are funny".into())]);
    assert_eq!(chat.input.len(), 1);
    assert_eq!(text(&chat.input[0]), "Tell me a joke");
    assert_eq!(text(&chat.output[0]), "Why did...");
    assert_eq!(tokens(chat), (Some(1200), Some(40), Some(1024), None));
    assert_eq!(chat.user_id.as_deref(), Some("user-456"));
    assert_eq!(chat.session_id.as_deref(), Some("conv-123"));
    // gpt-4o-mini: 0.15 in, 0.075 cached, 0.60 out.
    close(
        chat.cost.as_ref().unwrap().total_usd,
        (176.0 * 0.15 + 1024.0 * 0.075 + 40.0 * 0.6) / 1e6,
    );

    let wf = by_name(&spans, "joke_generator.workflow");
    assert_eq!(wf.kind, ObservationKind::Workflow);
    assert_eq!(
        wf.input_value,
        Some(json!({"args": [], "kwargs": {"topic": "otel"}}))
    );
    assert_eq!(wf.output_value, Some(json!("\"Why did...\"")));
    assert_eq!(wf.session_id.as_deref(), Some("session-789"));
}

#[test]
fn openllmetry_legacy_flattened() {
    let spans = traces(&fixture("openllmetry_traces.json"));
    let s = by_name(&spans, "ollama.chat");
    assert_eq!(s.source, Source::OpenLlmetry);
    assert_eq!(s.kind, ObservationKind::Llm);
    assert_eq!(s.provider.as_deref(), Some("ollama"));
    assert_eq!(text(&s.input[0]), "What is the weather in Paris?");
    assert_eq!(s.input[0].role, Role::User);
    assert_eq!(s.output[0].role, Role::Assistant);
    assert_eq!(s.output[0].finish_reason.as_deref(), Some("tool_calls"));
    let (_, name, args) = first_tool_call(&s.output);
    assert_eq!(name, "get_weather");
    assert_eq!(args, json!({"city": "Paris"}));
    assert_eq!(s.tool_definitions.len(), 1);
    assert_eq!(s.tool_definitions[0].name, "get_weather");
    assert_eq!(
        s.tool_definitions[0].parameters,
        Some(json!({"type":"object","properties":{"city":{"type":"string"}}}))
    );
    let u = s.usage.as_ref().unwrap();
    assert_eq!(
        (u.input_tokens, u.output_tokens, u.total_tokens),
        (Some(31), Some(18), Some(49))
    );
    // A local model costs nothing per token.
    let c = s.cost.as_ref().unwrap();
    assert!(c.total_usd == 0.0, "{c:?}");
    assert_eq!(c.source, CostSource::Computed("local:ollama".to_owned()));
}

#[test]
fn openllmetry_user_message_event() {
    let record = r#"{"timeUnixNano":"1764806401200000000","eventName":"gen_ai.user.message",
 "traceId":"5b8efff798038103d269b633813fc60c","spanId":"eee19b7ec3c1b174",
 "attributes":[{"key":"gen_ai.provider.name","value":{"stringValue":"openai"}}],
 "body":{"kvlistValue":{"values":[{"key":"content","value":{"stringValue":"Tell me a joke"}}]}}}"#;
    let spans = logs(&wrap_logs(
        "joke-app",
        "opentelemetry.instrumentation.openai.v1",
        record,
    ));
    assert!(spans[0].fragment);
    assert_eq!(text(&spans[0].input[0]), "Tell me a joke");
}

#[test]
fn openinference_flattened_with_cost_and_session() {
    let spans = traces(&fixture("openinference_traces.json"));
    let llm = by_name(&spans, "ChatCompletion");
    assert_eq!(llm.source, Source::OpenInference);
    assert_eq!(llm.kind, ObservationKind::Llm);
    assert_eq!(llm.provider.as_deref(), Some("openai"));
    assert_eq!(llm.response_model.as_deref(), Some("gpt-4o-2024-08-06"));
    assert_eq!(text(&llm.input[0]), "Weather in Paris?");
    let (id, name, args) = first_tool_call(&llm.output);
    assert_eq!(id.as_deref(), Some("call_62136355"));
    assert_eq!(name, "get_weather");
    assert_eq!(args, json!({"city": "Paris"}));
    assert_eq!(llm.tool_definitions[0].name, "get_weather");
    assert_eq!(llm.finish_reasons, vec!["tool_calls"]);
    // Cache read is counted inside the prompt count.
    assert_eq!(tokens(llm), (Some(1200), Some(18), Some(1024), None));
    assert_eq!(
        llm.usage.as_ref().unwrap().input_convention,
        CacheConvention::Included
    );
    let cost = llm.cost.as_ref().unwrap();
    close(cost.total_usd, 0.00094);
    assert_eq!(cost.source, CostSource::Reported("llm.cost.total".into()));
    assert_eq!(
        llm.session_id.as_deref(),
        Some("00112233-4455-6677-8899-aabbccddeeff")
    );
    assert_eq!(llm.user_id.as_deref(), Some("user-42"));

    let agent = by_name(&spans, "Agent");
    assert_eq!(agent.kind, ObservationKind::Agent);
    assert_eq!(
        agent.agent.as_ref().unwrap().name.as_deref(),
        Some("weather")
    );
    assert_eq!(agent.input_value, Some(json!("Weather in Paris?")));
    // Session flows from the LLM span to the rest of the trace.
    assert_eq!(agent.session_id, llm.session_id);

    let tool = by_name(&spans, "get_weather");
    assert_eq!(tool.kind, ObservationKind::Tool);
    let call = tool.tool.as_ref().unwrap();
    assert_eq!(call.id.as_deref(), Some("call_62136355"));
    assert_eq!(call.arguments, Some(json!({"city": "Paris"})));
    assert_eq!(call.result, Some(json!({"temp_c": 14})));
}

#[test]
fn openinference_with_genai_semconv_not_double_counted() {
    // `OPENINFERENCE_ENABLE_GENAI_SEMCONV`: both dialects on one span.
    let body = wrap_spans(
        "x",
        "openinference.instrumentation.openai",
        r#"{"traceId":"7d1c3f0e2b5a49c8a1f0e9d8c7b6a5f4","spanId":"9a8b7c6d5e4f3a2b","name":"ChatCompletion",
        "attributes":[{"key":"openinference.span.kind","value":{"stringValue":"LLM"}},
        {"key":"llm.model_name","value":{"stringValue":"gpt-4o"}},
        {"key":"llm.token_count.prompt","value":{"intValue":"100"}},
        {"key":"llm.token_count.completion","value":{"intValue":"10"}},
        {"key":"gen_ai.operation.name","value":{"stringValue":"chat"}},
        {"key":"gen_ai.request.model","value":{"stringValue":"gpt-4o"}},
        {"key":"gen_ai.usage.input_tokens","value":{"intValue":"100"}},
        {"key":"gen_ai.usage.output_tokens","value":{"intValue":"10"}}]}"#,
    );
    let spans = traces(&body);
    assert_eq!(spans.len(), 1);
    assert_eq!(tokens(&spans[0]), (Some(100), Some(10), None, None));
    assert_eq!(billable_input(&spans), 100);
}

#[test]
fn vercel_legacy_root_and_do_stream() {
    let spans = traces(&fixture("vercel_legacy_traces.json"));
    let call = by_name(&spans, "ai.streamText.doStream");
    assert_eq!(call.source, Source::VercelAiLegacy);
    assert_eq!(call.kind, ObservationKind::Llm);
    assert_eq!(call.provider.as_deref(), Some("openai"));
    assert_eq!(call.session_id.as_deref(), Some("sess_42"));
    assert_eq!(text(&call.input[0]), "Hi");
    assert_eq!(text(&call.output[0]), "Hello!");
    assert_eq!(call.tool_definitions[0].name, "weather");
    assert_eq!(tokens(call), (Some(1200), Some(40), Some(1024), None));
    close(call.time_to_first_token_ms.unwrap(), 312.5);
    assert_eq!(call.usage_role, UsageRole::Billable);

    let root = by_name(&spans, "ai.streamText");
    assert_eq!(root.kind, ObservationKind::Chain);
    assert_eq!(
        root.usage_role,
        UsageRole::Aggregate,
        "root repeats the totals"
    );
    assert_eq!(root.system, vec![Part::Text("Be nice".into())]);
    assert_eq!(billable_input(&spans), 1200);
}

#[test]
fn vercel_v5_anthropic_cache_in_provider_metadata() {
    // Before v6, cache writes exist only in provider metadata and the Anthropic provider's
    // input count excludes cache tokens.
    let body = wrap_spans(
        "app",
        "ai",
        r#"{"traceId":"5b8efff798038103d269b633813fc60c","spanId":"eee19b7ec3c1b175","name":"ai.generateText.doGenerate",
        "attributes":[{"key":"ai.operationId","value":{"stringValue":"ai.generateText.doGenerate"}},
        {"key":"ai.model.id","value":{"stringValue":"claude-sonnet-4-5"}},
        {"key":"ai.model.provider","value":{"stringValue":"anthropic.messages"}},
        {"key":"ai.usage.promptTokens","value":{"intValue":"50"}},
        {"key":"ai.usage.completionTokens","value":{"intValue":"10"}},
        {"key":"ai.response.providerMetadata","value":{"stringValue":"{\"anthropic\":{\"cacheCreationInputTokens\":2000,\"cacheReadInputTokens\":30}}"}}]}"#,
    );
    let s = &traces(&body)[0];
    assert_eq!(s.provider.as_deref(), Some("anthropic"));
    assert_eq!(tokens(s), (Some(2080), Some(10), Some(30), Some(2000)));
    assert_eq!(
        s.usage.as_ref().unwrap().input_convention,
        CacheConvention::Separate
    );
}

#[test]
fn langfuse_usage_details_and_cost_details() {
    let spans = traces(&fixture("langfuse_traces.json"));
    let s = &spans[0];
    assert_eq!(s.source, Source::Langfuse);
    assert_eq!(s.kind, ObservationKind::Llm);
    assert_eq!(s.request_model.as_deref(), Some("gpt-4o"));
    assert_eq!(s.session_id.as_deref(), Some("chat_789"));
    assert_eq!(s.user_id.as_deref(), Some("user_123"));
    assert_eq!(text(&s.input[0]), "Hi");
    assert_eq!(text(&s.output[0]), "Hello!");
    // Langfuse input excludes cached tokens: 120 + 64.
    assert_eq!(tokens(s), (Some(184), Some(8), Some(64), None));
    assert_eq!(
        s.usage.as_ref().unwrap().input_convention,
        CacheConvention::Separate
    );
    let cost = s.cost.as_ref().unwrap();
    close(cost.total_usd, 0.00042);
    assert_eq!(
        cost.source,
        CostSource::Reported("langfuse.observation.cost_details".into())
    );
}

#[test]
fn logfire_v2_and_pending_span() {
    let spans = traces(&fixture("logfire_pydantic_traces.json"));
    let lf: Vec<_> = spans
        .iter()
        .filter(|s| s.source == Source::Logfire)
        .collect();
    assert_eq!(lf.len(), 1, "pending span dropped");
    let s = lf[0];
    assert_eq!(s.kind, ObservationKind::Llm);
    assert_eq!(s.system, vec![Part::Text("Be brief.".into())]);
    assert_eq!(text(&s.input[0]), "4+5?");
    assert_eq!(text(&s.output[0]), "9");
    assert_eq!(tokens(s), (Some(2100), Some(2), Some(2048), None));
    let cost = s.cost.as_ref().unwrap();
    close(cost.total_usd, 0.002_658);
    assert_eq!(cost.source, CostSource::Reported("operation.cost".into()));
}

#[test]
fn logfire_v1_request_and_response_data() {
    let body = wrap_spans(
        "api",
        "logfire.anthropic",
        r#"{"traceId":"11111111111111111111111111111113","spanId":"1111111111111113","name":"Message with {request_data[model]!r}",
        "attributes":[{"key":"logfire.span_type","value":{"stringValue":"span"}},
        {"key":"request_data","value":{"stringValue":"{\"model\":\"claude-haiku-4-5\",\"system\":\"Be brief.\",\"messages\":[{\"role\":\"user\",\"content\":\"4+5?\"}],\"tools\":[{\"name\":\"calc\",\"input_schema\":{\"type\":\"object\"}}]}"}},
        {"key":"response_data","value":{"stringValue":"{\"message\":{\"role\":\"assistant\",\"content\":\"9\"},\"usage\":{\"input_tokens\":12,\"output_tokens\":1,\"cache_read_input_tokens\":100}}"}},
        {"key":"gen_ai.system","value":{"stringValue":"anthropic"}},
        {"key":"gen_ai.request.model","value":{"stringValue":"claude-haiku-4-5"}}]}"#,
    );
    let s = &traces(&body)[0];
    assert_eq!(s.source, Source::Logfire);
    assert_eq!(s.system, vec![Part::Text("Be brief.".into())]);
    assert_eq!(text(&s.input[0]), "4+5?");
    assert_eq!(text(&s.output[0]), "9");
    assert_eq!(s.tool_definitions[0].name, "calc");
    // Anthropic raw usage: input excludes cache reads.
    assert_eq!(tokens(s), (Some(112), Some(1), Some(100), None));
    assert_eq!(
        s.usage.as_ref().unwrap().input_convention,
        CacheConvention::Separate
    );
}

#[test]
fn pydantic_ai_agent_usage_not_double_counted() {
    let spans = traces(&fixture("logfire_pydantic_traces.json"));
    let agent = by_name(&spans, "invoke_agent support_agent");
    assert_eq!(agent.source, Source::PydanticAi);
    assert_eq!(agent.kind, ObservationKind::Agent);
    assert_eq!(agent.usage_role, UsageRole::Aggregate);
    assert_eq!(
        tokens(agent).0,
        Some(3120),
        "aggregated usage kept for display"
    );
    assert_eq!(agent.system, vec![Part::Text("Help the user.".into())]);
    assert_eq!(
        agent.input.len(),
        4,
        "whole run from pydantic_ai.all_messages"
    );
    assert!(matches!(
        agent.input[2].parts[0],
        Part::ToolResult { ref id, .. } if id.as_deref() == Some("t1")
    ));
    assert_eq!(agent.output_value, Some(json!("It shipped.")));

    let pyd: Vec<_> = spans
        .iter()
        .filter(|s| s.trace_id == "22222222222222222222222222222222")
        .cloned()
        .collect();
    assert_eq!(
        billable_input(&pyd),
        3120,
        "1500 + 1620 from the chat spans"
    );
    let tool = by_name(&spans, "execute_tool lookup_order");
    assert_eq!(
        tool.tool.as_ref().unwrap().arguments,
        Some(json!({"id": 42}))
    );
    assert_eq!(tool.session_id.as_deref(), Some("conv_8f3"));
}
