//! OTel GenAI semantic conventions, every live generation.

#![allow(clippy::doc_markdown, reason = "prose names products")]

use crate::common;

use common::{
    by_name, close, first_tool_call, fixture, logs, text, tokens, traces, wrap_logs, wrap_spans,
};
use qulight_normalise::model::{
    CacheConvention, CostSource, ObservationKind, Origin, Part, Role, SemconvGeneration, Source,
    UsageRole,
};
use qulight_normalise::{Normaliser, otlp_json};
use serde_json::json;

#[test]
fn v0_1_structured_span_tree() {
    let spans = traces(&fixture("otel_genai_v0_1_traces.json"));
    assert_eq!(spans.len(), 3);

    let chat = by_name(&spans, "chat gpt-4o");
    assert_eq!(chat.kind, ObservationKind::Llm);
    assert_eq!(chat.source, Source::OtelGenAi(SemconvGeneration::Genai0_1));
    assert_eq!(chat.provider.as_deref(), Some("openai"));
    assert_eq!(chat.request_model.as_deref(), Some("gpt-4o"));
    assert_eq!(chat.response_model.as_deref(), Some("gpt-4o-2024-08-06"));
    assert_eq!(
        chat.session_id.as_deref(),
        Some("conv_5j66UpCpwteGg4YSxUnt7lPY")
    );
    assert_eq!(chat.session_key.as_deref(), Some("gen_ai.conversation.id"));
    assert_eq!(chat.finish_reasons, vec!["tool_calls"]);
    assert_eq!(chat.input.len(), 1);
    assert_eq!(chat.input[0].role, Role::User);
    assert_eq!(text(&chat.input[0]), "Weather in Paris?");
    let (id, name, args) = first_tool_call(&chat.output);
    assert_eq!(id.as_deref(), Some("call_VSPygqKTWdrhaFErNvMV18Yl"));
    assert_eq!(name, "get_weather");
    assert_eq!(args, json!({"location": "Paris"}));

    // Input includes cache in OTel; cache write uses the v0.1.0 key.
    assert_eq!(tokens(chat), (Some(47), Some(17), Some(20), Some(5)));
    let usage = chat.usage.as_ref().unwrap();
    assert_eq!(usage.input_convention, CacheConvention::Included);
    assert_eq!(usage.reasoning_tokens, Some(6));
    assert_eq!(chat.usage_role, UsageRole::Billable);

    // gpt-4o: 2.50 input, 1.25 cache read, 10 output; no cache-write price, so input price.
    let cost = chat.cost.as_ref().unwrap();
    assert_eq!(cost.source, CostSource::Computed("gpt-4o".into()));
    close(
        cost.total_usd,
        (22.0 * 2.5 + 20.0 * 1.25 + 5.0 * 2.5 + 17.0 * 10.0) / 1e6,
    );

    // The agent span repeats the usage: not counted.
    let agent = by_name(&spans, "invoke_agent Weather Agent");
    assert_eq!(agent.kind, ObservationKind::Agent);
    assert_eq!(agent.usage_role, UsageRole::Aggregate);
    assert_eq!(
        agent.agent.as_ref().unwrap().name.as_deref(),
        Some("Weather Agent")
    );

    let tool = by_name(&spans, "execute_tool get_weather");
    assert_eq!(tool.kind, ObservationKind::Tool);
    let call = tool.tool.as_ref().unwrap();
    assert_eq!(call.name.as_deref(), Some("get_weather"));
    assert_eq!(call.id.as_deref(), Some("call_VSPygqKTWdrhaFErNvMV18Yl"));
    assert_eq!(call.arguments, Some(json!({"location": "Paris"})));
    assert_eq!(call.result, Some(json!({"temp_c": 14})));
    // Session inherited from the root agent span.
    assert_eq!(
        tool.session_id.as_deref(),
        Some("conv_5j66UpCpwteGg4YSxUnt7lPY")
    );
}

#[test]
fn v1_37_json_string_messages_and_cache_creation() {
    // Vercel AI SDK v7 `chat` span: JSON-string content, `cache_creation`.
    let body = wrap_spans(
        "my-ai-app",
        "ai",
        r#"{"traceId":"5b8efff798038103d269b633813fc60c","spanId":"eee19b7ec3c1b174","parentSpanId":"051581bf3cb55c13",
   "name":"chat claude-sonnet-4-5","kind":3,"startTimeUnixNano":"1764842000000000000","endTimeUnixNano":"1764842002300000000",
   "attributes":[
    {"key":"gen_ai.operation.name","value":{"stringValue":"chat"}},
    {"key":"gen_ai.provider.name","value":{"stringValue":"anthropic"}},
    {"key":"gen_ai.request.model","value":{"stringValue":"claude-sonnet-4-5"}},
    {"key":"gen_ai.request.max_tokens","value":{"intValue":"1024"}},
    {"key":"gen_ai.system_instructions","value":{"stringValue":"[{\"type\":\"text\",\"content\":\"You are a weather bot.\"}]"}},
    {"key":"gen_ai.input.messages","value":{"stringValue":"[{\"role\":\"user\",\"parts\":[{\"type\":\"text\",\"content\":\"Weather in SF?\"}]}]"}},
    {"key":"gen_ai.tool.definitions","value":{"stringValue":"[{\"type\":\"function\",\"name\":\"weather\",\"parameters\":{\"type\":\"object\"}}]"}},
    {"key":"gen_ai.response.id","value":{"stringValue":"msg_01XyZ"}},
    {"key":"gen_ai.response.model","value":{"stringValue":"claude-sonnet-4-5-20250929"}},
    {"key":"gen_ai.response.finish_reasons","value":{"arrayValue":{"values":[{"stringValue":"tool_call"}]}}},
    {"key":"gen_ai.usage.input_tokens","value":{"intValue":"1840"}},
    {"key":"gen_ai.usage.output_tokens","value":{"intValue":"62"}},
    {"key":"gen_ai.usage.cache_read.input_tokens","value":{"intValue":"1500"}},
    {"key":"gen_ai.usage.cache_creation.input_tokens","value":{"intValue":"0"}},
    {"key":"gen_ai.client.operation.duration","value":{"doubleValue":2.3}},
    {"key":"gen_ai.client.operation.time_to_first_chunk","value":{"doubleValue":0.41}},
    {"key":"gen_ai.output.messages","value":{"stringValue":"[{\"role\":\"assistant\",\"parts\":[{\"type\":\"tool_call\",\"id\":\"toolu_1\",\"name\":\"weather\",\"arguments\":{\"city\":\"SF\"}}],\"finish_reason\":\"tool_call\"}]"}}
   ]}"#,
    );
    let spans = traces(&body);
    let s = &spans[0];
    assert_eq!(s.source, Source::VercelAi);
    assert_eq!(s.kind, ObservationKind::Llm);
    assert_eq!(s.system, vec![Part::Text("You are a weather bot.".into())]);
    assert_eq!(text(&s.input[0]), "Weather in SF?");
    assert_eq!(s.tool_definitions.len(), 1);
    assert_eq!(s.tool_definitions[0].name, "weather");
    assert_eq!(first_tool_call(&s.output).2, json!({"city": "SF"}));
    assert_eq!(tokens(s), (Some(1840), Some(62), Some(1500), Some(0)));
    close(s.time_to_first_token_ms.unwrap(), 410.0);
    // claude-sonnet-4-5: 3 in, 0.30 cache read, 15 out.
    close(
        s.cost.as_ref().unwrap().total_usd,
        (340.0 * 3.0 + 1500.0 * 0.3 + 62.0 * 15.0) / 1e6,
    );
}

#[test]
fn v1_37_generation_detected_from_string_messages() {
    let body = wrap_spans(
        "app",
        "custom",
        r#"{"traceId":"0af7651916cd43dd8448eb211c80319c","spanId":"b7ad6b7169203331","name":"chat gpt-4o-mini",
        "attributes":[{"key":"gen_ai.operation.name","value":{"stringValue":"chat"}},
        {"key":"gen_ai.provider.name","value":{"stringValue":"openai"}},
        {"key":"gen_ai.input.messages","value":{"stringValue":"[{\"role\":\"user\",\"parts\":[{\"type\":\"text\",\"content\":\"hi\"}]}]"}}]}"#,
    );
    assert_eq!(
        traces(&body)[0].source,
        Source::OtelGenAi(SemconvGeneration::V1_37)
    );
}

#[test]
fn operation_details_event_merges_into_content_free_span() {
    // Span without content (capture off on the span), content in the log event.
    let span_body = wrap_spans(
        "support-bot",
        "opentelemetry.instrumentation.genai.openai",
        r#"{"traceId":"4bf92f3577b34da6a3ce929d0e0e4736","spanId":"00f067aa0ba902b7","name":"chat gpt-4o","kind":3,
        "startTimeUnixNano":"1764806400000000000","endTimeUnixNano":"1764806401200000000",
        "attributes":[{"key":"gen_ai.operation.name","value":{"stringValue":"chat"}},
        {"key":"gen_ai.provider.name","value":{"stringValue":"openai"}},
        {"key":"gen_ai.request.model","value":{"stringValue":"gpt-4o"}},
        {"key":"gen_ai.usage.input_tokens","value":{"intValue":"52"}},
        {"key":"gen_ai.usage.output_tokens","value":{"intValue":"47"}}]}"#,
    );
    let n = Normaliser::new();
    let spans = n.normalise_all(
        otlp_json::parse_traces(&span_body).unwrap(),
        otlp_json::parse_logs(&fixture("otel_genai_logs.json")).unwrap(),
    );
    assert_eq!(spans.len(), 1, "fragment merged into the span");
    let s = &spans[0];
    assert!(!s.fragment);
    assert_eq!(s.origin, Origin::Span);
    assert_eq!(text(&s.input[0]), "Tell me a joke");
    assert_eq!(text(&s.output[0]), "Why did...");
    assert_eq!(tokens(s).0, Some(52));
    assert_eq!(s.usage_role, UsageRole::Billable);
}

#[test]
fn operation_details_event_alone_is_a_fragment() {
    let spans = logs(&fixture("otel_genai_logs.json"));
    assert_eq!(spans.len(), 1);
    let s = &spans[0];
    assert!(s.fragment);
    assert_eq!(s.span_id, "00f067aa0ba902b7");
    assert_eq!(s.trace_id, "4bf92f3577b34da6a3ce929d0e0e4736");
    assert_eq!(s.kind, ObservationKind::Llm);
    assert_eq!(
        s.origin,
        Origin::LogRecord("gen_ai.client.inference.operation.details".into())
    );
    assert_eq!(tokens(s), (Some(52), Some(47), None, None));
}

#[test]
fn legacy_per_message_events_build_one_conversation() {
    // v1.28 to v1.36: content in log bodies, one record per message, name in `eventName`
    // or in the `event.name` attribute.
    let spans = logs(&fixture("otel_genai_legacy_events.json"));
    assert_eq!(spans.len(), 1, "three events of one span merge");
    let s = &spans[0];
    assert_eq!(s.system, vec![Part::Text("You are a weather bot.".into())]);
    assert_eq!(s.input.len(), 1);
    assert_eq!(text(&s.input[0]), "Weather in Paris?");
    assert_eq!(s.output.len(), 1);
    assert_eq!(s.output[0].finish_reason.as_deref(), Some("tool_calls"));
    let (id, name, args) = first_tool_call(&s.output);
    assert_eq!(id.as_deref(), Some("call_VSPygqKTWdrhaFErNvMV18Yl"));
    assert_eq!(name, "get_weather");
    assert_eq!(args, json!({"location": "Paris"}));
    assert!(s.usage.is_none(), "message events carry no usage");
}

#[test]
fn v1_26_prompt_and_completion() {
    // Attributes form and span-event form.
    let body = wrap_spans(
        "legacy",
        "opentelemetry.instrumentation.openai",
        r#"{"traceId":"0af7651916cd43dd8448eb211c80319c","spanId":"b7ad6b7169203331","name":"chat gpt-4o",
        "attributes":[{"key":"gen_ai.system","value":{"stringValue":"openai"}},
        {"key":"gen_ai.request.model","value":{"stringValue":"gpt-4o"}},
        {"key":"gen_ai.usage.prompt_tokens","value":{"intValue":"30"}},
        {"key":"gen_ai.usage.completion_tokens","value":{"intValue":"5"}}],
        "events":[{"name":"gen_ai.content.prompt","attributes":[{"key":"gen_ai.prompt","value":{"stringValue":"[{\"role\": \"user\", \"content\": \"Say hi\"}]"}}]},
                  {"name":"gen_ai.content.completion","attributes":[{"key":"gen_ai.completion","value":{"stringValue":"[{\"role\": \"assistant\", \"content\": \"hi\"}]"}}]}]},
        {"traceId":"0af7651916cd43dd8448eb211c80319c","spanId":"c7ad6b7169203331","name":"completion",
        "attributes":[{"key":"gen_ai.system","value":{"stringValue":"openai"}},
        {"key":"gen_ai.request.model","value":{"stringValue":"gpt-4o"}},
        {"key":"gen_ai.prompt","value":{"stringValue":"Say hi"}},
        {"key":"gen_ai.completion","value":{"stringValue":"hi"}},
        {"key":"gen_ai.usage.prompt_tokens","value":{"intValue":"3"}},
        {"key":"gen_ai.usage.completion_tokens","value":{"intValue":"1"}}]}"#,
    );
    let spans = traces(&body);
    let events = by_name(&spans, "chat gpt-4o");
    assert_eq!(events.source, Source::OtelGenAi(SemconvGeneration::V1_26));
    assert_eq!(events.kind, ObservationKind::Llm);
    assert_eq!(tokens(events), (Some(30), Some(5), None, None));
    assert_eq!(text(&events.input[0]), "Say hi");
    assert_eq!(text(&events.output[0]), "hi");
    let attrs = by_name(&spans, "completion");
    assert_eq!(
        attrs.kind,
        ObservationKind::Llm,
        "model plus usage means a model call"
    );
    assert_eq!(text(&attrs.input[0]), "Say hi");
    assert_eq!(attrs.output[0].role, Role::Assistant);
}

#[test]
fn content_capture_off_still_normalises() {
    let body = wrap_spans(
        "app",
        "x",
        r#"{"traceId":"0af7651916cd43dd8448eb211c80319c","spanId":"b7ad6b7169203331","name":"chat gpt-4o",
        "attributes":[{"key":"gen_ai.operation.name","value":{"stringValue":"chat"}},
        {"key":"gen_ai.request.model","value":{"stringValue":"gpt-4o"}},
        {"key":"gen_ai.usage.input_tokens","value":{"intValue":"10"}},
        {"key":"gen_ai.usage.output_tokens","value":{"intValue":"2"}}]}"#,
    );
    let s = &traces(&body)[0];
    assert!(s.input.is_empty() && s.output.is_empty());
    assert_eq!(
        s.provider.as_deref(),
        Some("openai"),
        "inferred from the model name"
    );
    assert!(s.cost.is_some());
}

#[test]
fn event_name_in_attribute_or_field() {
    let records = r#"{"timeUnixNano":"1","eventName":"gen_ai.user.message","body":{"kvlistValue":{"values":[{"key":"content","value":{"stringValue":"a"}}]}}},
        {"timeUnixNano":"2","attributes":[{"key":"event.name","value":{"stringValue":"gen_ai.user.message"}}],"body":{"kvlistValue":{"values":[{"key":"content","value":{"stringValue":"b"}}]}}}"#;
    let spans = logs(&wrap_logs("app", "x", records));
    assert_eq!(spans.len(), 2);
    for s in &spans {
        assert_eq!(s.origin, Origin::LogRecord("gen_ai.user.message".into()));
        assert_eq!(
            s.kind,
            ObservationKind::Event,
            "no trace context: standalone event"
        );
        assert!(s.ids_synthesized);
        assert_eq!(s.input.len(), 1);
    }
}
