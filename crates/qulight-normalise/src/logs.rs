//! OTLP log records (events) to spans.
//!
//! Coding agents (Claude Code, Codex, Gemini CLI, Cursor, Cline) and the GenAI semconv
//! event shapes put model calls, tool runs and content in log records. Each record becomes
//! a [`Span`] with `origin = LogRecord(name)`, through the same attribute mapping as spans;
//! the event name then fixes the kind and where content sits.
//!
//! Ids: a record inside a trace keeps its trace id; it gets its own span id with the
//! active span as parent, except content events (`operation.details`, per-message events),
//! which keep the active span's id and are marked `fragment` so they merge into it. Records
//! without trace context get ids derived from the session and prompt (or turn) id, so the
//! events of one prompt land in one trace (`ids_synthesized = true`).

use std::sync::Arc;

use serde_json::Value as Json;

use crate::content::{messages_from_json, tool_definitions_from_json};
use crate::detect::{self, Probe};
use crate::input::{RawLogRecord, RawSpan, SpanKind, StatusCode};
use crate::keys;
use crate::model::{
    Cost, CostSource, Message, ObservationKind as K, Origin, Role, Source, Span, ToolCall,
    UsageRole,
};
use crate::span::{self, Context};
use crate::util::{ms_to_ns, parse_rfc3339, synth_span_id, synth_trace_id};
use crate::value::{AnyValue, Attributes};

/// Full event name of a record.
pub(crate) fn event_name(r: &RawLogRecord, source: Source) -> String {
    let body = r
        .body
        .as_ref()
        .and_then(AnyValue::as_str)
        .map(str::trim)
        .filter(|b| !b.is_empty() && !b.contains(char::is_whitespace));
    let attr = r.attributes.first_text(&["event.name", "event"]);
    let name = if r.event_name.is_empty() {
        match (attr, body) {
            // Claude Code: `event.name` = `api_request`, body = `claude_code.api_request`.
            (Some(a), Some(b)) if b.ends_with(&format!(".{a}")) => b.to_owned(),
            (Some(a), _) => a,
            (None, Some(b)) => b.to_owned(),
            (None, None) => String::new(),
        }
    } else {
        r.event_name.clone()
    };
    if name.contains('.') || name.is_empty() {
        return name;
    }
    match source {
        Source::ClaudeCode => format!("claude_code.{name}"),
        Source::Cursor => format!("cursor.{name}"),
        _ => name,
    }
}

/// What an event stands for.
struct Plan {
    kind: K,
    role: Option<UsageRole>,
    /// Keep the active span's ids and mark as fragment.
    fragment: bool,
    /// Do not read usage from this record (it repeats another record's usage).
    no_usage: bool,
}

fn plan(name: &str, a: &Attributes, source: Source, in_trace: bool) -> Plan {
    let p = |kind, role| Plan {
        kind,
        role,
        fragment: false,
        no_usage: false,
    };
    let short = name.rsplit_once('.').map_or(name, |(_, s)| s);
    match name {
        "gen_ai.client.inference.operation.details" => Plan {
            kind: K::Llm,
            // Gemini CLI also sends `gemini_cli.api_response` for the same call.
            role: matches!(source, Source::GeminiCli).then_some(UsageRole::Duplicate),
            fragment: in_trace,
            no_usage: false,
        },
        n if span::event_role(n).is_some() => Plan {
            kind: if in_trace { K::Llm } else { K::Event },
            role: None,
            fragment: in_trace,
            no_usage: true,
        },
        "claude_code.api_request"
        | "gemini_cli.api_response"
        | "task.tokens"
        | "claude_code.api_error"
        | "claude_code.api_refusal"
        | "claude_code.api_retries_exhausted"
        | "gemini_cli.api_error" => p(K::Llm, None),
        "codex.sse_event" => {
            if a.first_text(&["event.kind"]).as_deref() == Some("response.completed") {
                p(K::Llm, None)
            } else {
                Plan {
                    no_usage: true,
                    ..p(K::Event, None)
                }
            }
        }
        "claude_code.tool_result"
        | "codex.tool_result"
        | "gemini_cli.tool_call"
        | "task.tool_used" => p(K::Tool, None),
        "claude_code.subagent_completed"
        | "gemini_cli.agent.finish"
        | "task.subagent_completed" => Plan {
            no_usage: true,
            ..p(K::Agent, None)
        },
        "codex.turn_cost" => p(K::Event, Some(UsageRole::Aggregate)),
        "task.conversation_turn" | "claude_code.api_response_body" => Plan {
            no_usage: true,
            ..p(K::Event, Some(UsageRole::Duplicate))
        },
        _ if source == Source::Cursor
            && (short == "request" && name.ends_with("api.request") || short == "api_request") =>
        {
            p(K::Llm, None)
        }
        _ => Plan {
            no_usage: true,
            ..p(K::Event, None)
        },
    }
}

fn time_of(r: &RawLogRecord) -> u64 {
    if r.time_unix_nano > 0 {
        return r.time_unix_nano;
    }
    if r.observed_time_unix_nano > 0 {
        return r.observed_time_unix_nano;
    }
    r.attributes
        .first_text(&["event.timestamp", "timestamp"])
        .and_then(|t| parse_rfc3339(&t))
        .unwrap_or(0)
}

fn body_json(r: &RawLogRecord) -> Json {
    r.body
        .as_ref()
        .map_or(Json::Null, AnyValue::to_json_decoded)
}

fn text_attr(a: &Attributes, keys: &[&str]) -> Option<Json> {
    a.first_json(keys)
}

/// Normalises one log record.
#[allow(
    clippy::too_many_lines,
    reason = "one flat pass over the record reads best"
)]
pub(crate) fn build(r: &RawLogRecord, ctx: &Context<'_>) -> Span {
    let service = ctx.service();
    let pre_source = detect::detect(&Probe {
        scope: ctx.scope_name,
        service: service.as_deref(),
        name: "",
        attrs: &r.attributes,
        resource: ctx.resource,
    });
    let name = event_name(r, pre_source);
    let a = &r.attributes;
    let in_trace = !r.trace_id.is_empty() && !r.span_id.is_empty();
    let plan = plan(&name, a, pre_source, in_trace);
    let time = time_of(r);
    let duration_ns = a.first_f64(keys::DURATION_MS).map_or(0, ms_to_ns);
    let start = time.saturating_sub(duration_ns);

    let session = a
        .first_text(keys::SESSION)
        .or_else(|| ctx.resource.first_text(keys::SESSION))
        .unwrap_or_default();
    let group = a
        .first_text(keys::PROMPT_ID)
        .or_else(|| a.first_text(keys::TURN_ID))
        .unwrap_or_default();
    let identity = [
        a.first_text(&["cursor.event.id", "event.sequence", "message.uuid"])
            .unwrap_or_default(),
        a.first_text(keys::REQUEST_ID).unwrap_or_default(),
        a.first_text(keys::TOOL_CALL_ID).unwrap_or_default(),
        time.to_string(),
        name.clone(),
    ];
    let ids = identity.iter().map(String::as_str).collect::<Vec<_>>();
    let mut synthesized = false;
    let trace_id = if r.trace_id.is_empty() {
        synthesized = true;
        if session.is_empty() && group.is_empty() {
            synth_trace_id(&ids)
        } else {
            synth_trace_id(&[&session, &group])
        }
    } else {
        r.trace_id.clone()
    };
    let (span_id, parent) = if plan.fragment {
        (r.span_id.clone(), String::new())
    } else {
        synthesized = true;
        (synth_span_id(&ids), r.span_id.clone())
    };

    let mut attributes = r.attributes.clone();
    if plan.no_usage {
        attributes = strip_usage(&attributes);
    }
    let failed = matches!(a.first_bool(keys::TOOL_SUCCESS), Some(false))
        || name.ends_with("api_error")
        || name.ends_with("api_refusal")
        || name.ends_with("api_retries_exhausted");
    let raw = RawSpan {
        trace_id,
        span_id,
        parent_span_id: parent,
        name: name.clone(),
        kind: SpanKind::Internal,
        start_time_unix_nano: start,
        end_time_unix_nano: time,
        attributes,
        events: Vec::new(),
        links: Vec::new(),
        status_code: if failed {
            StatusCode::Error
        } else {
            StatusCode::Unset
        },
        status_message: if failed {
            a.first_text(&["error", "error.message"])
                .unwrap_or_default()
        } else {
            String::new()
        },
    };
    let mut s = span::build(
        raw,
        ctx,
        Origin::LogRecord(name.clone()),
        Some(plan.kind),
        Some(pre_source),
    );
    // `build` received usage-free attributes when the event repeats usage; keep the
    // record's attributes whole.
    s.attributes = r.attributes.clone();
    s.ids_synthesized = synthesized;
    s.fragment = plan.fragment;
    if let Some(role) = plan.role {
        s.usage_role = role;
    }
    if failed {
        s.error_type = a
            .first_text(keys::ERROR_TYPE)
            .or_else(|| a.first_text(&["status_code", "http.response.status_code"]))
            .or_else(|| s.error_type.take())
            .or_else(|| Some("error".to_owned()));
    }
    if s.request_model.is_none() {
        s.request_model = a.first_text(&["model_name"]);
    }
    fill_content(&mut s, r, &name);
    if name == "task.tokens"
        && let Some(cost) = a.first_f64(&["cost"])
    {
        s.cost = Some(Cost {
            rates: None,
            total_usd: cost,
            input_usd: None,
            output_usd: None,
            cache_read_usd: None,
            cache_write_usd: None,
            source: CostSource::Reported("cost".to_owned()),
        });
    }
    if s.provider.is_none() {
        s.provider = s
            .request_model
            .as_deref()
            .and_then(detect::provider_from_model)
            .map(str::to_owned);
    }
    if s.server_address.is_none() {
        s.server_address = a.first_text(keys::SERVER_ADDRESS);
    }
    span::refresh_cost(&mut s, ctx.prices);
    s
}

fn strip_usage(a: &Attributes) -> Attributes {
    let usage_keys: Vec<&str> = [
        keys::INPUT_TOKENS,
        keys::OUTPUT_TOKENS,
        keys::CACHE_READ_TOKENS,
        keys::CACHE_WRITE_TOKENS,
        keys::CACHE_WRITE_SHORT_TOKENS,
        keys::CACHE_WRITE_LONG_TOKENS,
        keys::REASONING_TOKENS,
        keys::TOTAL_TOKENS,
        keys::COST_TOTAL,
    ]
    .concat();
    Attributes(
        a.iter()
            .filter(|kv| !usage_keys.contains(&kv.key.as_str()))
            .cloned()
            .collect(),
    )
}

fn text_message(role: Role, v: Option<Json>) -> Vec<Message> {
    match v {
        Some(Json::String(t)) if !t.is_empty() => vec![Message::text(role, t)],
        Some(j @ (Json::Object(_) | Json::Array(_))) => messages_from_json(&j, &role),
        _ => Vec::new(),
    }
}

/// Puts event content where it belongs.
fn fill_content(s: &mut Span, r: &RawLogRecord, name: &str) {
    let a = &r.attributes;
    let body = body_json(r);
    if let Some((role, is_output)) = span::event_role(name) {
        if let Some(m) = span::event_message(&role, &body, a) {
            if role == Role::System {
                s.system.extend(m.parts);
            } else if is_output {
                s.output.push(m);
            } else {
                s.input.push(m);
            }
        }
        return;
    }
    let short = name.rsplit_once('.').map_or(name, |(_, x)| x);
    match name {
        "claude_code.user_prompt" | "codex.user_prompt" | "gemini_cli.user_prompt" => {
            s.input = text_message(Role::User, text_attr(a, &["prompt", "prompt_text"]));
        }
        "claude_code.assistant_response" | "codex.agent_response" => {
            s.output = text_message(Role::Assistant, text_attr(a, &["response"]));
        }
        "claude_code.api_request_body" => {
            if let Some(b) =
                text_attr(a, &["body"]).or_else(|| Some(body.clone()).filter(Json::is_object))
            {
                s.input = messages_from_json(&b, &Role::User);
                move_system(s);
                s.tool_definitions = tool_definitions_from_json(&b);
                if s.request_model.is_none() {
                    s.request_model = b.get("model").and_then(Json::as_str).map(str::to_owned);
                }
            }
        }
        "claude_code.api_response_body" => {
            if let Some(b) =
                text_attr(a, &["body"]).or_else(|| Some(body.clone()).filter(Json::is_object))
            {
                s.output = messages_from_json(&b, &Role::Assistant);
                if s.response_model.is_none() {
                    s.response_model = b.get("model").and_then(Json::as_str).map(str::to_owned);
                }
            }
        }
        "gemini_cli.api_request" => {
            s.input = text_message(Role::User, text_attr(a, &["request_text"]));
        }
        "gemini_cli.api_response" => {
            if s.output.is_empty() {
                s.output = text_message(Role::Assistant, text_attr(a, &["response_text"]));
            }
        }
        _ if s.source == Source::Cursor && short == "user_message" => {
            s.input = text_message(Role::User, Some(body));
        }
        _ if s.source == Source::Cursor && short == "assistant_message" => {
            s.output = text_message(Role::Assistant, Some(body));
        }
        _ => {}
    }
    if s.kind == K::Tool {
        let tool = s.tool.get_or_insert_with(ToolCall::default);
        if tool.name.is_none() {
            tool.name = a.first_text(keys::TOOL_NAME);
        }
        if tool.result.is_none() {
            tool.result = a.first_json(&["output", "tool_output", "result"]);
        }
    }
    if s.kind == K::Agent {
        let agent = s.agent.get_or_insert_with(Default::default);
        if agent.name.is_none() {
            agent.name = a.first_text(&["agent_type", "agent_name", "subagent_id"]);
        }
    }
}

fn move_system(s: &mut Span) {
    let (sys, rest): (Vec<Message>, Vec<Message>) = std::mem::take(&mut s.input)
        .into_iter()
        .partition(|m| m.role == Role::System);
    s.input = rest;
    for m in sys {
        s.system.extend(m.parts);
    }
}

/// Normalises every record of a batch.
pub(crate) fn build_all(
    batch: crate::input::LogBatch,
    prices: &crate::pricing::PriceTable,
) -> Vec<Span> {
    let mut out = Vec::new();
    for rl in batch.resource_logs {
        let resource = Arc::new(rl.resource);
        for sl in rl.scope_logs {
            let ctx = Context {
                resource: &resource,
                scope_name: &sl.scope.name,
                prices,
            };
            for r in sl.log_records {
                out.push(build(&r, &ctx));
            }
        }
    }
    out
}
