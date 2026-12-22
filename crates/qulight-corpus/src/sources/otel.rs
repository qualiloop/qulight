//! OpenTelemetry GenAI semantic conventions, four generations.

use std::collections::BTreeMap;

use serde_json::{Value as J, json};

use super::{
    Node, Opts, Rendered, Source, TurnSpans, emit_logs, emit_traces, named_event, openai_messages,
    otel_msg_json, otel_msgs_any, otel_msgs_json, otel_system_json, otel_tool_defs_json,
    result_text, service_resource, walk,
};
use crate::emit::{Bundle, Payload};
use crate::expected::Caps;
use crate::model::{LlmCall, Message, Part, Provider, Role, Session, ToolExec};
use crate::otlp::build::{
    Attrs, DURATION_BOUNDS, LogB, SpanB, TOKEN_BOUNDS, from_json, histogram_metric,
    histogram_point, kv, metrics_request, point_int, s, scope, sum_metric,
};
use crate::otlp::{KeyValue, LogRecord, Metric, severity, span_kind, temporality};
use crate::time::{NS_PER_MS, NS_PER_S};

/// Which generation a renderer writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gen {
    V010,
    V137,
    V128,
    V126,
}

/// `gen_ai.operation.name` of an inference call.
#[must_use]
pub fn op_name(c: &LlmCall) -> &'static str {
    if c.provider == Provider::Gemini {
        "generate_content"
    } else {
        "chat"
    }
}

fn instr_scope(gv: Gen, p: Provider) -> crate::otlp::InstrumentationScope {
    let short = match p {
        Provider::Anthropic => "anthropic",
        Provider::Gemini => "google_genai",
        Provider::Bedrock => "botocore",
        _ => "openai",
    };
    match gv {
        Gen::V010 => scope(
            &format!("opentelemetry.instrumentation.genai.{short}"),
            "0.1.0",
        ),
        Gen::V137 => scope(
            &format!("opentelemetry.instrumentation.{short}_v2"),
            "2.3b0",
        ),
        Gen::V128 => scope(
            &format!("opentelemetry.instrumentation.{short}_v2"),
            "2.1b0",
        ),
        Gen::V126 => scope(&format!("opentelemetry.instrumentation.{short}"), "0.30b0"),
    }
}

pub(super) fn render(src: Source, sessions: &[Session], opts: &Opts) -> Rendered {
    let gv = match src {
        Source::OtelGenAi137 => Gen::V137,
        Source::OtelGenAi128 => Gen::V128,
        Source::OtelGenAi126 => Gen::V126,
        _ => Gen::V010,
    };
    let event_only = src == Source::OtelGenAiEventOnly;
    let provider = sessions
        .first()
        .and_then(|s| s.llm_calls().first().map(|c| c.provider))
        .unwrap_or(Provider::OpenAi);
    let sc = instr_scope(gv, provider);
    let app = sessions.first().map_or("genai-app", |s| s.app.as_str());
    let resource = service_resource(app, &[("deployment.environment.name", "production")]);
    let mut turns_spans: Vec<TurnSpans> = Vec::new();
    let mut turns_logs: Vec<Vec<LogRecord>> = Vec::new();
    let span_content = opts.content && !event_only;
    for sess in sessions {
        for turn in &sess.turns {
            let mut spans = Vec::new();
            let mut logs = Vec::new();
            walk(&turn.root, &[], &mut |node, parent| match node {
                Node::Agent(run, _) => {
                    if !run.is_agent || gv == Gen::V126 {
                        return None;
                    }
                    let mut a = Attrs::new();
                    a.str("gen_ai.operation.name", "invoke_agent")
                        .str("gen_ai.agent.name", &run.name)
                        .str("gen_ai.conversation.id", &sess.conversation_id);
                    if gv == Gen::V128 {
                        a.str("gen_ai.system", provider.legacy_system());
                    } else {
                        a.str("gen_ai.provider.name", provider.otel_name());
                    }
                    a.str("gen_ai.request.model", &run.model);
                    let u = run.usage();
                    a.int("gen_ai.usage.input_tokens", u.input)
                        .int("gen_ai.usage.output_tokens", u.output);
                    let sp = SpanB::new(
                        &run.ids.trace_id,
                        &run.ids.span_id,
                        parent,
                        &format!("invoke_agent {}", run.name),
                        span_kind::INTERNAL,
                    )
                    .time(run.start_ns, run.end_ns)
                    .attrs(a.done())
                    .build();
                    spans.push((0, sp));
                    Some(run.ids.span_id.clone())
                }
                Node::Llm(c) => {
                    let (sp, mut lg) =
                        llm_span(gv, c, sess, parent, span_content, event_only, opts);
                    spans.push((0, sp));
                    logs.append(&mut lg);
                    Some(c.ids.span_id.clone())
                }
                Node::Tool(t) => {
                    if gv == Gen::V126 {
                        return None;
                    }
                    spans.push((0, tool_span(gv, t, parent, opts.content)));
                    Some(t.ids.span_id.clone())
                }
                Node::Handoff(h) => {
                    if gv == Gen::V126 || gv == Gen::V128 {
                        return None;
                    }
                    let mut a = Attrs::new();
                    a.str("gen_ai.operation.name", "execute_tool")
                        .str("gen_ai.tool.name", format!("transfer_to_{}", h.to))
                        .str("gen_ai.tool.type", "function")
                        .str("gen_ai.transfer.mode", "pass_control")
                        .str("gen_ai.transfer.target.name", &h.to)
                        .str("gen_ai.agent.name", &h.from);
                    let sp = SpanB::new(
                        &h.ids.trace_id,
                        &h.ids.span_id,
                        parent,
                        &format!("execute_tool transfer_to_{}", h.to),
                        span_kind::INTERNAL,
                    )
                    .time(h.at_ns, h.at_ns + NS_PER_MS)
                    .attrs(a.done())
                    .build();
                    spans.push((0, sp));
                    None
                }
                Node::Guardrail(_) => None,
            });
            turns_spans.push(spans);
            turns_logs.push(logs);
        }
    }
    let mut bundle = Bundle::default();
    emit_traces(
        &mut bundle,
        opts,
        "traces",
        &resource,
        std::slice::from_ref(&sc),
        turns_spans,
    );
    emit_logs(&mut bundle, opts, "logs", &resource, &sc, turns_logs);
    let metrics = match gv {
        Gen::V010 => genai_metrics(sessions, MetricGen::V010),
        Gen::V137 | Gen::V128 => genai_metrics(
            sessions,
            MetricGen::Legacy {
                system_key: gv == Gen::V128,
            },
        ),
        Gen::V126 => Vec::new(),
    };
    if !metrics.is_empty() {
        bundle.push(
            "metrics",
            Payload::Metrics(metrics_request(resource.clone(), sc.clone(), metrics)),
        );
    }
    let mut caps = Caps {
        content: opts.content,
        cost: false,
        ..Caps::FULL
    };
    let mut notes = Vec::new();
    match gv {
        Gen::V010 => {
            notes.push("genai v0.1.0: message attributes are structured AnyValue (kvlist/array), blob content as bytesValue.");
            if event_only {
                notes.push("EVENT_ONLY: spans carry no content; content is on gen_ai.client.inference.operation.details log records (severity DEBUG).");
            }
            notes.push("Failed calls: span status ERROR with error.type plus a gen_ai.client.inference.exception log record.");
        }
        Gen::V137 => {
            notes.push("core 1.37 to 1.41: message attributes are JSON strings; cache write is gen_ai.usage.cache_creation.input_tokens; output messages keep finish_reason.");
            notes.push("Metrics: gen_ai.client.token.usage histogram with gen_ai.token.type input/output (removed in genai v0.1.0).");
        }
        Gen::V128 => {
            notes.push("core 1.28 to 1.36: no content on spans; content in per-message log events (gen_ai.system.message, gen_ai.user.message, gen_ai.assistant.message, gen_ai.tool.message, gen_ai.choice) linked by traceId/spanId; provider in gen_ai.system.");
            notes.push("No cache or reasoning token attributes exist in this generation.");
            caps.cache_read = false;
            caps.cache_write = false;
            caps.reasoning = false;
        }
        Gen::V126 => {
            notes.push("core 1.26: gen_ai.prompt / gen_ai.completion on span events gen_ai.content.prompt / gen_ai.content.completion (event names UNVERIFIED); usage as gen_ai.usage.prompt_tokens / completion_tokens; no agent or tool spans, no conversation id.");
            caps.cache_read = false;
            caps.cache_write = false;
            caps.reasoning = false;
            caps.tools = false;
            caps.conversation_id = false;
        }
    }
    if opts.event_name_attr {
        notes.push("Log event names are in an event.name attribute, not the OTLP eventName field (older SDKs).");
    }
    if !opts.content {
        notes.push("Content capture off: spans carry ids, models and tokens only.");
    }
    Rendered {
        bundle,
        caps,
        notes,
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "one function per span keeps the attribute list in one place"
)]
fn llm_span(
    gv: Gen,
    c: &LlmCall,
    sess: &Session,
    parent: &[u8],
    span_content: bool,
    event_only: bool,
    opts: &Opts,
) -> (crate::otlp::Span, Vec<LogRecord>) {
    let op = op_name(c);
    let mut a = Attrs::new();
    let mut logs = Vec::new();
    match gv {
        Gen::V010 | Gen::V137 => {
            a.str("gen_ai.operation.name", op)
                .str("gen_ai.provider.name", c.provider.otel_name());
        }
        Gen::V128 => {
            a.str("gen_ai.operation.name", op)
                .str("gen_ai.system", c.provider.legacy_system());
        }
        Gen::V126 => {
            a.str("gen_ai.system", c.provider.legacy_system());
        }
    }
    a.str("gen_ai.request.model", &c.request_model)
        .int("gen_ai.request.max_tokens", c.max_tokens)
        .dbl("gen_ai.request.temperature", c.temperature);
    if gv != Gen::V126 {
        a.str("server.address", c.provider.server_address())
            .int("server.port", 443);
    }
    if c.stream && matches!(gv, Gen::V010 | Gen::V137) {
        a.bool("gen_ai.request.stream", true);
    }
    if gv != Gen::V126 {
        a.str("gen_ai.conversation.id", &sess.conversation_id);
    }
    if let Some(agent) = &c.agent
        && matches!(gv, Gen::V010 | Gen::V137)
    {
        a.str("gen_ai.agent.name", agent);
    }
    if c.error.is_none() {
        a.str("gen_ai.response.id", &c.response_id)
            .str("gen_ai.response.model", &c.response_model);
        let fin = if gv == Gen::V010 {
            c.finish.otel()
        } else {
            c.finish.openai()
        };
        a.strs("gen_ai.response.finish_reasons", &[fin]);
    }
    if let (true, Some(ttft)) = (c.stream && matches!(gv, Gen::V010 | Gen::V137), c.ttft_ns) {
        #[allow(clippy::cast_precision_loss, reason = "nanoseconds to seconds")]
        a.dbl("gen_ai.response.time_to_first_chunk", ttft as f64 / 1e9);
    }
    if let Some(u) = &c.usage {
        match gv {
            Gen::V126 => {
                a.int("gen_ai.usage.prompt_tokens", u.input)
                    .int("gen_ai.usage.completion_tokens", u.output);
            }
            Gen::V128 => {
                a.int("gen_ai.usage.input_tokens", u.input)
                    .int("gen_ai.usage.output_tokens", u.output);
            }
            Gen::V010 | Gen::V137 => {
                a.int("gen_ai.usage.input_tokens", u.input)
                    .int("gen_ai.usage.output_tokens", u.output);
                if u.cache_read > 0 {
                    a.int("gen_ai.usage.cache_read.input_tokens", u.cache_read);
                }
                if u.cache_write > 0 {
                    let key = if gv == Gen::V010 {
                        "gen_ai.usage.cache_write.input_tokens"
                    } else {
                        "gen_ai.usage.cache_creation.input_tokens"
                    };
                    a.int(key, u.cache_write);
                }
                if u.reasoning > 0 {
                    a.int("gen_ai.usage.reasoning.output_tokens", u.reasoning);
                }
            }
        }
    }
    let content_attrs = |a: &mut Attrs, structured: bool| {
        let fin = c.finish.openai();
        if let Some(sys) = &c.system {
            if structured {
                a.any(
                    "gen_ai.system_instructions",
                    from_json(&otel_system_json(sys)),
                );
            } else {
                a.json("gen_ai.system_instructions", &otel_system_json(sys));
            }
        }
        let inputs: Vec<&Message> = c.input.iter().map(AsRef::as_ref).collect();
        if structured {
            a.any("gen_ai.input.messages", otel_msgs_any(&inputs, None));
        } else {
            a.json("gen_ai.input.messages", &otel_msgs_json(&c.input));
        }
        if let Some(out) = &c.output {
            if structured {
                a.any(
                    "gen_ai.output.messages",
                    otel_msgs_any(&[out.as_ref()], None),
                );
            } else {
                a.json(
                    "gen_ai.output.messages",
                    &J::Array(vec![otel_msg_json(out, Some(fin))]),
                );
            }
        }
        if !c.tools.is_empty() {
            if structured {
                a.any(
                    "gen_ai.tool.definitions",
                    from_json(&otel_tool_defs_json(&c.tools)),
                );
            } else {
                a.json("gen_ai.tool.definitions", &otel_tool_defs_json(&c.tools));
            }
        }
    };
    if span_content && matches!(gv, Gen::V010 | Gen::V137) {
        content_attrs(&mut a, gv == Gen::V010);
    }
    // Event-only content: one operation details log record with the same attributes.
    if event_only {
        let mut e = Attrs::new();
        e.extend(&a.0);
        if opts.content {
            content_attrs(&mut e, true);
        }
        logs.push(
            named_event(
                LogB::new(c.end_ns),
                "gen_ai.client.inference.operation.details",
                e.done(),
                opts,
            )
            .severity(severity::DEBUG, "DEBUG")
            .trace(&c.ids.trace_id, &c.ids.span_id)
            .build(),
        );
    }
    if gv == Gen::V128 {
        logs.extend(legacy_message_events(c, opts));
    }
    let name = if gv == Gen::V126 {
        format!("chat {}", c.request_model)
    } else {
        format!("{op} {}", c.request_model)
    };
    let mut sb = SpanB::new(
        &c.ids.trace_id,
        &c.ids.span_id,
        parent,
        &name,
        span_kind::CLIENT,
    )
    .time(c.start_ns, c.end_ns);
    if gv == Gen::V126 && opts.content {
        sb = sb.event(
            c.start_ns,
            "gen_ai.content.prompt",
            vec![kv("gen_ai.prompt", s(openai_messages(c, true).to_string()))],
        );
        if let Some(out) = &c.output {
            let choices = json!([{"index": 0, "message": super::openai_message(out).first().cloned().unwrap_or(J::Null), "finish_reason": c.finish.openai()}]);
            sb = sb.event(
                c.end_ns,
                "gen_ai.content.completion",
                vec![kv("gen_ai.completion", s(choices.to_string()))],
            );
        }
    }
    if let Some(err) = &c.error {
        a.str("error.type", &err.kind);
        if gv == Gen::V010 {
            let mut e = Attrs::new();
            e.str("exception.type", &err.kind)
                .str("exception.message", &err.message)
                .str("gen_ai.operation.name", op)
                .str("gen_ai.provider.name", c.provider.otel_name())
                .str("gen_ai.request.model", &c.request_model);
            logs.push(
                named_event(
                    LogB::new(c.end_ns),
                    "gen_ai.client.inference.exception",
                    e.done(),
                    opts,
                )
                .severity(severity::WARN, "WARN")
                .trace(&c.ids.trace_id, &c.ids.span_id)
                .build(),
            );
            sb = sb.attrs(a.done());
            let sp = {
                let mut sp = sb.build();
                sp.status = Some(crate::otlp::Status {
                    message: err.message.clone(),
                    code: crate::otlp::status_code::ERROR,
                });
                sp
            };
            return (sp, logs);
        }
        sb = sb.attrs(a.done()).error(c.end_ns, &err.kind, &err.message);
        return (sb.build(), logs);
    }
    (sb.attrs(a.done()).build(), logs)
}

/// The 1.28 to 1.36 per-message events of one call.
fn legacy_message_events(c: &LlmCall, opts: &Opts) -> Vec<LogRecord> {
    let mut out = Vec::new();
    let sys_attr = vec![kv("gen_ai.system", s(c.provider.legacy_system()))];
    let mk = |name: &str, body: J, t: u64| {
        named_event(LogB::new(t), name, sys_attr.clone(), opts)
            .body(from_json(&body))
            .trace(&c.ids.trace_id, &c.ids.span_id)
            .build()
    };
    let t = c.start_ns;
    if let Some(sys) = &c.system {
        let body = if opts.content {
            json!({"content": sys.as_str()})
        } else {
            json!({})
        };
        out.push(mk("gen_ai.system.message", body, t));
    }
    for m in &c.input {
        match m.role {
            Role::User | Role::System => {
                let body = if opts.content {
                    json!({"content": m.joined_text()})
                } else {
                    json!({})
                };
                out.push(mk("gen_ai.user.message", body, t));
            }
            Role::Assistant => {
                let calls: Vec<J> = m
                    .tool_calls()
                    .map(|(id, name, args)| {
                        if opts.content {
                            json!({"id": id, "type": "function", "function": {"name": name, "arguments": args.to_string()}})
                        } else {
                            json!({"id": id, "type": "function", "function": {"name": name}})
                        }
                    })
                    .collect();
                let mut body = serde_json::Map::new();
                let text = m.joined_text();
                if opts.content && !text.is_empty() {
                    body.insert("content".into(), J::String(text));
                }
                if !calls.is_empty() {
                    body.insert("tool_calls".into(), J::Array(calls));
                }
                out.push(mk("gen_ai.assistant.message", J::Object(body), t));
            }
            Role::Tool => {
                for p in &m.parts {
                    if let Part::ToolResult { id, response, .. } = p {
                        let body = if opts.content {
                            json!({"content": result_text(response), "id": id})
                        } else {
                            json!({"id": id})
                        };
                        out.push(mk("gen_ai.tool.message", body, t));
                    }
                }
            }
        }
    }
    if let Some(o) = &c.output {
        let calls: Vec<J> = o
            .tool_calls()
            .map(|(id, name, args)| {
                if opts.content {
                    json!({"id": id, "type": "function", "function": {"name": name, "arguments": args.to_string()}})
                } else {
                    json!({"id": id, "type": "function", "function": {"name": name}})
                }
            })
            .collect();
        let mut msg = serde_json::Map::new();
        if opts.content {
            msg.insert("content".into(), J::String(o.joined_text()));
        }
        let mut body =
            json!({"index": 0, "finish_reason": c.finish.openai(), "message": J::Object(msg)});
        if !calls.is_empty() {
            body["tool_calls"] = J::Array(calls);
        }
        out.push(mk("gen_ai.choice", body, c.end_ns));
    }
    out
}

fn tool_span(gv: Gen, t: &ToolExec, parent: &[u8], content: bool) -> crate::otlp::Span {
    let mut a = Attrs::new();
    a.str("gen_ai.operation.name", "execute_tool")
        .str("gen_ai.tool.name", &t.name)
        .str("gen_ai.tool.type", "function")
        .str("gen_ai.tool.call.id", &t.call_id)
        .str("gen_ai.tool.description", &t.description);
    if let Some(agent) = &t.agent {
        a.str("gen_ai.agent.name", agent);
    }
    if content && gv != Gen::V128 {
        if gv == Gen::V010 {
            a.any("gen_ai.tool.call.arguments", from_json(&t.arguments));
            if t.error.is_none() {
                let r = match &t.result {
                    J::String(text) => json!({"output": text}),
                    other => other.clone(),
                };
                a.any("gen_ai.tool.call.result", from_json(&r));
            }
        } else {
            a.json("gen_ai.tool.call.arguments", &t.arguments);
            if t.error.is_none() {
                a.json("gen_ai.tool.call.result", &t.result);
            }
        }
    }
    let mut sb = SpanB::new(
        &t.ids.trace_id,
        &t.ids.span_id,
        parent,
        &format!("execute_tool {}", t.name),
        span_kind::INTERNAL,
    )
    .time(t.start_ns, t.end_ns);
    if let Some(e) = &t.error {
        a.str("error.type", &e.kind);
        sb = sb.attrs(a.done()).error(t.end_ns, &e.kind, &e.message);
    } else {
        sb = sb.attrs(a.done());
    }
    sb.build()
}

/// GenAI metric generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetricGen {
    /// genai v0.1.0 counters and per-operation durations.
    V010,
    /// core 1.28 to 1.41: `gen_ai.client.token.usage` and `gen_ai.client.operation.duration`.
    Legacy {
        /// Use `gen_ai.system` instead of `gen_ai.provider.name`.
        system_key: bool,
    },
}

#[derive(Default)]
struct Agg {
    input: Vec<f64>,
    output: Vec<f64>,
    durations: Vec<f64>,
    input_sum: u64,
    output_sum: u64,
    cache_read: u64,
    cache_write: u64,
    reasoning: u64,
}

/// GenAI client metrics for all inference calls of the sessions: one cumulative point per
/// `(provider, request model, response model, operation)`.
#[allow(
    clippy::cast_precision_loss,
    reason = "token counts and nanoseconds to f64"
)]
#[must_use]
pub fn genai_metrics(sessions: &[Session], gv: MetricGen) -> Vec<Metric> {
    let mut groups: BTreeMap<(String, String, String, String), Agg> = BTreeMap::new();
    let mut tool_durations: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    let start = sessions.iter().map(|s| s.start_ns).min().unwrap_or(0);
    let end = sessions.iter().map(|s| s.end_ns).max().unwrap_or(0) + NS_PER_S;
    for sess in sessions {
        for c in sess.llm_calls() {
            let provider = match gv {
                MetricGen::Legacy { system_key: true } => c.provider.legacy_system(),
                _ => c.provider.otel_name(),
            };
            let key = (
                provider.to_owned(),
                c.request_model.clone(),
                c.response_model.clone(),
                op_name(c).to_owned(),
            );
            let g = groups.entry(key).or_default();
            g.durations.push((c.end_ns - c.start_ns) as f64 / 1e9);
            if let Some(u) = &c.usage {
                g.input.push(u.input as f64);
                g.output.push(u.output as f64);
                g.input_sum += u.input;
                g.output_sum += u.output;
                g.cache_read += u.cache_read;
                g.cache_write += u.cache_write;
                g.reasoning += u.reasoning;
            }
        }
        for t in sess.tools() {
            tool_durations
                .entry(t.name.clone())
                .or_default()
                .push((t.end_ns - t.start_ns) as f64 / 1e9);
        }
    }
    let provider_key = match gv {
        MetricGen::Legacy { system_key: true } => "gen_ai.system",
        _ => "gen_ai.provider.name",
    };
    let base = |k: &(String, String, String, String)| -> Vec<KeyValue> {
        let mut a = Attrs::new();
        a.str("gen_ai.operation.name", &k.3)
            .str(provider_key, &k.0)
            .str("gen_ai.request.model", &k.1);
        if !k.2.is_empty() {
            a.str("gen_ai.response.model", &k.2);
        }
        a.done()
    };
    let mut out = Vec::new();
    match gv {
        MetricGen::V010 => {
            let mut dur = Vec::new();
            let mut counters: [Vec<crate::otlp::NumberDataPoint>; 5] = Default::default();
            for (k, g) in &groups {
                dur.push(histogram_point(
                    base(k),
                    start,
                    end,
                    &DURATION_BOUNDS,
                    &g.durations,
                ));
                let with_mod = || {
                    let mut v = base(k);
                    v.push(kv("gen_ai.token.modality", s("text")));
                    v
                };
                counters[0].push(point_int(with_mod(), start, end, g.input_sum));
                counters[1].push(point_int(with_mod(), start, end, g.output_sum));
                if g.cache_read > 0 {
                    counters[2].push(point_int(with_mod(), start, end, g.cache_read));
                }
                if g.cache_write > 0 {
                    counters[3].push(point_int(with_mod(), start, end, g.cache_write));
                }
                if g.reasoning > 0 {
                    counters[4].push(point_int(base(k), start, end, g.reasoning));
                }
            }
            out.push(histogram_metric(
                "gen_ai.client.inference.duration",
                "s",
                "Duration of GenAI inference operations.",
                temporality::CUMULATIVE,
                dur,
            ));
            let names = [
                "gen_ai.client.inference.usage.input_tokens",
                "gen_ai.client.inference.usage.output_tokens",
                "gen_ai.client.inference.usage.cache_read.input_tokens",
                "gen_ai.client.inference.usage.cache_write.input_tokens",
                "gen_ai.client.inference.usage.reasoning.output_tokens",
            ];
            for (name, pts) in names.iter().zip(counters) {
                if !pts.is_empty() {
                    out.push(sum_metric(
                        name,
                        "{token}",
                        "",
                        temporality::CUMULATIVE,
                        pts,
                    ));
                }
            }
            if !tool_durations.is_empty() {
                let pts = tool_durations
                    .iter()
                    .map(|(name, v)| {
                        let attrs = vec![
                            kv("gen_ai.operation.name", s("execute_tool")),
                            kv("gen_ai.tool.name", s(name.as_str())),
                        ];
                        histogram_point(attrs, start, end, &DURATION_BOUNDS, v)
                    })
                    .collect();
                out.push(histogram_metric(
                    "gen_ai.execute_tool.duration",
                    "s",
                    "",
                    temporality::CUMULATIVE,
                    pts,
                ));
            }
        }
        MetricGen::Legacy { .. } => {
            let mut usage = Vec::new();
            let mut dur = Vec::new();
            for (k, g) in &groups {
                for (ty, vals) in [("input", &g.input), ("output", &g.output)] {
                    if vals.is_empty() {
                        continue;
                    }
                    let mut attrs = base(k);
                    attrs.push(kv("gen_ai.token.type", s(ty)));
                    usage.push(histogram_point(attrs, start, end, &TOKEN_BOUNDS, vals));
                }
                dur.push(histogram_point(
                    base(k),
                    start,
                    end,
                    &DURATION_BOUNDS,
                    &g.durations,
                ));
            }
            out.push(histogram_metric(
                "gen_ai.client.token.usage",
                "{token}",
                "Measures number of input and output tokens used",
                temporality::CUMULATIVE,
                usage,
            ));
            out.push(histogram_metric(
                "gen_ai.client.operation.duration",
                "s",
                "GenAI operation duration",
                temporality::CUMULATIVE,
                dur,
            ));
        }
    }
    out
}
