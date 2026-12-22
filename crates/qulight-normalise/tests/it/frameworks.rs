//! Agent frameworks.

use crate::common;

use common::{billable_input, by_name, first_tool_call, fixture, text, tokens, traces, wrap_spans};
use qulight_normalise::Normaliser;
use qulight_normalise::input::StatusCode;
use qulight_normalise::model::{
    CacheConvention, ObservationKind, Origin, Part, Role, Source, UsageRole,
};
use serde_json::json;

#[test]
fn openai_agents_native_export() {
    let export: serde_json::Value =
        serde_json::from_str(&fixture("openai_agents_native.json")).unwrap();
    let spans = Normaliser::new().normalise_openai_agents(&export);
    assert_eq!(spans.len(), 6, "trace root plus five spans");
    for s in &spans {
        assert_eq!(s.source, Source::OpenAiAgents);
        assert_eq!(s.origin, Origin::Native);
        assert_eq!(s.trace_id, "4f1c0e2a9b7d4c11a2e3f4a5b6c7d8e9");
        assert_eq!(
            s.session_id.as_deref(),
            Some("thread_8812"),
            "group_id is the session"
        );
        assert_eq!(s.user_id.as_deref(), Some("u_42"));
    }
    let root = by_name(&spans, "Customer service");
    assert_eq!(root.kind, ObservationKind::Workflow);
    let agent = by_name(&spans, "Triage");
    assert_eq!(agent.kind, ObservationKind::Agent);
    assert_eq!(agent.parent_span_id.as_deref(), Some(root.span_id.as_str()));

    let generation = by_name(&spans, "generation");
    assert_eq!(generation.kind, ObservationKind::Llm);
    assert_eq!(generation.request_model.as_deref(), Some("gpt-5.4-mini"));
    assert_eq!(
        generation.parent_span_id.as_deref(),
        Some(agent.span_id.as_str())
    );
    assert_eq!(text(&generation.input[0]), "Where is my order?");
    let (id, name, args) = first_tool_call(&generation.output);
    assert_eq!(
        (id.as_deref(), name.as_str()),
        (Some("call_1"), "lookup_order")
    );
    assert_eq!(args, json!({"id": "A17"}));
    // `details` holds the cache count after the exporter's sanitising.
    assert_eq!(tokens(generation), (Some(812), Some(41), Some(768), None));
    assert_eq!(generation.usage_role, UsageRole::Billable);
    // gpt-5.4-mini: 0.75 in, 0.075 cached, 4.5 out.
    let cost = generation.cost.as_ref().unwrap().total_usd;
    assert!((cost - (44.0 * 0.75 + 768.0 * 0.075 + 41.0 * 4.5) / 1e6).abs() < 1e-12);
    assert_eq!(generation.start_unix_nano, 1_796_378_401_120_000_000);

    let tool = by_name(&spans, "lookup_order");
    assert_eq!(tool.kind, ObservationKind::Tool);
    assert_eq!(
        tool.tool.as_ref().unwrap().arguments,
        Some(json!({"id": "A17"}))
    );
    assert_eq!(tool.tool.as_ref().unwrap().result, Some(json!("shipped")));

    let handoff = by_name(&spans, "handoff");
    assert_eq!(handoff.kind, ObservationKind::Handoff);
    assert_eq!(handoff.output_value, Some(json!("Refunds")));

    let guard = by_name(&spans, "no_pii");
    assert_eq!(guard.kind, ObservationKind::Guardrail);
    assert_eq!(guard.status.code, StatusCode::Error);
    assert_eq!(guard.status.message.as_deref(), Some("guardrail failed"));
}

#[test]
fn openai_agents_via_openinference() {
    let body = wrap_spans(
        "support-bot",
        "openinference.instrumentation.openai_agents",
        r#"{"traceId":"5b8efff798038103d269b633813fc60c","spanId":"eee19b7ec3c1b173","name":"Customer service","kind":1,
  "attributes":[{"key":"openinference.span.kind","value":{"stringValue":"AGENT"}},
   {"key":"session.id","value":{"stringValue":"thread_8812"}}]},
  {"traceId":"5b8efff798038103d269b633813fc60c","spanId":"eee19b7ec3c1b174","parentSpanId":"eee19b7ec3c1b173","name":"response","kind":1,
  "startTimeUnixNano":"1764842401120000000","endTimeUnixNano":"1764842402410000000",
  "attributes":[
   {"key":"openinference.span.kind","value":{"stringValue":"LLM"}},
   {"key":"llm.system","value":{"stringValue":"openai"}},
   {"key":"llm.model_name","value":{"stringValue":"gpt-5.4-mini"}},
   {"key":"llm.input_messages.0.message.role","value":{"stringValue":"user"}},
   {"key":"llm.input_messages.0.message.content","value":{"stringValue":"Where is my order?"}},
   {"key":"llm.output_messages.0.message.role","value":{"stringValue":"assistant"}},
   {"key":"llm.output_messages.0.message.tool_calls.0.tool_call.function.name","value":{"stringValue":"lookup_order"}},
   {"key":"llm.output_messages.0.message.tool_calls.0.tool_call.function.arguments","value":{"stringValue":"{\"id\":\"A17\"}"}},
   {"key":"llm.token_count.prompt","value":{"intValue":"812"}},
   {"key":"llm.token_count.completion","value":{"intValue":"41"}},
   {"key":"llm.token_count.prompt_details.cache_read","value":{"intValue":"768"}}]},
  {"traceId":"5b8efff798038103d269b633813fc60c","spanId":"eee19b7ec3c1b175","parentSpanId":"eee19b7ec3c1b173","name":"handoff to Refunds","kind":1,
  "attributes":[{"key":"openinference.span.kind","value":{"stringValue":"TOOL"}},
   {"key":"input.value","value":{"stringValue":"Triage"}},{"key":"output.value","value":{"stringValue":"Refunds"}}]}"#,
    );
    let spans = traces(&body);
    let llm = by_name(&spans, "response");
    assert_eq!(llm.kind, ObservationKind::Llm);
    assert_eq!(tokens(llm), (Some(812), Some(41), Some(768), None));
    assert_eq!(first_tool_call(&llm.output).1, "lookup_order");
    assert_eq!(llm.session_id.as_deref(), Some("thread_8812"));
    assert_eq!(billable_input(&spans), 812);
}

#[test]
fn langsmith_python_dict_details_and_thread() {
    let body = r#"{"resourceSpans":[{"resource":{"attributes":[{"key":"service.name","value":{"stringValue":"langsmith"}}]},
 "scopeSpans":[{"scope":{"name":"langsmith"},"spans":[{"traceId":"0193a1f2c4d57e0b8f3a2b1c0d9e8f7a","spanId":"8f3a2b1c0d9e8f7a","parentSpanId":"1c0d9e8f7a6b5c4d","name":"ChatAnthropic","kind":1,
 "startTimeUnixNano":"1764842401000000000","endTimeUnixNano":"1764842403000000000",
 "attributes":[
  {"key":"langsmith.span.kind","value":{"stringValue":"llm"}},
  {"key":"langsmith.trace.name","value":{"stringValue":"ChatAnthropic"}},
  {"key":"langsmith.trace.session_name","value":{"stringValue":"prod-agent"}},
  {"key":"langsmith.trace.session_id","value":{"stringValue":"project-uuid"}},
  {"key":"gen_ai.operation.name","value":{"stringValue":"chat"}},
  {"key":"gen_ai.system","value":{"stringValue":"anthropic"}},
  {"key":"gen_ai.request.model","value":{"stringValue":"claude-sonnet-4-5"}},
  {"key":"gen_ai.usage.input_tokens","value":{"intValue":"1200"}},
  {"key":"gen_ai.usage.output_tokens","value":{"intValue":"90"}},
  {"key":"gen_ai.usage.total_tokens","value":{"intValue":"1290"}},
  {"key":"gen_ai.usage.input_token_details","value":{"stringValue":"{'cache_read': 1024, 'cache_creation': 0}"}},
  {"key":"langsmith.metadata.langgraph_node","value":{"stringValue":"agent"}},
  {"key":"langsmith.metadata.langgraph_step","value":{"intValue":"1"}},
  {"key":"langsmith.metadata.thread_id","value":{"stringValue":"t-551"}},
  {"key":"gen_ai.prompt","value":{"stringValue":"{\"messages\":[[{\"type\":\"human\",\"content\":\"hi\"}]]}"}},
  {"key":"gen_ai.completion","value":{"stringValue":"{\"generations\":[[{\"text\":\"hello\",\"message\":{\"type\":\"ai\",\"content\":\"hello\"}}]]}"}}]}]}]}]}"#;
    let s = &traces(body)[0];
    assert_eq!(s.source, Source::LangSmith);
    assert_eq!(s.kind, ObservationKind::Llm);
    assert_eq!(
        s.session_id.as_deref(),
        Some("t-551"),
        "thread, not the project"
    );
    assert_eq!(
        s.session_key.as_deref(),
        Some("langsmith.metadata.thread_id")
    );
    assert_eq!(tokens(s), (Some(1200), Some(90), Some(1024), Some(0)));
    assert_eq!(s.input[0].role, Role::User);
    assert_eq!(text(&s.input[0]), "hi");
    assert_eq!(s.output[0].role, Role::Assistant);
    assert_eq!(text(&s.output[0]), "hello");
}

#[test]
fn crewai_agent_span_with_nested_llm() {
    let body = wrap_spans(
        "crew",
        "opentelemetry.instrumentation.crewai",
        r#"{"traceId":"a3c1a3c1a3c1a3c1a3c1a3c1a3c1a3c1","spanId":"77b077b077b077b0","parentSpanId":"19d219d219d219d2","name":"Researcher.agent","kind":1,
 "attributes":[
  {"key":"traceloop.span.kind","value":{"stringValue":"agent"}},
  {"key":"gen_ai.provider.name","value":{"stringValue":"crewai"}},
  {"key":"gen_ai.operation.name","value":{"stringValue":"invoke_agent"}},
  {"key":"gen_ai.agent.name","value":{"stringValue":"Researcher"}},
  {"key":"gen_ai.agent.id","value":{"stringValue":"8c6f2f0e-1b7a-4d0f-9a55-2f1e9c0b7a11"}},
  {"key":"crewai.agent.goal","value":{"stringValue":"Find sources"}},
  {"key":"gen_ai.request.model","value":{"stringValue":"gpt-4o"}},
  {"key":"gen_ai.usage.input_tokens","value":{"intValue":"5210"}},
  {"key":"gen_ai.usage.output_tokens","value":{"intValue":"812"}}]},
 {"traceId":"a3c1a3c1a3c1a3c1a3c1a3c1a3c1a3c1","spanId":"88b088b088b088b0","parentSpanId":"77b077b077b077b0","name":"gpt-4o.llm","kind":3,
 "attributes":[{"key":"gen_ai.operation.name","value":{"stringValue":"chat"}},
  {"key":"gen_ai.request.model","value":{"stringValue":"gpt-4o"}},
  {"key":"gen_ai.usage.input_tokens","value":{"intValue":"5210"}},
  {"key":"gen_ai.usage.output_tokens","value":{"intValue":"812"}}]}"#,
    );
    let spans = traces(&body);
    let agent = by_name(&spans, "Researcher.agent");
    assert_eq!(agent.kind, ObservationKind::Agent);
    // `crewai` is a framework, not a model provider; the model name gives the provider.
    assert_eq!(agent.provider.as_deref(), Some("openai"));
    assert_eq!(agent.usage_role, UsageRole::Aggregate);
    assert_eq!(billable_input(&spans), 5210);
}

#[test]
fn crewai_agent_alone_is_counted() {
    // No LLM child span: the agent span is the only record of its calls.
    let body = wrap_spans(
        "crew",
        "opentelemetry.instrumentation.crewai",
        r#"{"traceId":"a3c1a3c1a3c1a3c1a3c1a3c1a3c1a3c1","spanId":"77b077b077b077b0","name":"Researcher.agent","kind":1,
 "attributes":[{"key":"traceloop.span.kind","value":{"stringValue":"agent"}},
  {"key":"gen_ai.request.model","value":{"stringValue":"gpt-4o"}},
  {"key":"gen_ai.usage.input_tokens","value":{"intValue":"5210"}},
  {"key":"gen_ai.usage.output_tokens","value":{"intValue":"812"}}]}"#,
    );
    let spans = traces(&body);
    assert_eq!(spans[0].usage_role, UsageRole::Billable);
}

#[test]
fn adk_v2_and_v1() {
    let body = r#"{"resourceSpans":[{"resource":{"attributes":[{"key":"service.name","value":{"stringValue":"weather-agent"}}]},
 "scopeSpans":[{"scope":{"name":"gcp.vertex.agent","version":"2.1.0"},
 "spans":[
  {"traceId":"4bf92f3577b34da6a3ce929d0e0e4736","spanId":"a1b2c3d4e5f60718","name":"invoke_agent weather_agent","kind":1,
   "attributes":[{"key":"gen_ai.operation.name","value":{"stringValue":"invoke_agent"}},
    {"key":"gen_ai.agent.name","value":{"stringValue":"weather_agent"}},
    {"key":"gen_ai.conversation.id","value":{"stringValue":"3f1d6c1e-9a0b-4c2e-8f7d-11aa22bb33cc"}}]},
  {"traceId":"4bf92f3577b34da6a3ce929d0e0e4736","spanId":"00f067aa0ba902b7","parentSpanId":"a1b2c3d4e5f60718","name":"generate_content gemini-3-flash-preview","kind":1,
   "attributes":[
    {"key":"gen_ai.operation.name","value":{"stringValue":"generate_content"}},
    {"key":"gen_ai.request.model","value":{"stringValue":"gemini-3-flash-preview"}},
    {"key":"gen_ai.agent.name","value":{"stringValue":"weather_agent"}},
    {"key":"gen_ai.conversation.id","value":{"stringValue":"3f1d6c1e-9a0b-4c2e-8f7d-11aa22bb33cc"}},
    {"key":"gcp.vertex.agent.invocation_id","value":{"stringValue":"e-7a9c"}},
    {"key":"gcp.vertex.agent.event_id","value":{"stringValue":"Xk2p"}},
    {"key":"gen_ai.input.messages","value":{"stringValue":"[{\"role\":\"user\",\"parts\":[{\"type\":\"text\",\"content\":\"Weather in Paris?\"}]}]"}},
    {"key":"gen_ai.output.messages","value":{"stringValue":"[{\"role\":\"assistant\",\"parts\":[{\"type\":\"tool_call\",\"id\":\"adk-1\",\"name\":\"get_weather\",\"arguments\":{\"city\":\"Paris\"}}],\"finish_reason\":\"stop\"}]"}},
    {"key":"gen_ai.response.finish_reasons","value":{"arrayValue":{"values":[{"stringValue":"stop"}]}}},
    {"key":"gen_ai.usage.input_tokens","value":{"intValue":"412"}},
    {"key":"gen_ai.usage.output_tokens","value":{"intValue":"18"}},
    {"key":"gen_ai.usage.cache_read.input_tokens","value":{"intValue":"256"}}]},
  {"traceId":"5bf92f3577b34da6a3ce929d0e0e4736","spanId":"10f067aa0ba902b7","name":"call_llm","kind":1,
   "attributes":[
    {"key":"gen_ai.system","value":{"stringValue":"gcp.vertex.agent"}},
    {"key":"gen_ai.request.model","value":{"stringValue":"gemini-3-flash-preview"}},
    {"key":"gcp.vertex.agent.session_id","value":{"stringValue":"s-1"}},
    {"key":"gcp.vertex.agent.llm_request","value":{"stringValue":"{\"model\":\"gemini-3-flash-preview\",\"contents\":[{\"role\":\"user\",\"parts\":[{\"text\":\"Hi\"}]}],\"config\":{\"system_instruction\":\"Be brief\",\"tools\":[{\"function_declarations\":[{\"name\":\"get_weather\",\"parameters\":{\"type\":\"object\"}}]}]}}"}},
    {"key":"gcp.vertex.agent.llm_response","value":{"stringValue":"{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Hello\"}]},\"usage_metadata\":{\"prompt_token_count\":20}}"}},
    {"key":"gen_ai.usage.input_tokens","value":{"intValue":"20"}},
    {"key":"gen_ai.usage.output_tokens","value":{"intValue":"2"}}]}]}]}]}"#;
    let spans = traces(body);
    let gc = by_name(&spans, "generate_content gemini-3-flash-preview");
    assert_eq!(gc.source, Source::GoogleAdk);
    assert_eq!(gc.kind, ObservationKind::Llm);
    assert_eq!(gc.provider.as_deref(), Some("gcp.gemini"));
    assert_eq!(tokens(gc), (Some(412), Some(18), Some(256), None));
    // gemini-3-flash-preview: 0.50 in, 0.05 cached, 3 out.
    let cost = gc.cost.as_ref().unwrap().total_usd;
    assert!((cost - (156.0 * 0.5 + 256.0 * 0.05 + 18.0 * 3.0) / 1e6).abs() < 1e-12);
    assert_eq!(
        by_name(&spans, "invoke_agent weather_agent").kind,
        ObservationKind::Agent
    );

    let v1 = by_name(&spans, "call_llm");
    assert_eq!(v1.kind, ObservationKind::Llm);
    assert_eq!(v1.session_id.as_deref(), Some("s-1"));
    assert_eq!(v1.system, vec![Part::Text("Be brief".into())]);
    assert_eq!(text(&v1.input[0]), "Hi");
    assert_eq!(v1.output[0].role, Role::Assistant);
    assert_eq!(text(&v1.output[0]), "Hello");
    assert_eq!(v1.tool_definitions[0].name, "get_weather");
}

#[test]
fn microsoft_agent_framework_agent_span() {
    let body = wrap_spans(
        "agent_framework",
        "agent_framework",
        r#"{"traceId":"0af7651916cd43dd8448eb211c80319c","spanId":"b7ad6b7169203331","name":"invoke_agent travel_planner","kind":3,
 "attributes":[
  {"key":"gen_ai.operation.name","value":{"stringValue":"invoke_agent"}},
  {"key":"gen_ai.provider.name","value":{"stringValue":"microsoft.agent_framework"}},
  {"key":"gen_ai.agent.id","value":{"stringValue":"agent_5f1c"}},
  {"key":"gen_ai.agent.name","value":{"stringValue":"travel_planner"}},
  {"key":"gen_ai.conversation.id","value":{"stringValue":"conv_9912"}},
  {"key":"gen_ai.request.model","value":{"stringValue":"gpt-4.1"}},
  {"key":"gen_ai.input.messages","value":{"stringValue":"[{\"role\":\"user\",\"parts\":[{\"type\":\"text\",\"content\":\"Plan Rome\"}]}]"}},
  {"key":"gen_ai.usage.input_tokens","value":{"intValue":"930"}},
  {"key":"gen_ai.usage.output_tokens","value":{"intValue":"210"}},
  {"key":"gen_ai.usage.cache_read.input_tokens","value":{"intValue":"512"}}]},
 {"traceId":"0af7651916cd43dd8448eb211c80319c","spanId":"c7ad6b7169203331","parentSpanId":"b7ad6b7169203331","name":"executor.process planner","kind":1,
 "attributes":[{"key":"executor.id","value":{"stringValue":"planner"}},{"key":"executor.type","value":{"stringValue":"AgentExecutor"}}]}"#,
    );
    let spans = traces(&body);
    let agent = by_name(&spans, "invoke_agent travel_planner");
    assert_eq!(agent.source, Source::MsAgentFramework);
    assert_eq!(agent.kind, ObservationKind::Agent);
    assert_eq!(
        agent.provider.as_deref(),
        Some("openai"),
        "framework name is not a provider"
    );
    let a = agent.agent.as_ref().unwrap();
    assert_eq!(
        (a.name.as_deref(), a.id.as_deref()),
        (Some("travel_planner"), Some("agent_5f1c"))
    );
    // Only usage record in the trace: counted.
    assert_eq!(agent.usage_role, UsageRole::Billable);
    assert_eq!(
        by_name(&spans, "executor.process planner").source,
        Source::MsAgentFramework
    );
}

#[test]
fn strands_span_events_and_bedrock_model() {
    let body = wrap_spans(
        "strands-agents",
        "strands.telemetry.tracer",
        r#"{"traceId":"7d1c9a0e5f3b4a2c8e6d4b2a0c9e8f7d","spanId":"9e8d7c6b5a4f3e2d","name":"invoke_agent Summarizer","kind":1,
 "attributes":[{"key":"gen_ai.operation.name","value":{"stringValue":"invoke_agent"}},
  {"key":"gen_ai.system","value":{"stringValue":"strands-agents"}},
  {"key":"gen_ai.agent.name","value":{"stringValue":"Summarizer"}},
  {"key":"gen_ai.usage.input_tokens","value":{"intValue":"1530"}},
  {"key":"gen_ai.usage.output_tokens","value":{"intValue":"95"}}]},
 {"traceId":"7d1c9a0e5f3b4a2c8e6d4b2a0c9e8f7d","spanId":"3c2b1a0f9e8d7c6b","parentSpanId":"9e8d7c6b5a4f3e2d","name":"chat","kind":1,
 "attributes":[
  {"key":"gen_ai.operation.name","value":{"stringValue":"chat"}},
  {"key":"gen_ai.system","value":{"stringValue":"strands-agents"}},
  {"key":"gen_ai.request.model","value":{"stringValue":"us.anthropic.claude-sonnet-4-5-20250929-v1:0"}},
  {"key":"gen_ai.event.start_time","value":{"stringValue":"2026-12-04T10:00:00.120000+00:00"}},
  {"key":"gen_ai.usage.input_tokens","value":{"intValue":"1530"}},
  {"key":"gen_ai.usage.prompt_tokens","value":{"intValue":"1530"}},
  {"key":"gen_ai.usage.output_tokens","value":{"intValue":"95"}},
  {"key":"gen_ai.usage.completion_tokens","value":{"intValue":"95"}},
  {"key":"gen_ai.usage.total_tokens","value":{"intValue":"1625"}},
  {"key":"gen_ai.usage.cache_read.input_tokens","value":{"intValue":"1024"}},
  {"key":"gen_ai.usage.cache_read_input_tokens","value":{"intValue":"1024"}},
  {"key":"session.id","value":{"stringValue":"abc-1234"}}],
 "events":[
  {"timeUnixNano":"1764842400120000000","name":"gen_ai.user.message","attributes":[{"key":"content","value":{"stringValue":"[{\"text\":\"Summarize the doc\"}]"}}]},
  {"timeUnixNano":"1764842401900000000","name":"gen_ai.choice","attributes":[{"key":"finish_reason","value":{"stringValue":"end_turn"}},{"key":"message","value":{"stringValue":"[{\"text\":\"Here is...\"}]"}}]}]}"#,
    );
    let spans = traces(&body);
    let chat = by_name(&spans, "chat");
    assert_eq!(chat.source, Source::Strands);
    assert_eq!(chat.kind, ObservationKind::Llm);
    // A Bedrock model id (`us.anthropic.claude-...`) means Bedrock is the provider, not Anthropic.
    assert_eq!(chat.provider.as_deref(), Some("aws.bedrock"));
    assert_eq!(text(&chat.input[0]), "Summarize the doc");
    assert_eq!(text(&chat.output[0]), "Here is...");
    assert_eq!(chat.output[0].finish_reason.as_deref(), Some("end_turn"));
    assert_eq!(tokens(chat), (Some(1530), Some(95), Some(1024), None));
    assert_eq!(
        chat.usage.as_ref().unwrap().input_convention,
        CacheConvention::Included
    );
    assert!(
        chat.cost.is_none(),
        "the direct Anthropic rate cannot price Sonnet on Bedrock"
    );
    assert!(
        qulight_normalise::pricing::PriceTable::bundled()
            .cost("claude-sonnet-4-5", chat.usage.as_ref().unwrap(), 0)
            .is_some()
    );
    let agent = by_name(&spans, "invoke_agent Summarizer");
    assert_eq!(
        agent.usage_role,
        UsageRole::Aggregate,
        "agent span holds accumulated usage"
    );
    assert_eq!(
        agent.session_id.as_deref(),
        Some("abc-1234"),
        "inherited from the trace"
    );
    assert_eq!(billable_input(&spans), 1530);
}

#[test]
fn mastra_agent_and_model() {
    let body = r#"{"resourceSpans":[{"resource":{"attributes":[{"key":"service.name","value":{"stringValue":"mastra-app"}}]},
 "scopeSpans":[{"scope":{"name":"@mastra/otel-exporter"},"spans":[
  {"traceId":"c0ffee00c0ffee00c0ffee00c0ffee00","spanId":"1111111111111111","name":"invoke_agent supportAgent","kind":1,
   "attributes":[
    {"key":"gen_ai.operation.name","value":{"stringValue":"invoke_agent"}},
    {"key":"mastra.span.type","value":{"stringValue":"agent_run"}},
    {"key":"gen_ai.agent.id","value":{"stringValue":"supportAgent"}},
    {"key":"gen_ai.agent.name","value":{"stringValue":"Support Agent"}},
    {"key":"gen_ai.conversation.id","value":{"stringValue":"thread_77"}},
    {"key":"mastra.metadata.threadId","value":{"stringValue":"thread_77"}},
    {"key":"mastra.metadata.resourceId","value":{"stringValue":"user_19"}},
    {"key":"mastra.agent_run.input","value":{"stringValue":"{\"text\":\"Reset my password\"}"}},
    {"key":"mastra.tags","value":{"stringValue":"[\"prod\"]"}}]},
  {"traceId":"c0ffee00c0ffee00c0ffee00c0ffee00","spanId":"2222222222222222","parentSpanId":"1111111111111111","name":"chat gpt-4o-mini","kind":3,
   "attributes":[
    {"key":"gen_ai.operation.name","value":{"stringValue":"chat"}},
    {"key":"mastra.span.type","value":{"stringValue":"model_inference"}},
    {"key":"gen_ai.provider.name","value":{"stringValue":"openai"}},
    {"key":"gen_ai.request.model","value":{"stringValue":"gpt-4o-mini"}},
    {"key":"gen_ai.input.messages","value":{"stringValue":"[{\"role\":\"user\",\"parts\":[{\"type\":\"text\",\"content\":\"Reset my password\"}]}]"}},
    {"key":"gen_ai.output.messages","value":{"stringValue":"[{\"role\":\"assistant\",\"parts\":[{\"type\":\"text\",\"content\":\"Sure...\"}],\"finish_reason\":\"stop\"}]"}},
    {"key":"gen_ai.usage.input_tokens","value":{"intValue":"640"}},
    {"key":"gen_ai.usage.output_tokens","value":{"intValue":"52"}},
    {"key":"gen_ai.usage.cache_read.input_tokens","value":{"intValue":"512"}}]}]}]}]}"#;
    let spans = traces(body);
    let agent = by_name(&spans, "invoke_agent supportAgent");
    assert_eq!(agent.source, Source::Mastra);
    assert_eq!(agent.kind, ObservationKind::Agent);
    assert_eq!(agent.session_id.as_deref(), Some("thread_77"));
    assert_eq!(agent.user_id.as_deref(), Some("user_19"));
    assert_eq!(
        agent.input_value,
        Some(json!({"text": "Reset my password"}))
    );
    let chat = by_name(&spans, "chat gpt-4o-mini");
    assert_eq!(chat.kind, ObservationKind::Llm);
    assert_eq!(chat.finish_reasons, vec!["stop"]);
    assert_eq!(tokens(chat), (Some(640), Some(52), Some(512), None));
    assert_eq!(chat.user_id.as_deref(), Some("user_19"));
}

#[test]
fn autogen_runtime_spans_without_usage() {
    let body = wrap_spans(
        "autogen",
        "autogen-core",
        r#"{"traceId":"0af7651916cd43dd8448eb211c80319c","spanId":"b7ad6b7169203331","name":"invoke_agent planner","kind":1,
 "attributes":[{"key":"gen_ai.operation.name","value":{"stringValue":"invoke_agent"}},
  {"key":"gen_ai.system","value":{"stringValue":"autogen"}},
  {"key":"gen_ai.agent.name","value":{"stringValue":"planner"}}]},
 {"traceId":"0af7651916cd43dd8448eb211c80319c","spanId":"c7ad6b7169203331","name":"autogen process planner.(default)-A","kind":5,"attributes":[]}"#,
    );
    let spans = traces(&body);
    assert_eq!(spans[0].source, Source::AutoGen);
    assert_eq!(spans[0].provider, None);
    assert!(spans.iter().all(|s| s.usage.is_none()));
}
