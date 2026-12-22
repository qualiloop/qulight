//! Mapping of one raw span (or a span-shaped log record) to a normalised [`Span`].

use std::sync::Arc;

use serde_json::Value as Json;

use crate::content::{
    message_from_json, messages_from_json, openinference_message, parts_from_content,
    tool_definitions_from_json,
};
use crate::detect::{self, Probe};
use crate::input::{RawEvent, RawSpan, StatusCode};
use crate::keys;
use crate::model::{
    Agent, Correlation, Cost, CostSource, Message, ObservationKind, Origin, Part, Role, Source,
    Span, Status, ToolCall, ToolDefinition, Usage, UsageRole,
};
use crate::pricing::PriceTable;
use crate::usage::{self, RawUsage};
use crate::value::Attributes;

/// Shared context of the spans of one resource and scope.
pub(crate) struct Context<'a> {
    pub resource: &'a Arc<Attributes>,
    pub scope_name: &'a str,
    pub prices: &'a PriceTable,
}

impl Context<'_> {
    pub(crate) fn service(&self) -> Option<String> {
        self.resource.first_text(&["service.name"])
    }
}

/// The requested model named in the request parameters (OpenInference
/// `llm.invocation_parameters`, a JSON object). A call that failed has no response and
/// OpenInference sets no model name on it, so this is the only place the model is.
fn invocation_model(a: &Attributes) -> Option<String> {
    a.first_json(keys::INVOCATION_PARAMETERS)?
        .get("model")?
        .as_str()
        .filter(|m| !m.trim().is_empty())
        .map(str::to_owned)
}

/// Normalises one raw span. `forced_kind` overrides classification (used for log events
/// whose meaning is fixed by the event name).
#[allow(
    clippy::too_many_lines,
    reason = "one flat pass over the record reads best"
)]
pub(crate) fn build(
    raw: RawSpan,
    ctx: &Context<'_>,
    origin: Origin,
    forced_kind: Option<ObservationKind>,
    forced_source: Option<Source>,
) -> Span {
    let a = &raw.attributes;
    let service = ctx.service();
    let source = forced_source.unwrap_or_else(|| {
        detect::detect(&Probe {
            scope: ctx.scope_name,
            service: service.as_deref(),
            name: &raw.name,
            attrs: a,
            resource: ctx.resource,
        })
    });
    let response_model = a.first_text(keys::RESPONSE_MODEL);
    let request_model = a
        .first_text(keys::REQUEST_MODEL)
        .or_else(|| response_model.clone())
        .or_else(|| invocation_model(a));
    let mut raw_usage = usage::from_attributes(a);
    add_vendor_usage(a, source, &mut raw_usage);
    let has_usage = raw_usage.input.is_some() || raw_usage.output.is_some();
    let (kind, operation_name) = match forced_kind {
        Some(k) => (k, operation_name(a)),
        None => classify(a, &raw.name, request_model.is_some() && has_usage),
    };
    let mut usage_role = if kind.is_model_call() {
        UsageRole::Billable
    } else {
        UsageRole::Aggregate
    };
    // Pydantic AI repeats run totals on agent spans under a separate prefix.
    if !has_usage && !kind.is_model_call() {
        raw_usage.fill_from(&usage::aggregated(a));
    }
    let usage = raw_usage.finish(
        detect::cache_convention(source),
        detect::reasoning_in_output(source),
    );
    if usage.is_none() {
        usage_role = if kind.is_model_call() {
            UsageRole::Billable
        } else {
            UsageRole::Aggregate
        };
    }

    let model_for_price = response_model.clone().or_else(|| request_model.clone());
    let provider = keys::PROVIDER
        .iter()
        .find_map(|k| {
            a.first_text(&[k])
                .and_then(|p| detect::normalise_provider(&p))
        })
        .or_else(|| detect::provider_from_llamaindex_class(ctx.scope_name, &raw.name))
        .or_else(|| {
            model_for_price
                .as_deref()
                .and_then(detect::provider_from_model)
                .map(str::to_owned)
        });

    let server_address = a.first_text(keys::SERVER_ADDRESS);

    let (session_key, session_id) = match a
        .first_text_with_key(keys::SESSION)
        .or_else(|| ctx.resource.first_text_with_key(keys::SESSION))
    {
        Some((k, v)) => (Some(k.to_owned()), Some(v)),
        None => (None, None),
    };
    let user_id = a
        .first_text(keys::USER)
        .or_else(|| ctx.resource.first_text(keys::USER));

    let agent = agent_of(a, kind, &raw.name);
    let correlation = Correlation {
        prompt_id: a.first_text(keys::PROMPT_ID),
        request_id: a.first_text(keys::REQUEST_ID),
        turn_id: a.first_text(keys::TURN_ID),
    };

    let mut input_value = a
        .first_json(keys::INPUT_VALUE)
        .or_else(|| suffix_value(a, ".input"));
    let output_value = a
        .first_json(keys::OUTPUT_VALUE)
        .or_else(|| suffix_value(a, ".output"));
    let (system, input, output) = messages(
        a,
        &raw.events,
        kind,
        input_value.as_ref(),
        output_value.as_ref(),
    );
    if input_value.is_none() && kind == ObservationKind::Chain {
        input_value = a.first_json(&["ai.prompt"]);
    }
    let tool_definitions = tool_definitions(a);
    let tool = (kind == ObservationKind::Tool)
        .then(|| tool_call(a, &raw.name, input_value.as_ref(), output_value.as_ref()));

    let mut finish_reasons = finish_reasons(a);
    if finish_reasons.is_empty() {
        finish_reasons = output
            .iter()
            .filter_map(|m| m.finish_reason.clone())
            .filter(|r| !r.trim().is_empty())
            .collect();
    }

    let cost = reported_cost(a).or_else(|| {
        let u = usage.as_ref()?;
        let model = model_for_price.as_deref()?;
        ctx.prices.cost_for(
            model,
            server_address.as_deref(),
            provider.as_deref(),
            u,
            raw.start_time_unix_nano,
        )
    });

    let error_type = a.first_text(keys::ERROR_TYPE).or_else(|| {
        (raw.status_code == StatusCode::Error)
            .then(|| a.first_text(&["error", "error.message"]))
            .flatten()
            .map(|_| "error".to_owned())
    });

    Span {
        parent_span_id: (!raw.parent_span_id.is_empty()).then(|| raw.parent_span_id.clone()),
        trace_id: raw.trace_id,
        span_id: raw.span_id,
        span_kind: raw.kind,
        start_unix_nano: raw.start_time_unix_nano,
        end_unix_nano: raw.end_time_unix_nano.max(raw.start_time_unix_nano),
        end_missing: raw.end_time_unix_nano == 0 && matches!(origin, Origin::Span),
        status: Status {
            code: raw.status_code,
            message: (!raw.status_message.is_empty()).then_some(raw.status_message),
        },
        error_type,
        origin,
        ids_synthesized: false,
        fragment: false,
        source,
        kind,
        operation_name,
        service_name: service,
        provider,
        server_address,
        request_model,
        response_model,
        session_id,
        session_key,
        user_id,
        agent,
        correlation,
        system,
        input,
        output,
        tool_definitions,
        tool,
        input_value,
        output_value,
        finish_reasons,
        time_to_first_token_ms: ttft_ms(a),
        usage,
        usage_role,
        cost,
        name: raw.name,
        attributes: raw.attributes,
        events: raw.events,
        links: raw.links,
        resource: Arc::clone(ctx.resource),
        scope_name: ctx.scope_name.to_owned(),
    }
}

/// Usage hidden in vendor-specific JSON attributes.
fn add_vendor_usage(a: &Attributes, source: Source, u: &mut RawUsage) {
    // Langfuse: free-form `usage_details` JSON, input excludes cached tokens.
    if let Some(d) = a.first_json(&["langfuse.observation.usage_details"]) {
        let mut lf = usage::from_json(&d);
        lf.implied = Some(crate::model::CacheConvention::Separate);
        if u.input.is_none() && u.output.is_none() {
            *u = lf;
        } else {
            u.fill_from(&lf);
        }
    }
    // Vercel AI SDK: cache counts in provider metadata (before v6 the only place for cache
    // writes). Before v6 the Anthropic provider reported input without cache tokens;
    // v6 added `ai.usage.inputTokenDetails.*` and switched to totals.
    if let Some(pm) = a.first_json(&["ai.response.providerMetadata"]) {
        let vm = usage::from_vercel_provider_metadata(&pm);
        let v6 = a.has_prefix("ai.usage.inputTokenDetails.");
        u.fill_from(&vm);
        if !v6 && pm.get("anthropic").is_some() && matches!(source, Source::VercelAiLegacy) {
            u.implied = Some(crate::model::CacheConvention::Separate);
        }
    }
    if let Some(r) = a.first_json(&["ai.response.usage", "gen_ai.usage.raw"]) {
        u.fill_from(&usage::from_json(&r));
    }
    // Logfire v1: the provider response, usage included.
    if let Some(r) = a
        .first_json(&["response_data"])
        .and_then(|r| r.get("usage").cloned())
    {
        u.fill_from(&usage::from_json(&r));
    }
}

fn operation_name(a: &Attributes) -> Option<String> {
    a.first_text(&[
        "gen_ai.operation.name",
        "openinference.span.kind",
        "langfuse.observation.type",
        "langsmith.span.kind",
        "mastra.span.type",
        "ai.operationId",
        "traceloop.span.kind",
        "llm.request.type",
    ])
}

/// Maps an operation or span-type name from any dialect to a kind.
pub(crate) fn op_kind(op: &str) -> Option<ObservationKind> {
    use ObservationKind as K;
    let op = op.trim().to_ascii_lowercase();
    Some(match op.as_str() {
        "chat" | "text_completion" | "completion" | "generate_content" | "generate" | "llm"
        | "llm_call" | "call_llm" | "model_inference" | "model_generation" | "generation"
        | "response" => K::Llm,
        "embeddings" | "embedding" | "embed" | "rag_embedding" => K::Embedding,
        "invoke_agent" | "create_agent" | "agent_call" | "agent" | "agent_run" => K::Agent,
        "invoke_workflow" | "workflow" | "workflow_run" | "invocation" | "crew" => K::Workflow,
        "execute_task"
        | "agent_step"
        | "model_step"
        | "step"
        | "invoke_node"
        | "task"
        | "execute_event_loop_cycle"
        | "execute_method"
        | "chain"
        | "prompt"
        | "parser"
        | "workflow_step" => K::Chain,
        "execute_tool" | "tool_call" | "tool" | "function" | "mcp_tool_call"
        | "provider_tool_call" => K::Tool,
        "handoff" => K::Handoff,
        "retrieval" | "retriever" | "retrieve" => K::Retrieval,
        "rerank" | "reranker" => K::Reranker,
        "guardrail" => K::Guardrail,
        "evaluator" | "evaluation" => K::Evaluator,
        "event" => K::Event,
        _ => return None,
    })
}

/// Classifies a span. Vendor kind keys first (they are the most precise), then the GenAI
/// operation name, then names and shapes.
fn classify(
    a: &Attributes,
    name: &str,
    model_with_usage: bool,
) -> (ObservationKind, Option<String>) {
    use ObservationKind as K;
    let op = operation_name(a);
    for key in [
        "langfuse.observation.type",
        "openinference.span.kind",
        "langsmith.span.kind",
        "gen_ai.operation.name",
        "mastra.span.type",
    ] {
        if let Some(k) = a.first_text(&[key]).as_deref().and_then(op_kind) {
            return (k, op);
        }
        if key == "langfuse.observation.type"
            && a.first_text(&[key])
                .is_some_and(|t| t.eq_ignore_ascii_case("span"))
        {
            return (K::Span, op);
        }
    }
    // Vercel AI SDK legacy shape.
    if let Some(id) = a.first_text(&["ai.operationId"]) {
        let k = if id.ends_with(".doGenerate") || id.ends_with(".doStream") {
            K::Llm
        } else if id.ends_with(".doEmbed") || id.ends_with(".doEmbedMany") {
            K::Embedding
        } else if id == "ai.toolCall" {
            K::Tool
        } else {
            K::Chain
        };
        return (k, op);
    }
    for key in ["traceloop.span.kind", "llm.request.type"] {
        if let Some(k) = a.first_text(&[key]).as_deref().and_then(op_kind) {
            return (k, op);
        }
    }
    // Claude Code beta trace spans.
    match name {
        "claude_code.llm_request" => return (K::Llm, op),
        "claude_code.interaction" => return (K::Agent, op),
        "claude_code.hook" => return (K::Chain, op),
        n if n.starts_with("claude_code.tool") => return (K::Tool, op),
        _ => {}
    }
    // Span names of the form `{operation} {target}` (OTel GenAI naming).
    let first = name.split([' ', '.']).next().unwrap_or_default();
    if let Some(k) = op_kind(first).filter(|_| name.contains(' ') || name == first) {
        return (k, op);
    }
    let lower = name.to_ascii_lowercase();
    if lower == "agent run" || lower.starts_with("agent run ") {
        return (K::Agent, op);
    }
    if lower.starts_with("running tool") {
        return (K::Tool, op);
    }
    if a.has("gen_ai.tool.name") || a.has("tool.name") || a.has("ai.toolCall.name") {
        return (K::Tool, op);
    }
    if model_with_usage {
        return (K::Llm, op);
    }
    (K::Span, op)
}

fn agent_of(a: &Attributes, kind: ObservationKind, span_name: &str) -> Option<Agent> {
    let mut agent = Agent {
        name: a.first_text(keys::AGENT_NAME),
        id: a.first_text(keys::AGENT_ID),
        parent_id: a.first_text(keys::PARENT_AGENT_ID),
    };
    if agent.name.is_none() && kind == ObservationKind::Agent {
        let derived = span_name
            .split_once(' ')
            .map_or(span_name, |(_, rest)| rest)
            .trim();
        if !derived.is_empty() && !derived.starts_with("claude_code.") {
            agent.name = Some(derived.to_owned());
        }
    }
    (agent.name.is_some() || agent.id.is_some() || agent.parent_id.is_some()).then_some(agent)
}

/// Value of a vendor key ending in `suffix` (`mastra.agent_run.input`).
fn suffix_value(a: &Attributes, suffix: &str) -> Option<Json> {
    a.iter()
        .find(|kv| {
            kv.key.starts_with("mastra.")
                && kv.key.ends_with(suffix)
                && !kv.key.starts_with("mastra.metadata.")
        })
        .map(|kv| kv.value.to_json_decoded())
}

fn json_array(v: Option<Json>) -> Option<Vec<Json>> {
    match v {
        Some(Json::Array(a)) => Some(a),
        Some(Json::Object(o)) => {
            // Unflattened arrays with holes become objects keyed by index.
            let mut items: Vec<(usize, Json)> = o
                .into_iter()
                .filter_map(|(k, v)| k.parse().ok().map(|i| (i, v)))
                .collect();
            items.sort_by_key(|(i, _)| *i);
            (!items.is_empty()).then(|| items.into_iter().map(|(_, v)| v).collect())
        }
        _ => None,
    }
}

fn decode_messages(v: &Json, role: &Role) -> Vec<Message> {
    match v {
        Json::String(s) if !s.trim().is_empty() => vec![Message::text(role.clone(), s.clone())],
        Json::String(_) | Json::Null => Vec::new(),
        other => messages_from_json(other, role),
    }
}

fn first_messages(a: &Attributes, keys: &[&str], role: &Role) -> Vec<Message> {
    keys.iter()
        .filter_map(|k| a.get(k))
        .map(|v| decode_messages(&v.to_json_decoded(), role))
        .find(|m| !m.is_empty())
        .unwrap_or_default()
}

/// Messages of one span from every place a source may put them.
fn messages(
    a: &Attributes,
    events: &[RawEvent],
    kind: ObservationKind,
    input_value: Option<&Json>,
    output_value: Option<&Json>,
) -> (Vec<Part>, Vec<Message>, Vec<Message>) {
    let mut system: Vec<Part> = a
        .first_json(&["gen_ai.system_instructions"])
        .map_or_default(|j| parts_from_content(&j));

    // 1. GenAI semconv (structured or JSON string), Vercel, Logfire v1, ADK, 1.26 and
    //    LangSmith whole-content keys.
    let mut input = first_messages(
        a,
        &[
            "gen_ai.input.messages",
            "ai.prompt.messages",
            "request_data",
            "gcp.vertex.agent.llm_request",
        ],
        &Role::User,
    );
    let mut output = first_messages(
        a,
        &[
            "gen_ai.output.messages",
            "response_data",
            "gcp.vertex.agent.llm_response",
        ],
        &Role::Assistant,
    );

    // 2. OpenInference flattened messages.
    if input.is_empty()
        && let Some(items) = json_array(a.unflatten("llm.input_messages"))
    {
        input = items
            .iter()
            .filter_map(|m| message_from_json(&openinference_message(m), &Role::User))
            .collect();
    }
    if output.is_empty()
        && let Some(items) = json_array(a.unflatten("llm.output_messages"))
    {
        output = items
            .iter()
            .filter_map(|m| message_from_json(&openinference_message(m), &Role::Assistant))
            .collect();
    }

    // 3. OpenLLMetry legacy flattened `gen_ai.prompt.{i}.*` / `gen_ai.completion.{i}.*`.
    if input.is_empty()
        && let Some(items) = json_array(a.unflatten("gen_ai.prompt"))
    {
        input = messages_from_json(&Json::Array(items), &Role::User);
    }
    if output.is_empty()
        && let Some(items) = json_array(a.unflatten("gen_ai.completion"))
    {
        output = messages_from_json(&Json::Array(items), &Role::Assistant);
    }

    // 4. Whole-content keys: v1.26 `gen_ai.prompt` text, LangSmith JSON, Vercel root
    //    `ai.prompt`.
    if input.is_empty() {
        input = first_messages(a, &["gen_ai.prompt", "ai.prompt"], &Role::User);
    }
    if output.is_empty() {
        output = first_messages(a, &["gen_ai.completion"], &Role::Assistant);
    }

    // 5. Vercel response keys.
    if output.is_empty() {
        output = vercel_output(a);
    }

    // 6. Span events: content events, per-message events, operation details.
    if input.is_empty() || output.is_empty() {
        let (ein, eout, esys) = event_messages(events);
        if input.is_empty() {
            input = ein;
        }
        if output.is_empty() {
            output = eout;
        }
        if system.is_empty() {
            system = esys;
        }
    }

    // 7. Pydantic AI agent spans carry the whole run.
    if input.is_empty() && kind == ObservationKind::Agent {
        input = first_messages(
            a,
            &["pydantic_ai.all_messages", "all_messages_events"],
            &Role::User,
        );
    }

    // 8. Model spans whose content is only in free-form input/output (OpenInference
    //    `input.value`, Langfuse observation input).
    if kind.is_model_call() {
        if input.is_empty()
            && let Some(v) = input_value.filter(|v| v.is_object() || v.is_array())
        {
            input = messages_from_json(v, &Role::User);
        }
        if output.is_empty()
            && let Some(v) = output_value.filter(|v| v.is_object() || v.is_array())
        {
            output = messages_from_json(v, &Role::Assistant);
        }
    }

    // One place for system instructions: move system messages out of the input.
    if input.iter().any(|m| m.role == Role::System) {
        let (sys, rest): (Vec<Message>, Vec<Message>) =
            input.into_iter().partition(|m| m.role == Role::System);
        input = rest;
        for m in sys {
            system.extend(m.parts);
        }
    }
    (system, input, output)
}

fn vercel_output(a: &Attributes) -> Vec<Message> {
    let text = a.first_text(&["ai.response.text"]);
    let calls = a.first_json(&["ai.response.toolCalls"]);
    let reasoning = a.first_text(&["ai.response.reasoning", "ai.response.reasoningText"]);
    if text.is_none() && calls.is_none() && reasoning.is_none() {
        return Vec::new();
    }
    let mut parts = Vec::new();
    if let Some(r) = reasoning.filter(|r| !r.is_empty()) {
        parts.push(Part::Reasoning(r));
    }
    if let Some(t) = text.filter(|t| !t.is_empty()) {
        parts.push(Part::Text(t));
    }
    if let Some(Json::Array(calls)) = calls {
        for c in calls {
            let get = |k: &str| c.get(k).and_then(Json::as_str).map(str::to_owned);
            if let Some(name) = get("toolName").or_else(|| get("name")) {
                parts.push(Part::ToolCall {
                    id: get("toolCallId").or_else(|| get("id")),
                    name,
                    arguments: c
                        .get("args")
                        .or_else(|| c.get("input"))
                        .map_or(Json::Null, crate::content::args_value),
                });
            }
        }
    }
    vec![Message {
        role: Role::Assistant,
        parts,
        name: None,
        finish_reason: a.first_text(&["ai.response.finishReason"]),
    }]
}

/// The role a per-message event name stands for, and whether it is output.
pub(crate) fn event_role(name: &str) -> Option<(Role, bool)> {
    Some(match name {
        "gen_ai.system.message" => (Role::System, false),
        "gen_ai.user.message" => (Role::User, false),
        "gen_ai.assistant.message" => (Role::Assistant, false),
        "gen_ai.tool.message" => (Role::Tool, false),
        "gen_ai.choice" => (Role::Assistant, true),
        _ => return None,
    })
}

/// Builds a message from a per-message event's content (`content`, `message` or body).
pub(crate) fn event_message(role: &Role, value: &Json, attrs: &Attributes) -> Option<Message> {
    let value = match value {
        Json::String(s) => crate::value::decode_json_text(s).unwrap_or_else(|| value.clone()),
        other => other.clone(),
    };
    let mut msg = match &value {
        Json::Object(o)
            if o.contains_key("role")
                || o.contains_key("content")
                || o.contains_key("message")
                || o.contains_key("tool_calls") =>
        {
            // `gen_ai.choice` bodies nest the message under `message`, with `tool_calls`
            // inside it or beside it depending on the producer.
            let mut merged = o
                .get("message")
                .and_then(Json::as_object)
                .cloned()
                .unwrap_or_default();
            for key in ["role", "content", "tool_calls", "name", "id"] {
                if let Some(v) = o.get(key)
                    && !merged.contains_key(key)
                {
                    merged.insert(key.to_owned(), v.clone());
                }
            }
            message_from_json(&Json::Object(merged), role)?
        }
        Json::Null => return None,
        other => {
            let parts = parts_from_content(other);
            if parts.is_empty() {
                return None;
            }
            Message {
                role: role.clone(),
                parts,
                name: None,
                finish_reason: None,
            }
        }
    };
    if msg.finish_reason.is_none() {
        msg.finish_reason = attrs.first_text(&["finish_reason"]).or_else(|| {
            value
                .get("finish_reason")
                .and_then(Json::as_str)
                .map(str::to_owned)
        });
    }
    if *role == Role::Tool
        && let Some(id) = attrs.first_text(&["id", "tool_call_id"])
    {
        for p in &mut msg.parts {
            if let Part::ToolResult { id: pid @ None, .. } = p {
                *pid = Some(id.clone());
            }
        }
        if !msg
            .parts
            .iter()
            .any(|p| matches!(p, Part::ToolResult { .. }))
        {
            let response = Json::Array(
                msg.parts
                    .iter()
                    .map(|p| match p {
                        Part::Text(t) => Json::String(t.clone()),
                        _ => Json::Null,
                    })
                    .collect(),
            );
            msg.parts = vec![Part::ToolResult {
                id: Some(id),
                response,
                is_error: false,
            }];
        }
    }
    Some(msg)
}

fn event_messages(events: &[RawEvent]) -> (Vec<Message>, Vec<Message>, Vec<Part>) {
    let mut input = Vec::new();
    let mut output = Vec::new();
    let mut system = Vec::new();
    for e in events {
        let a = &e.attributes;
        match e.name.as_str() {
            "gen_ai.content.prompt" => {
                if let Some(v) = a.get("gen_ai.prompt") {
                    input.extend(decode_messages(&v.to_json_decoded(), &Role::User));
                }
            }
            "gen_ai.content.completion" => {
                if let Some(v) = a.get("gen_ai.completion") {
                    output.extend(decode_messages(&v.to_json_decoded(), &Role::Assistant));
                }
            }
            "gen_ai.client.inference.operation.details" => {
                let (_, i, o) = messages(a, &[], ObservationKind::Llm, None, None);
                input.extend(i);
                output.extend(o);
                if let Some(s) = a.first_json(&["gen_ai.system_instructions"]) {
                    system.extend(parts_from_content(&s));
                }
            }
            name => {
                if let Some((role, is_output)) = event_role(name) {
                    let v = a
                        .first_json(&["content", "message", "body"])
                        .unwrap_or(Json::Null);
                    if let Some(m) = event_message(&role, &v, a) {
                        if is_output {
                            output.push(m);
                        } else {
                            input.push(m);
                        }
                    }
                }
            }
        }
    }
    (input, output, system)
}

fn tool_definitions(a: &Attributes) -> Vec<ToolDefinition> {
    if let Some(j) = a.first_json(&["gen_ai.tool.definitions", "ai.prompt.tools", "llm.tools"]) {
        let t = tool_definitions_from_json(&j);
        if !t.is_empty() {
            return t;
        }
    }
    if let Some(items) = json_array(a.unflatten("llm.tools")) {
        let t: Vec<ToolDefinition> = items
            .iter()
            .flat_map(|it| {
                let schema = it
                    .pointer("/tool/json_schema")
                    .or_else(|| it.get("json_schema"))
                    .unwrap_or(it);
                tool_definitions_from_json(schema)
            })
            .collect();
        if !t.is_empty() {
            return t;
        }
    }
    if let Some(items) = json_array(a.unflatten("llm.request.functions")) {
        return tool_definitions_from_json(&Json::Array(items));
    }
    for key in ["request_data", "gcp.vertex.agent.llm_request"] {
        if let Some(j) = a.first_json(&[key]) {
            let probe = j
                .get("config")
                .filter(|c| c.get("tools").is_some())
                .unwrap_or(&j);
            if probe.get("tools").is_some() {
                return tool_definitions_from_json(probe);
            }
        }
    }
    Vec::new()
}

fn tool_call(
    a: &Attributes,
    span_name: &str,
    input_value: Option<&Json>,
    output_value: Option<&Json>,
) -> ToolCall {
    let name = a.first_text(keys::TOOL_NAME).or_else(|| {
        span_name
            .split_once(' ')
            .map(|(_, rest)| rest.trim().to_owned())
            .filter(|s| !s.is_empty())
    });
    ToolCall {
        name,
        id: a.first_text(keys::TOOL_CALL_ID),
        arguments: a
            .first_json(keys::TOOL_ARGUMENTS)
            .or_else(|| input_value.cloned()),
        result: a
            .first_json(keys::TOOL_RESULT)
            .or_else(|| output_value.cloned()),
        success: a.first_bool(keys::TOOL_SUCCESS),
    }
}

fn finish_reasons(a: &Attributes) -> Vec<String> {
    match a.first_json(keys::FINISH_REASONS) {
        Some(Json::Array(items)) => items
            .iter()
            .filter_map(|v| match v {
                // LangChain streams send "" when the provider gave no reason.
                Json::String(s) if s.trim().is_empty() => None,
                Json::String(s) => Some(s.clone()),
                Json::Null => None,
                other => Some(other.to_string()),
            })
            .collect(),
        Some(Json::String(s)) if !s.is_empty() => vec![s],
        _ => Vec::new(),
    }
}

fn ttft_ms(a: &Attributes) -> Option<f64> {
    a.first_f64(&[
        "ai.response.msToFirstChunk",
        "ai.stream.msToFirstChunk",
        "ttft_ms",
        "opencode.llm.first_output_ms",
    ])
    .or_else(|| {
        a.first_f64(&[
            "gen_ai.response.time_to_first_chunk",
            "gen_ai.client.operation.time_to_first_chunk",
            "gen_ai.server.time_to_first_token",
        ])
        .map(|s| s * 1000.0)
    })
}

/// Cost the source sent, if any.
pub(crate) fn reported_cost(a: &Attributes) -> Option<Cost> {
    let key = "langfuse.observation.cost_details";
    if let Some(Json::Object(d)) = a.first_json(&[key]) {
        let n = |k: &str| d.get(k).and_then(Json::as_f64);
        let total = n("total")
            .or_else(|| {
                let s: f64 = d.values().filter_map(Json::as_f64).sum();
                (!d.is_empty()).then_some(s)
            })
            .filter(|t| t.is_finite());
        if let Some(total) = total {
            return Some(Cost {
                rates: None,
                total_usd: total,
                input_usd: n("input"),
                output_usd: n("output"),
                cache_read_usd: n("cache_read_input_tokens").or_else(|| n("input_cached_tokens")),
                cache_write_usd: n("cache_creation_input_tokens"),
                source: CostSource::Reported(key.to_owned()),
            });
        }
    }
    let prompt = a.first_f64(&["llm.cost.prompt"]);
    let completion = a.first_f64(&["llm.cost.completion"]);
    let (key, total) = match a.first_text_with_key(keys::COST_TOTAL) {
        Some((k, _)) => (k.to_owned(), a.first_f64(&[k])?),
        None => match (prompt, completion) {
            (None, None) => return None,
            (p, c) => (
                "llm.cost.prompt".to_owned(),
                p.unwrap_or(0.0) + c.unwrap_or(0.0),
            ),
        },
    };
    if !total.is_finite() {
        return None;
    }
    Some(Cost {
        rates: None,
        total_usd: total,
        input_usd: a.first_f64(&["llm.cost.prompt_details.input"]).or(prompt),
        output_usd: completion,
        cache_read_usd: a.first_f64(&["llm.cost.prompt_details.cache_read"]),
        cache_write_usd: a.first_f64(&["llm.cost.prompt_details.cache_write"]),
        source: CostSource::Reported(key),
    })
}

/// Recomputes cost from usage when the source sent none (after usage changed).
pub(crate) fn refresh_cost(span: &mut Span, prices: &PriceTable) {
    if matches!(
        span.cost,
        Some(Cost {
            source: CostSource::Reported(_),
            ..
        })
    ) {
        return;
    }
    span.cost = span.usage.as_ref().and_then(|u: &Usage| {
        let model = span
            .response_model
            .as_deref()
            .or(span.request_model.as_deref())?;
        prices.cost_for(
            model,
            span.server_address.as_deref(),
            span.provider.as_deref(),
            u,
            span.start_unix_nano,
        )
    });
}
