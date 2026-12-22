//! Instrumentation libraries: OpenLLMetry, OpenInference, Vercel AI SDK, Langfuse, Logfire and
//! Pydantic AI.

use serde_json::{Value as J, json};

use super::{
    Node, Opts, Rendered, Source, TurnSpans, derived_id, emit_traces, node_resource,
    openai_message, openai_messages, openai_response, otel_msg_json, otel_msgs_json,
    otel_msgs_with_system_json, otel_system_json, otel_tool_defs_json, result_text,
    service_resource, walk,
};
use crate::emit::{Bundle, Payload};
use crate::expected::Caps;
use crate::model::{AgentRun, LlmCall, Message, Op, Part, Provider, Role, Session, ToolExec};
use crate::otlp::build::{
    Attrs, DURATION_BOUNDS, SpanB, histogram_metric, histogram_point, kv, metrics_request, s, scope,
};
use crate::otlp::{KeyValue, Span, span_kind, temporality};
use crate::price;
use crate::sources::otel::{MetricGen, genai_metrics};
use crate::time::{NS_PER_S, iso_ms, iso_us};

pub(super) fn render(src: Source, sessions: &[Session], opts: &Opts) -> Rendered {
    match src {
        Source::OpenLlmetry => openllmetry(sessions, opts),
        Source::OpenLlmetryLegacy => openllmetry_legacy(sessions, opts),
        Source::OpenInference | Source::OpenInferenceGenAi => {
            openinference(sessions, opts, src == Source::OpenInferenceGenAi)
        }
        Source::VercelV7 => vercel_v7(sessions, opts),
        Source::VercelV5 | Source::VercelV6 => {
            vercel_legacy(sessions, opts, src == Source::VercelV6)
        }
        Source::Langfuse => langfuse(sessions, opts),
        Source::LogfireV1 | Source::LogfireV2 => logfire(sessions, opts, src == Source::LogfireV2),
        _ => pydantic_ai(sessions, opts),
    }
}

fn app_of(sessions: &[Session]) -> &str {
    sessions.first().map_or("app", |s| s.app.as_str())
}

fn final_text(run: &AgentRun) -> String {
    run.llm_calls()
        .last()
        .and_then(|c| c.output.as_ref().map(|m| m.joined_text()))
        .unwrap_or_default()
}

fn first_user_text(run: &AgentRun) -> String {
    run.llm_calls()
        .first()
        .and_then(|c| {
            c.input
                .iter()
                .find(|m| m.role == Role::User)
                .map(|m| m.joined_text())
        })
        .unwrap_or_default()
}

fn err_span(sb: SpanB, attrs: &mut Attrs, end: u64, kind: &str, msg: &str) -> SpanB {
    attrs.str("error.type", kind);
    sb.attrs(attrs.done()).error(end, kind, msg)
}

// ------------------------------------------------------------------ OpenLLMetry

fn openllmetry(sessions: &[Session], opts: &Opts) -> Rendered {
    let app = app_of(sessions);
    let resource = service_resource(app, &[]);
    let scopes = [
        scope("traceloop.tracer", "0.63.1"),
        scope("opentelemetry.instrumentation.openai.v1", "0.63.1"),
    ];
    let workflow = format!("{}_flow", app.replace('-', "_"));
    let mut turns: Vec<TurnSpans> = Vec::new();
    for sess in sessions {
        for turn in &sess.turns {
            let mut spans = Vec::new();
            let propagated = |a: &mut Attrs, path: Option<&str>| {
                a.str("traceloop.workflow.name", &workflow);
                if let Some(p) = path {
                    a.str("traceloop.entity.path", p);
                }
                a.str(
                    "traceloop.association.properties.session_id",
                    &sess.conversation_id,
                )
                .str("traceloop.association.properties.user_id", &sess.user_id)
                .str("gen_ai.conversation.id", &sess.conversation_id);
            };
            walk(&turn.root, &[], &mut |node, parent| match node {
                Node::Agent(run, depth) => {
                    if !run.is_agent {
                        return None;
                    }
                    let mut a = Attrs::new();
                    let (name, kind) = if depth == 0 {
                        (format!("{workflow}.workflow"), "workflow")
                    } else {
                        (format!("{}.agent", run.name), "agent")
                    };
                    a.str("traceloop.span.kind", kind).str(
                        "traceloop.entity.name",
                        if depth == 0 {
                            workflow.as_str()
                        } else {
                            run.name.as_str()
                        },
                    );
                    if depth > 0 {
                        a.str("gen_ai.agent.name", &run.name);
                    }
                    propagated(&mut a, None);
                    if opts.content {
                        a.json(
                            "traceloop.entity.input",
                            &json!({"args": [], "kwargs": {"question": first_user_text(run)}}),
                        );
                        a.json("traceloop.entity.output", &J::String(final_text(run)));
                    }
                    spans.push((
                        0,
                        SpanB::new(
                            &run.ids.trace_id,
                            &run.ids.span_id,
                            parent,
                            &name,
                            span_kind::INTERNAL,
                        )
                        .time(run.start_ns, run.end_ns)
                        .attrs(a.done())
                        .build(),
                    ));
                    if depth == 0 {
                        // The decorated step function inside the workflow.
                        let task_id = derived_id(&run.ids.span_id, "task");
                        let mut t = Attrs::new();
                        t.str("traceloop.span.kind", "task")
                            .str("traceloop.entity.name", "answer_question");
                        propagated(&mut t, Some(&workflow));
                        spans.push((
                            0,
                            SpanB::new(
                                &run.ids.trace_id,
                                &task_id,
                                &run.ids.span_id,
                                "answer_question.task",
                                span_kind::INTERNAL,
                            )
                            .time(run.start_ns + 1000, run.end_ns.saturating_sub(1000))
                            .attrs(t.done())
                            .build(),
                        ));
                        return Some(task_id);
                    }
                    Some(run.ids.span_id.clone())
                }
                Node::Llm(c) => {
                    let mut a = Attrs::new();
                    a.str("gen_ai.provider.name", c.provider.otel_name())
                        .str("gen_ai.operation.name", "chat")
                        .str("gen_ai.request.model", &c.request_model)
                        .int("gen_ai.request.max_tokens", c.max_tokens)
                        .dbl("gen_ai.request.temperature", c.temperature)
                        .bool("gen_ai.is_streaming", c.stream)
                        .str("gen_ai.openai.api_base", "https://api.openai.com/v1/");
                    if let Some(agent) = &c.agent {
                        a.str("gen_ai.agent.name", agent);
                    }
                    propagated(&mut a, Some(&format!("{workflow}.answer_question")));
                    if let Some(u) = &c.usage {
                        a.str("gen_ai.response.model", &c.response_model)
                            .str("gen_ai.response.id", &c.response_id)
                            .int("gen_ai.usage.input_tokens", u.input)
                            .int("gen_ai.usage.output_tokens", u.output)
                            .int("gen_ai.usage.total_tokens", u.total());
                        if u.cache_read > 0 {
                            a.int("gen_ai.usage.cache_read.input_tokens", u.cache_read);
                        }
                        if u.cache_write > 0 {
                            a.int("gen_ai.usage.cache_creation.input_tokens", u.cache_write);
                        }
                        if u.reasoning > 0 {
                            a.int("gen_ai.usage.reasoning_tokens", u.reasoning);
                        }
                        a.strs("gen_ai.response.finish_reasons", &[c.finish.openai()]);
                    }
                    if opts.content {
                        a.json("gen_ai.input.messages", &otel_msgs_with_system_json(c));
                        if let Some(o) = &c.output {
                            a.json(
                                "gen_ai.output.messages",
                                &J::Array(vec![otel_msg_json(o, Some(c.finish.openai()))]),
                            );
                        }
                        if !c.tools.is_empty() {
                            a.json("gen_ai.tool.definitions", &otel_tool_defs_json(&c.tools));
                        }
                    }
                    let sb = SpanB::new(
                        &c.ids.trace_id,
                        &c.ids.span_id,
                        parent,
                        "openai.chat",
                        span_kind::CLIENT,
                    )
                    .time(c.start_ns, c.end_ns);
                    let sp = match &c.error {
                        Some(e) => err_span(sb, &mut a, c.end_ns, &e.kind, &e.message).build(),
                        None => sb.attrs(a.done()).build(),
                    };
                    spans.push((1, sp));
                    None
                }
                Node::Tool(t) => {
                    let mut a = Attrs::new();
                    a.str("traceloop.span.kind", "tool")
                        .str("traceloop.entity.name", &t.name)
                        .str("gen_ai.tool.name", &t.name);
                    propagated(&mut a, Some(&format!("{workflow}.answer_question")));
                    if opts.content {
                        a.json(
                            "traceloop.entity.input",
                            &json!({"args": [], "kwargs": t.arguments}),
                        );
                        if t.error.is_none() {
                            a.json("traceloop.entity.output", &t.result);
                        }
                    }
                    let sb = SpanB::new(
                        &t.ids.trace_id,
                        &t.ids.span_id,
                        parent,
                        &format!("{}.tool", t.name),
                        span_kind::INTERNAL,
                    )
                    .time(t.start_ns, t.end_ns);
                    let sp = match &t.error {
                        Some(e) => sb
                            .attrs(a.done())
                            .error(t.end_ns, &e.kind, &e.message)
                            .build(),
                        None => sb.attrs(a.done()).build(),
                    };
                    spans.push((0, sp));
                    Some(t.ids.span_id.clone())
                }
                _ => None,
            });
            turns.push(spans);
        }
    }
    let mut bundle = Bundle::default();
    emit_traces(&mut bundle, opts, "traces", &resource, &scopes, turns);
    let metrics = genai_metrics(sessions, MetricGen::Legacy { system_key: false });
    bundle.push(
        "metrics",
        Payload::Metrics(metrics_request(
            resource,
            scope("opentelemetry.instrumentation.openai.v1", "0.63.1"),
            metrics,
        )),
    );
    Rendered {
        bundle,
        caps: Caps {
            content: opts.content,
            ..Caps::FULL
        },
        notes: vec![
            "OpenLLMetry 0.63 migrated package: JSON string gen_ai.input.messages / gen_ai.output.messages (system prompt as a system message), gen_ai.usage.total_tokens, gen_ai.usage.reasoning_tokens (underscore form), cache write as cache_creation.",
            "Traceloop SDK spans: {name}.workflow, {name}.task, {tool}.tool with traceloop.span.kind; scope name traceloop.tracer is an assumption.",
            "Session id appears twice: gen_ai.conversation.id and traceloop.association.properties.session_id.",
        ],
    }
}

fn openllmetry_legacy(sessions: &[Session], opts: &Opts) -> Rendered {
    let app = app_of(sessions);
    let resource = service_resource(app, &[]);
    let sc = scope("opentelemetry.instrumentation.ollama", "0.63.1");
    let mut turns: Vec<TurnSpans> = Vec::new();
    for sess in sessions {
        for c in sess.llm_calls() {
            let mut a = Attrs::new();
            a.str("gen_ai.system", "Ollama")
                .str("llm.request.type", "chat")
                .str("gen_ai.request.model", &c.request_model);
            if opts.content {
                let mut i = 0usize;
                if let Some(sys) = &c.system {
                    a.str("gen_ai.prompt.0.role", "system")
                        .str("gen_ai.prompt.0.content", sys.as_str());
                    i = 1;
                }
                for m in &c.input {
                    for om in openai_message(m) {
                        let p = format!("gen_ai.prompt.{i}");
                        a.str(&format!("{p}.role"), om["role"].as_str().unwrap_or("user"));
                        a.str(
                            &format!("{p}.content"),
                            om["content"]
                                .as_str()
                                .map_or_else(|| om["content"].to_string(), str::to_owned),
                        );
                        if let Some(id) = om["tool_call_id"].as_str() {
                            a.str(&format!("{p}.tool_call_id"), id);
                        }
                        if let Some(calls) = om["tool_calls"].as_array() {
                            for (j, tc) in calls.iter().enumerate() {
                                a.str(
                                    &format!("{p}.tool_calls.{j}.id"),
                                    tc["id"].as_str().unwrap_or(""),
                                )
                                .str(
                                    &format!("{p}.tool_calls.{j}.name"),
                                    tc["function"]["name"].as_str().unwrap_or(""),
                                )
                                .str(
                                    &format!("{p}.tool_calls.{j}.arguments"),
                                    tc["function"]["arguments"].as_str().unwrap_or(""),
                                );
                            }
                        }
                        i += 1;
                    }
                }
                for (k, t) in c.tools.iter().enumerate() {
                    a.str(&format!("llm.request.functions.{k}.name"), &t.name)
                        .str(
                            &format!("llm.request.functions.{k}.description"),
                            &t.description,
                        )
                        .json(
                            &format!("llm.request.functions.{k}.parameters"),
                            &t.parameters,
                        );
                }
                if let Some(o) = &c.output {
                    a.str("gen_ai.completion.0.role", "assistant")
                        .str("gen_ai.completion.0.content", o.joined_text())
                        .str("gen_ai.completion.0.finish_reason", c.finish.openai());
                    for (j, (id, name, args)) in o.tool_calls().enumerate() {
                        a.str(&format!("gen_ai.completion.0.tool_calls.{j}.id"), id)
                            .str(&format!("gen_ai.completion.0.tool_calls.{j}.name"), name)
                            .str(
                                &format!("gen_ai.completion.0.tool_calls.{j}.arguments"),
                                args.to_string(),
                            );
                    }
                }
            }
            if let Some(u) = &c.usage {
                a.str("gen_ai.response.model", &c.response_model)
                    .int("gen_ai.usage.input_tokens", u.input)
                    .int("gen_ai.usage.output_tokens", u.output)
                    .int("llm.usage.total_tokens", u.total());
            }
            let sb = SpanB::new(
                &c.ids.trace_id,
                &c.ids.span_id,
                &[],
                "ollama.chat",
                span_kind::CLIENT,
            )
            .time(c.start_ns, c.end_ns);
            let sp = match &c.error {
                Some(e) => sb
                    .attrs(a.done())
                    .error(c.end_ns, &e.kind, &e.message)
                    .build(),
                None => sb.attrs(a.done()).build(),
            };
            turns.push(vec![(0, sp)]);
        }
    }
    let mut bundle = Bundle::default();
    emit_traces(&mut bundle, opts, "traces", &resource, &[sc], turns);
    Rendered {
        bundle,
        caps: Caps {
            content: opts.content,
            cache_read: false,
            cache_write: false,
            reasoning: false,
            conversation_id: false,
            tools: false,
            ..Caps::FULL
        },
        notes: vec![
            "OpenLLMetry legacy (non-migrated) package: flattened gen_ai.prompt.{i}.* / gen_ai.completion.{i}.*, llm.request.functions.{i}.*, llm.usage.total_tokens, gen_ai.system=\"Ollama\" (capitalised).",
            "No workflow decorators: each call is its own root span, so turns of one chat are separate traces with no session id. Tool executions are not traced; tool calls appear only inside completions.",
        ],
    }
}

// ------------------------------------------------------------------ OpenInference

fn oi_message(a: &mut Attrs, prefix: &str, om: &J) {
    a.str(
        &format!("{prefix}.message.role"),
        om["role"].as_str().unwrap_or("user"),
    );
    match &om["content"] {
        J::String(t) => {
            a.str(&format!("{prefix}.message.content"), t.as_str());
        }
        J::Array(parts) => {
            for (j, p) in parts.iter().enumerate() {
                let pp = format!("{prefix}.message.contents.{j}.message_content");
                if let Some(t) = p["text"].as_str() {
                    a.str(&format!("{pp}.type"), "text")
                        .str(&format!("{pp}.text"), t);
                } else if let Some(u) = p["image_url"]["url"].as_str() {
                    a.str(&format!("{pp}.type"), "image")
                        .str(&format!("{pp}.image.image.url"), u);
                } else if let Some(u) = p["file"]["file_url"].as_str() {
                    a.str(&format!("{pp}.type"), "document")
                        .str(&format!("{pp}.document.document.url"), u);
                }
            }
        }
        _ => {}
    }
    if let Some(id) = om["tool_call_id"].as_str() {
        a.str(&format!("{prefix}.message.tool_call_id"), id);
    }
    if let Some(calls) = om["tool_calls"].as_array() {
        for (j, tc) in calls.iter().enumerate() {
            let tp = format!("{prefix}.message.tool_calls.{j}.tool_call");
            a.str(&format!("{tp}.id"), tc["id"].as_str().unwrap_or(""))
                .str(
                    &format!("{tp}.function.name"),
                    tc["function"]["name"].as_str().unwrap_or(""),
                )
                .str(
                    &format!("{tp}.function.arguments"),
                    tc["function"]["arguments"].as_str().unwrap_or("{}"),
                );
        }
    }
}

/// OpenInference LLM span attributes for one call (shared with the OpenAI Agents bridge).
#[allow(clippy::too_many_lines, reason = "attribute list of one span")]
pub(super) fn oi_llm_attrs(c: &LlmCall, sess: &Session, content: bool, with_cost: bool) -> Attrs {
    let mut a = Attrs::new();
    a.str("openinference.span.kind", "LLM")
        .str("llm.system", match c.provider {
            Provider::Anthropic => "anthropic",
            Provider::Gemini => "vertexai",
            _ => "openai",
        })
        .str("llm.provider", match c.provider {
            Provider::Anthropic => "anthropic",
            Provider::Gemini => "google",
            Provider::Bedrock => "aws",
            _ => "openai",
        })
        .str("llm.model_name", if c.response_model.is_empty() { &c.request_model } else { &c.response_model })
        .json("llm.invocation_parameters", &json!({"model": c.request_model, "temperature": c.temperature, "max_tokens": c.max_tokens}));
    if content {
        let msgs = openai_messages(c, true);
        a.json(
            "input.value",
            &json!({"messages": msgs, "model": c.request_model}),
        )
        .str("input.mime_type", "application/json");
        if let Some(arr) = msgs.as_array() {
            for (i, om) in arr.iter().enumerate() {
                oi_message(&mut a, &format!("llm.input_messages.{i}"), om);
            }
        }
        for (i, t) in c.tools.iter().enumerate() {
            a.str(&format!("llm.tools.{i}.tool.name"), &t.name).json(
                &format!("llm.tools.{i}.tool.json_schema"),
                &json!({"type": "function", "function": {"name": t.name, "description": t.description, "parameters": t.parameters}}),
            );
        }
        if let Some(o) = &c.output {
            if let Some(om) = openai_message(o).first() {
                oi_message(&mut a, "llm.output_messages.0", om);
            }
            a.json("output.value", &openai_response(c))
                .str("output.mime_type", "application/json");
        }
    }
    if c.error.is_none() {
        a.str("llm.finish_reason", c.finish.openai());
    }
    if let Some(u) = &c.usage {
        a.int("llm.token_count.prompt", u.input)
            .int("llm.token_count.completion", u.output)
            .int("llm.token_count.total", u.total());
        if u.cache_read > 0 {
            a.int("llm.token_count.prompt_details.cache_read", u.cache_read);
        }
        if u.cache_write > 0 {
            a.int("llm.token_count.prompt_details.cache_write", u.cache_write);
        }
        if u.reasoning > 0 {
            a.int("llm.token_count.completion_details.reasoning", u.reasoning);
        }
        if with_cost {
            let t = price::tier(&c.request_model);
            #[allow(clippy::cast_precision_loss, reason = "token counts")]
            let completion = crate::expected::round8(u.output as f64 * t.output / 1e6);
            a.dbl(
                "llm.cost.prompt",
                crate::expected::round8(c.cost_usd - completion),
            )
            .dbl("llm.cost.completion", completion)
            .dbl("llm.cost.total", c.cost_usd);
        }
    }
    a.str("session.id", &sess.conversation_id)
        .str("user.id", &sess.user_id)
        .json("metadata", &json!({"tenant": "acme"}))
        .strs("tag.tags", &["production"]);
    a
}

fn openinference(sessions: &[Session], opts: &Opts, genai: bool) -> Rendered {
    let app = app_of(sessions);
    let mut resource = service_resource(app, &[]);
    resource.push(kv("openinference.project.name", s("default")));
    let sc = scope("openinference.instrumentation.openai", "0.1.30");
    let mut turns: Vec<TurnSpans> = Vec::new();
    for sess in sessions {
        for turn in &sess.turns {
            let mut spans = Vec::new();
            walk(&turn.root, &[], &mut |node, parent| match node {
                Node::Agent(run, _) => {
                    if !run.is_agent {
                        return None;
                    }
                    let mut a = Attrs::new();
                    a.str("openinference.span.kind", "AGENT")
                        .str("agent.name", &run.name)
                        .str("graph.node.id", &run.name);
                    if opts.content {
                        a.str("input.value", first_user_text(run))
                            .str("input.mime_type", "text/plain")
                            .str("output.value", final_text(run))
                            .str("output.mime_type", "text/plain");
                    }
                    a.str("session.id", &sess.conversation_id)
                        .str("user.id", &sess.user_id);
                    spans.push((
                        0,
                        SpanB::new(
                            &run.ids.trace_id,
                            &run.ids.span_id,
                            parent,
                            &run.name,
                            span_kind::INTERNAL,
                        )
                        .time(run.start_ns, run.end_ns)
                        .attrs(a.done())
                        .ok()
                        .build(),
                    ));
                    Some(run.ids.span_id.clone())
                }
                Node::Llm(c) => {
                    let mut a = oi_llm_attrs(c, sess, opts.content, true);
                    if genai {
                        a.str("gen_ai.operation.name", "chat")
                            .str("gen_ai.provider.name", c.provider.otel_name())
                            .str("gen_ai.request.model", &c.request_model);
                        if let Some(u) = &c.usage {
                            a.str("gen_ai.response.model", &c.response_model)
                                .int("gen_ai.usage.input_tokens", u.input)
                                .int("gen_ai.usage.output_tokens", u.output);
                            if u.cache_read > 0 {
                                a.int("gen_ai.usage.cache_read.input_tokens", u.cache_read);
                            }
                            if u.cache_write > 0 {
                                a.int("gen_ai.usage.cache_write.input_tokens", u.cache_write);
                            }
                        }
                        if opts.content {
                            a.json("gen_ai.input.messages", &otel_msgs_with_system_json(c));
                            if let Some(o) = &c.output {
                                a.json(
                                    "gen_ai.output.messages",
                                    &J::Array(vec![otel_msg_json(o, None)]),
                                );
                            }
                        }
                    }
                    let sb = SpanB::new(
                        &c.ids.trace_id,
                        &c.ids.span_id,
                        parent,
                        "ChatCompletion",
                        span_kind::INTERNAL,
                    )
                    .time(c.start_ns, c.end_ns);
                    let sp = match &c.error {
                        Some(e) => sb
                            .attrs(a.done())
                            .error(c.end_ns, &e.kind, &e.message)
                            .build(),
                        None => sb.attrs(a.done()).ok().build(),
                    };
                    spans.push((0, sp));
                    None
                }
                Node::Tool(t) => {
                    spans.push((0, oi_tool_span(t, parent, sess, opts.content)));
                    Some(t.ids.span_id.clone())
                }
                _ => None,
            });
            turns.push(spans);
        }
    }
    let mut bundle = Bundle::default();
    emit_traces(&mut bundle, opts, "traces", &resource, &[sc], turns);
    let mut notes = vec![
        "OpenInference: traces only, every value flattened into primitive attributes (llm.input_messages.{i}.message.*), JSON-string attributes for input.value, llm.invocation_parameters, tool_call.function.arguments.",
        "llm.token_count.prompt INCLUDES cache read and cache write (prompt_details.* are subsets). llm.cost.* in USD from the illustrative price table.",
        "Span names and kind INTERNAL are illustrative (UNVERIFIED per instrumentor).",
    ];
    if genai {
        notes.push("OPENINFERENCE_ENABLE_GENAI_SEMCONV=true: the same LLM span also carries gen_ai.* attributes. Count tokens once per span, not once per dialect.");
    }
    Rendered {
        bundle,
        caps: Caps {
            content: opts.content,
            cost: true,
            ..Caps::FULL
        },
        notes,
    }
}

/// OpenInference TOOL span.
pub(super) fn oi_tool_span(t: &ToolExec, parent: &[u8], sess: &Session, content: bool) -> Span {
    let mut a = Attrs::new();
    a.str("openinference.span.kind", "TOOL")
        .str("tool.name", &t.name)
        .str("tool.id", &t.call_id)
        .str("tool.description", &t.description);
    if content {
        a.json("input.value", &t.arguments)
            .str("input.mime_type", "application/json");
        if t.error.is_none() {
            a.str("output.value", result_text(&t.result));
        }
    }
    a.str("session.id", &sess.conversation_id);
    let sb = SpanB::new(
        &t.ids.trace_id,
        &t.ids.span_id,
        parent,
        &t.name,
        span_kind::INTERNAL,
    )
    .time(t.start_ns, t.end_ns);
    match &t.error {
        Some(e) => sb
            .attrs(a.done())
            .error(t.end_ns, &e.kind, &e.message)
            .build(),
        None => sb.attrs(a.done()).ok().build(),
    }
}

// ------------------------------------------------------------------ Vercel AI SDK

fn vercel_provider(p: Provider) -> &'static str {
    match p {
        Provider::Anthropic => "anthropic.messages",
        Provider::Gemini => "google.generative-ai",
        Provider::Bedrock => "amazon-bedrock",
        _ => "openai.chat",
    }
}

fn vercel_v7(sessions: &[Session], opts: &Opts) -> Rendered {
    let app = app_of(sessions);
    let resource = node_resource(app, &[]);
    let sc = scope("ai", "");
    let mut turns: Vec<TurnSpans> = Vec::new();
    for sess in sessions {
        for turn in &sess.turns {
            let mut spans = Vec::new();
            v7_run(&turn.root, &[], opts, &mut spans);
            turns.push(spans.into_iter().map(|sp| (0, sp)).collect());
        }
    }
    let mut bundle = Bundle::default();
    emit_traces(
        &mut bundle,
        opts,
        "traces",
        &resource,
        std::slice::from_ref(&sc),
        turns,
    );
    // The one metric: gen_ai.client.inference.duration.
    let start = sessions.iter().map(|s| s.start_ns).min().unwrap_or(0);
    let end = sessions.iter().map(|s| s.end_ns).max().unwrap_or(0) + NS_PER_S;
    let mut groups: std::collections::BTreeMap<(String, String, String, Option<String>), Vec<f64>> =
        std::collections::BTreeMap::new();
    for sess in sessions {
        for c in sess.llm_calls() {
            #[allow(clippy::cast_precision_loss, reason = "duration")]
            let d = (c.end_ns - c.start_ns) as f64 / 1e9;
            groups
                .entry((
                    c.provider.otel_name().to_owned(),
                    c.request_model.clone(),
                    c.response_model.clone(),
                    c.error.as_ref().map(|e| e.kind.clone()),
                ))
                .or_default()
                .push(d);
        }
    }
    let pts = groups
        .into_iter()
        .map(|((p, rm, resp, err), v)| {
            let mut a = Attrs::new();
            a.str("gen_ai.operation.name", "chat")
                .str("gen_ai.provider.name", p)
                .str("gen_ai.request.model", rm);
            if !resp.is_empty() {
                a.str("gen_ai.response.model", resp);
            }
            if let Some(e) = err {
                a.str("error.type", e);
            }
            histogram_point(a.done(), start, end, &DURATION_BOUNDS, &v)
        })
        .collect();
    let metric = histogram_metric(
        "gen_ai.client.inference.duration",
        "s",
        "",
        temporality::CUMULATIVE,
        pts,
    );
    bundle.push(
        "metrics",
        Payload::Metrics(metrics_request(resource, scope("gen_ai", ""), vec![metric])),
    );
    Rendered {
        bundle,
        caps: Caps {
            content: opts.content,
            reasoning: false,
            conversation_id: false,
            ..Caps::FULL
        },
        notes: vec![
            "Vercel AI SDK v7 @ai-sdk/otel OpenTelemetry: invoke_agent {modelId} > step {n} (gen_ai.operation.name=agent_step) > chat {modelId} + execute_tool {toolName}; tracer name ai, meter gen_ai.",
            "invoke_agent repeats the summed usage of its chat spans: sum tokens from chat spans only.",
            "No session or conversation id in the v7 format. Cache write key is gen_ai.usage.cache_creation.input_tokens.",
        ],
    }
}

fn v7_run(run: &AgentRun, parent: &[u8], opts: &Opts, out: &mut Vec<Span>) {
    let calls = run.llm_calls_direct();
    let Some(first) = calls.first() else { return };
    let model = &first.request_model;
    let mut a = Attrs::new();
    a.str("gen_ai.operation.name", "invoke_agent")
        .str("gen_ai.provider.name", first.provider.otel_name())
        .str("gen_ai.request.model", model)
        .str("gen_ai.agent.name", &run.name)
        .dbl("gen_ai.request.temperature", first.temperature)
        .int("gen_ai.request.max_tokens", first.max_tokens);
    if opts.content {
        if let Some(sys) = &first.system {
            a.json("gen_ai.system_instructions", &otel_system_json(sys));
        }
        a.json("gen_ai.input.messages", &otel_msgs_json(&first.input));
    }
    let u = run.usage_direct();
    let last = calls.last().copied();
    if let Some(l) = last {
        a.strs("gen_ai.response.finish_reasons", &[l.finish.otel()]);
    }
    a.int("gen_ai.usage.input_tokens", u.input)
        .int("gen_ai.usage.output_tokens", u.output)
        .int("gen_ai.usage.cache_read.input_tokens", u.cache_read)
        .int("gen_ai.usage.cache_creation.input_tokens", u.cache_write);
    if opts.content
        && let Some(o) = last.and_then(|l| l.output.as_ref())
    {
        a.json(
            "gen_ai.output.messages",
            &J::Array(vec![otel_msg_json(
                o,
                Some(last.map_or("stop", |l| l.finish.otel())),
            )]),
        );
    }
    out.push(
        SpanB::new(
            &run.ids.trace_id,
            &run.ids.span_id,
            parent,
            &format!("invoke_agent {model}"),
            span_kind::INTERNAL,
        )
        .time(run.start_ns, run.end_ns)
        .attrs(a.done())
        .build(),
    );
    // Group ops into steps: each LLM call opens a step that also holds the tools after it.
    let mut step_no = 0u32;
    let mut i = 0;
    while i < run.ops.len() {
        let Op::Llm(c) = &run.ops[i] else {
            i += 1;
            continue;
        };
        step_no += 1;
        let step_id = derived_id(&c.ids.span_id, "step");
        let mut j = i + 1;
        let mut step_end = c.end_ns;
        while j < run.ops.len() {
            match &run.ops[j] {
                Op::Tool(t) => {
                    step_end = t.end_ns;
                    j += 1;
                }
                _ => break,
            }
        }
        let mut sa = Attrs::new();
        sa.str("gen_ai.operation.name", "agent_step");
        out.push(
            SpanB::new(
                &c.ids.trace_id,
                &step_id,
                &run.ids.span_id,
                &format!("step {step_no}"),
                span_kind::INTERNAL,
            )
            .time(c.start_ns, step_end)
            .attrs(sa.done())
            .build(),
        );
        out.push(v7_chat(c, &step_id, opts));
        for op in &run.ops[i + 1..j] {
            if let Op::Tool(t) = op {
                out.push(v7_tool(t, &step_id, opts));
                if let Some(sub) = &t.subagent {
                    v7_run(sub, &t.ids.span_id, opts, out);
                }
            }
        }
        i = j;
    }
}

fn v7_chat(c: &LlmCall, parent: &[u8], opts: &Opts) -> Span {
    let mut a = Attrs::new();
    a.str("gen_ai.operation.name", "chat")
        .str("gen_ai.provider.name", c.provider.otel_name())
        .str("gen_ai.request.model", &c.request_model)
        .int("gen_ai.request.max_tokens", c.max_tokens)
        .dbl("gen_ai.request.temperature", c.temperature);
    if opts.content {
        if let Some(sys) = &c.system {
            a.json("gen_ai.system_instructions", &otel_system_json(sys));
        }
        a.json("gen_ai.input.messages", &otel_msgs_json(&c.input));
        if !c.tools.is_empty() {
            a.json("gen_ai.tool.definitions", &otel_tool_defs_json(&c.tools));
        }
    }
    #[allow(clippy::cast_precision_loss, reason = "durations")]
    let dur = (c.end_ns - c.start_ns) as f64 / 1e9;
    if let Some(u) = &c.usage {
        a.strs("gen_ai.response.finish_reasons", &[c.finish.otel()])
            .str("gen_ai.response.id", &c.response_id)
            .str("gen_ai.response.model", &c.response_model)
            .int("gen_ai.usage.input_tokens", u.input)
            .int("gen_ai.usage.output_tokens", u.output)
            .int("gen_ai.usage.cache_read.input_tokens", u.cache_read)
            .int("gen_ai.usage.cache_creation.input_tokens", u.cache_write);
    }
    a.dbl("gen_ai.client.operation.duration", dur);
    if c.stream
        && let Some(t) = c.ttft_ns
    {
        #[allow(clippy::cast_precision_loss, reason = "durations")]
        a.dbl(
            "gen_ai.client.operation.time_to_first_chunk",
            t as f64 / 1e9,
        );
    }
    if opts.content
        && let Some(o) = &c.output
    {
        a.json(
            "gen_ai.output.messages",
            &J::Array(vec![otel_msg_json(o, Some(c.finish.otel()))]),
        );
    }
    a.str("server.address", c.provider.server_address())
        .int("server.port", 443);
    let sb = SpanB::new(
        &c.ids.trace_id,
        &c.ids.span_id,
        parent,
        &format!("chat {}", c.request_model),
        span_kind::CLIENT,
    )
    .time(c.start_ns, c.end_ns);
    match &c.error {
        Some(e) => err_span(sb, &mut a, c.end_ns, &e.kind, &e.message).build(),
        None => sb.attrs(a.done()).build(),
    }
}

fn v7_tool(t: &ToolExec, parent: &[u8], opts: &Opts) -> Span {
    let mut a = Attrs::new();
    a.str("gen_ai.operation.name", "execute_tool")
        .str("gen_ai.tool.name", &t.name)
        .str("gen_ai.tool.call.id", &t.call_id)
        .str("gen_ai.tool.type", "function");
    if opts.content {
        a.json("gen_ai.tool.call.arguments", &t.arguments);
        if t.error.is_none() {
            a.json("gen_ai.tool.call.result", &t.result);
        }
    }
    #[allow(clippy::cast_precision_loss, reason = "durations")]
    a.dbl(
        "gen_ai.execute_tool.duration",
        (t.end_ns - t.start_ns) as f64 / 1e9,
    );
    let sb = SpanB::new(
        &t.ids.trace_id,
        &t.ids.span_id,
        parent,
        &format!("execute_tool {}", t.name),
        span_kind::INTERNAL,
    )
    .time(t.start_ns, t.end_ns);
    match &t.error {
        Some(e) => err_span(sb, &mut a, t.end_ns, &e.kind, &e.message).build(),
        None => sb.attrs(a.done()).build(),
    }
}

/// AI SDK provider-level message list (`ai.prompt.messages`).
fn ai_sdk_messages(c: &LlmCall) -> J {
    let mut out = Vec::new();
    if let Some(sys) = &c.system {
        out.push(json!({"role": "system", "content": sys.as_str()}));
    }
    for m in &c.input {
        let parts: Vec<J> = m
            .parts
            .iter()
            .map(|p| match p {
                Part::Text(t) => json!({"type": "text", "text": t}),
                Part::Reasoning(t) => json!({"type": "reasoning", "text": t}),
                Part::ToolCall { id, name, arguments } => json!({"type": "tool-call", "toolCallId": id, "toolName": name, "input": arguments}),
                Part::ToolResult { id, name, response } => json!({"type": "tool-result", "toolCallId": id, "toolName": name, "output": {"type": "json", "value": response}}),
                Part::Blob { mime_type, data, .. } => json!({"type": "file", "mediaType": mime_type, "data": base64_of(data)}),
                Part::Uri { mime_type, uri, .. } => json!({"type": "file", "mediaType": mime_type, "data": uri}),
            })
            .collect();
        out.push(json!({"role": m.role.as_str(), "content": parts}));
    }
    J::Array(out)
}

fn base64_of(d: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(d)
}

fn ai_tool_calls(m: &Message) -> J {
    J::Array(
        m.tool_calls()
            .map(|(id, name, args)| json!({"toolCallType": "function", "toolCallId": id, "toolName": name, "input": args.to_string()}))
            .collect(),
    )
}

#[allow(
    clippy::too_many_lines,
    reason = "two legacy versions share one span builder"
)]
fn vercel_legacy(sessions: &[Session], opts: &Opts, v6: bool) -> Rendered {
    let app = app_of(sessions);
    let resource = node_resource(app, &[]);
    let sc = scope("ai", "");
    let op_root = if v6 {
        "ai.streamText"
    } else {
        "ai.generateText"
    };
    let op_call = if v6 {
        "ai.streamText.doStream"
    } else {
        "ai.generateText.doGenerate"
    };
    let function_id = "chat-agent";
    let mut turns: Vec<TurnSpans> = Vec::new();
    for sess in sessions {
        for turn in &sess.turns {
            let mut spans: Vec<Span> = Vec::new();
            let run = &turn.root;
            let calls = run.llm_calls();
            let Some(first) = calls.first() else { continue };
            let common = |a: &mut Attrs, op: &str, c: &LlmCall| {
                a.str("operation.name", format!("{op} {function_id}"))
                    .str("resource.name", function_id)
                    .str("ai.operationId", op)
                    .str("ai.telemetry.functionId", function_id)
                    .str("ai.telemetry.metadata.sessionId", &sess.conversation_id)
                    .str("ai.telemetry.metadata.userId", &sess.user_id)
                    .str("ai.model.id", &c.request_model)
                    .str("ai.model.provider", vercel_provider(c.provider))
                    .int("ai.settings.maxRetries", 2)
                    .int("ai.settings.maxOutputTokens", c.max_tokens);
            };
            let usage_attrs = |a: &mut Attrs, u: &crate::model::Usage| {
                if v6 {
                    a.int("ai.usage.inputTokens", u.input)
                        .int("ai.usage.outputTokens", u.output)
                        .int("ai.usage.totalTokens", u.total())
                        .int("ai.usage.reasoningTokens", u.reasoning)
                        .int("ai.usage.cachedInputTokens", u.cache_read)
                        .int(
                            "ai.usage.inputTokenDetails.noCacheTokens",
                            u.uncached_input(),
                        )
                        .int("ai.usage.inputTokenDetails.cacheReadTokens", u.cache_read)
                        .int("ai.usage.inputTokenDetails.cacheWriteTokens", u.cache_write)
                        .int(
                            "ai.usage.outputTokenDetails.textTokens",
                            u.output - u.reasoning,
                        )
                        .int("ai.usage.outputTokenDetails.reasoningTokens", u.reasoning);
                } else {
                    a.int("ai.usage.promptTokens", u.input)
                        .int("ai.usage.completionTokens", u.output);
                }
            };
            // Root span.
            let root_id = run.ids.span_id.clone();
            let mut ra = Attrs::new();
            common(&mut ra, op_root, first);
            if opts.content {
                let msgs: Vec<J> = ai_sdk_messages(first).as_array().map_or_default(|v| {
                    v.iter()
                        .filter(|m| m["role"] != "system")
                        .cloned()
                        .collect()
                });
                ra.json(
                    "ai.prompt",
                    &json!({"system": first.system.as_ref().map(|s| s.as_str()), "messages": msgs}),
                );
                if let Some(o) = calls.last().and_then(|c| c.output.as_ref()) {
                    ra.str("ai.response.text", o.joined_text());
                }
            }
            if let Some(l) = calls.last() {
                ra.str("ai.response.finishReason", l.finish.openai());
            }
            usage_attrs(&mut ra, &run.usage());
            spans.push(
                SpanB::new(
                    &run.ids.trace_id,
                    &root_id,
                    &[],
                    op_root,
                    span_kind::INTERNAL,
                )
                .time(run.start_ns, run.end_ns)
                .attrs(ra.done())
                .build(),
            );
            for op in &run.ops {
                match op {
                    Op::Llm(c) => {
                        let mut a = Attrs::new();
                        common(&mut a, op_call, c);
                        if opts.content {
                            a.json("ai.prompt.messages", &ai_sdk_messages(c));
                            a.strs(
                                "ai.prompt.tools",
                                &c.tools
                                    .iter()
                                    .map(|t| json!({"type": "function", "name": t.name, "description": t.description, "inputSchema": t.parameters}).to_string())
                                    .collect::<Vec<_>>(),
                            );
                            a.json("ai.prompt.toolChoice", &json!({"type": "auto"}));
                        }
                        a.str("gen_ai.system", vercel_provider(c.provider))
                            .str("gen_ai.request.model", &c.request_model)
                            .dbl("gen_ai.request.temperature", c.temperature)
                            .int("gen_ai.request.max_tokens", c.max_tokens);
                        let mut sb = SpanB::new(
                            &c.ids.trace_id,
                            &c.ids.span_id,
                            &root_id,
                            op_call,
                            span_kind::INTERNAL,
                        )
                        .time(c.start_ns, c.end_ns);
                        if let (Some(u), Some(o)) = (&c.usage, &c.output) {
                            if opts.content {
                                a.str("ai.response.text", o.joined_text());
                                if o.tool_calls().next().is_some() {
                                    a.json("ai.response.toolCalls", &ai_tool_calls(o));
                                }
                            }
                            a.str("ai.response.finishReason", c.finish.openai())
                                .str("ai.response.id", &c.response_id)
                                .str("ai.response.model", &c.response_model)
                                .str("ai.response.timestamp", iso_ms(c.start_ns));
                            let meta = match c.provider {
                                Provider::Anthropic | Provider::Bedrock => {
                                    json!({"anthropic": {"cacheCreationInputTokens": u.cache_write, "cacheReadInputTokens": u.cache_read}})
                                }
                                _ => {
                                    json!({"openai": {"cachedPromptTokens": u.cache_read, "reasoningTokens": u.reasoning}})
                                }
                            };
                            a.json("ai.response.providerMetadata", &meta);
                            usage_attrs(&mut a, u);
                            a.strs("gen_ai.response.finish_reasons", &[c.finish.openai()])
                                .str("gen_ai.response.id", &c.response_id)
                                .str("gen_ai.response.model", &c.response_model)
                                .int("gen_ai.usage.input_tokens", u.input)
                                .int("gen_ai.usage.output_tokens", u.output);
                            if v6 {
                                let ttft = c.ttft_ns.unwrap_or(0);
                                #[allow(clippy::cast_precision_loss, reason = "ms")]
                                let ms_first = ttft as f64 / 1e6;
                                #[allow(clippy::cast_precision_loss, reason = "ms")]
                                let ms_finish = (c.end_ns - c.start_ns) as f64 / 1e6;
                                #[allow(clippy::cast_precision_loss, reason = "rate")]
                                let tps = (u.output as f64 * 1000.0 / ms_finish.max(1.0) * 10.0)
                                    .round()
                                    / 10.0;
                                a.dbl("ai.response.msToFirstChunk", ms_first)
                                    .dbl("ai.response.msToFinish", ms_finish)
                                    .dbl("ai.response.avgOutputTokensPerSecond", tps);
                                sb = sb
                                    .event(
                                        c.start_ns + ttft,
                                        "ai.stream.firstChunk",
                                        vec![kv(
                                            "ai.response.msToFirstChunk",
                                            crate::otlp::build::dbl(ms_first),
                                        )],
                                    )
                                    .event(c.end_ns, "ai.stream.finish", Vec::new());
                            }
                        }
                        let sp = match &c.error {
                            Some(e) => sb
                                .attrs(a.done())
                                .error(c.end_ns, &e.kind, &e.message)
                                .build(),
                            None => sb.attrs(a.done()).build(),
                        };
                        spans.push(sp);
                    }
                    Op::Tool(t) => {
                        let mut a = Attrs::new();
                        a.str("operation.name", format!("ai.toolCall {function_id}"))
                            .str("resource.name", function_id)
                            .str("ai.operationId", "ai.toolCall")
                            .str("ai.telemetry.functionId", function_id)
                            .str("ai.toolCall.name", &t.name)
                            .str("ai.toolCall.id", &t.call_id);
                        if opts.content {
                            a.json("ai.toolCall.args", &t.arguments);
                            if t.error.is_none() {
                                a.json("ai.toolCall.result", &t.result);
                            }
                        }
                        let sb = SpanB::new(
                            &t.ids.trace_id,
                            &t.ids.span_id,
                            &root_id,
                            "ai.toolCall",
                            span_kind::INTERNAL,
                        )
                        .time(t.start_ns, t.end_ns);
                        spans.push(match &t.error {
                            Some(e) => sb
                                .attrs(a.done())
                                .error(t.end_ns, &e.kind, &e.message)
                                .build(),
                            None => sb.attrs(a.done()).build(),
                        });
                    }
                    _ => {}
                }
            }
            turns.push(spans.into_iter().map(|sp| (0, sp)).collect());
        }
    }
    let mut bundle = Bundle::default();
    emit_traces(&mut bundle, opts, "traces", &resource, &[sc], turns);
    let notes = if v6 {
        vec![
            "Vercel AI SDK v6 streamText (also v7 LegacyOpenTelemetry): ai.streamText > ai.streamText.doStream + ai.toolCall; usage ai.usage.inputTokens (incl. cache), ai.usage.inputTokenDetails.cacheReadTokens / cacheWriteTokens; ai.stream.firstChunk event.",
            "Root span repeats totals: sum usage from doStream spans only. Session id by convention in ai.telemetry.metadata.sessionId.",
        ]
    } else {
        vec![
            "Vercel AI SDK v5 generateText: ai.generateText > ai.generateText.doGenerate + ai.toolCall (toolCall is a child of the root in v5+); usage ai.usage.promptTokens / completionTokens (generateText still uses the old names in v5).",
            "Cache read only inside ai.response.providerMetadata ({\"openai\":{\"cachedPromptTokens\":N}}). No reasoning count outside providerMetadata.",
        ]
    };
    Rendered {
        bundle,
        caps: Caps {
            content: opts.content,
            reasoning: v6,
            cache_write: v6,
            ..Caps::FULL
        },
        notes,
    }
}

// ------------------------------------------------------------------ Langfuse

fn langfuse(sessions: &[Session], opts: &Opts) -> Rendered {
    let app = app_of(sessions);
    let resource = service_resource(
        app,
        &[
            ("langfuse.environment", "production"),
            ("langfuse.release", "v1.4.2"),
        ],
    );
    let sc = scope("langfuse-sdk", "5.3.0");
    let mut turns: Vec<TurnSpans> = Vec::new();
    for sess in sessions {
        for turn in &sess.turns {
            let mut spans = Vec::new();
            let trace_attrs = |a: &mut Attrs| {
                a.str("langfuse.environment", "production")
                    .str("session.id", &sess.conversation_id)
                    .str("user.id", &sess.user_id)
                    .str("langfuse.trace.name", "support-chat")
                    .strs("langfuse.trace.tags", &["beta"])
                    .str("langfuse.trace.metadata.tenant", "\"acme\"")
                    .str("langfuse.version", "agent-v3");
            };
            walk(&turn.root, &[], &mut |node, parent| {
                let (ids, start, end, name, ty) = match node {
                    Node::Agent(run, _) => {
                        let ty = if run.is_agent { "agent" } else { "span" };
                        (&run.ids, run.start_ns, run.end_ns, run.name.clone(), ty)
                    }
                    Node::Llm(c) => (
                        &c.ids,
                        c.start_ns,
                        c.end_ns,
                        "chat-completion".to_owned(),
                        "generation",
                    ),
                    Node::Tool(t) => (&t.ids, t.start_ns, t.end_ns, t.name.clone(), "tool"),
                    _ => return None,
                };
                let mut a = Attrs::new();
                a.str("langfuse.observation.type", ty);
                trace_attrs(&mut a);
                let mut level_error: Option<String> = None;
                match node {
                    Node::Agent(run, _) => {
                        if opts.content {
                            a.json(
                                "langfuse.observation.input",
                                &json!({"question": first_user_text(run)}),
                            )
                            .str("langfuse.observation.output", final_text(run));
                        }
                    }
                    Node::Llm(c) => {
                        a.str("langfuse.observation.model.name", &c.request_model)
                            .json(
                                "langfuse.observation.model.parameters",
                                &json!({"temperature": c.temperature, "max_tokens": c.max_tokens}),
                            );
                        if opts.content {
                            a.json("langfuse.observation.input", &openai_messages(c, true));
                            if let Some(o) = &c.output {
                                a.json(
                                    "langfuse.observation.output",
                                    openai_message(o).first().unwrap_or(&J::Null),
                                );
                            }
                        }
                        if let Some(u) = &c.usage {
                            let mut ud = serde_json::Map::new();
                            ud.insert("input".into(), J::from(u.uncached_input()));
                            ud.insert("output".into(), J::from(u.output - u.reasoning));
                            if u.cache_read > 0 {
                                ud.insert("input_cached_tokens".into(), J::from(u.cache_read));
                            }
                            if u.cache_write > 0 {
                                ud.insert("input_cache_creation".into(), J::from(u.cache_write));
                            }
                            if u.reasoning > 0 {
                                ud.insert("output_reasoning_tokens".into(), J::from(u.reasoning));
                            }
                            ud.insert("total".into(), J::from(u.total()));
                            a.json("langfuse.observation.usage_details", &J::Object(ud))
                                .json(
                                    "langfuse.observation.cost_details",
                                    &json!({"total": c.cost_usd}),
                                );
                            if let Some(t) = c.ttft_ns {
                                a.json(
                                    "langfuse.observation.completion_start_time",
                                    &J::String(iso_us(c.start_ns + t)),
                                );
                            }
                        }
                        if let Some(e) = &c.error {
                            level_error = Some(e.message.clone());
                        }
                    }
                    Node::Tool(t) => {
                        if opts.content {
                            a.json("langfuse.observation.input", &t.arguments);
                            if t.error.is_none() {
                                a.json("langfuse.observation.output", &t.result);
                            }
                        }
                        if let Some(e) = &t.error {
                            level_error = Some(e.message.clone());
                        }
                    }
                    _ => {}
                }
                if let Some(msg) = &level_error {
                    a.str("langfuse.observation.level", "ERROR")
                        .str("langfuse.observation.status_message", msg.as_str());
                }
                let sb = SpanB::new(
                    &ids.trace_id,
                    &ids.span_id,
                    parent,
                    &name,
                    span_kind::INTERNAL,
                )
                .time(start, end);
                let sp = match &level_error {
                    Some(m) => sb.attrs(a.done()).error(end, "Exception", m).build(),
                    None => sb.attrs(a.done()).build(),
                };
                spans.push((0, sp));
                Some(ids.span_id.clone())
            });
            turns.push(spans);
        }
    }
    let mut bundle = Bundle::default();
    emit_traces(&mut bundle, opts, "traces", &resource, &[sc], turns);
    Rendered {
        bundle,
        caps: Caps {
            content: opts.content,
            cost: true,
            ..Caps::FULL
        },
        notes: vec![
            "Langfuse Python SDK v5: langfuse.observation.type generation/agent/tool/span; trace-level keys (session.id, user.id, langfuse.trace.*) propagated onto every span.",
            "usage_details uses Langfuse's canonical keys: input = UNCACHED input, input_cached_tokens, input_cache_creation, output = output without reasoning, output_reasoning_tokens, total. Convert before comparing with the OTel convention.",
            "Metadata values are JSON-encoded in v5 (\"\\\"acme\\\"\"); completion_start_time is a JSON string. Exported as protobuf by the SDK (JSON here for readability).",
        ],
    }
}

// ------------------------------------------------------------------ Logfire

fn logfire(sessions: &[Session], opts: &Opts, v2: bool) -> Rendered {
    let app = app_of(sessions);
    let resource = service_resource(
        app,
        &[
            ("deployment.environment.name", "prod"),
            ("logfire.version", "6.1.0"),
        ],
    );
    let sc = scope("logfire.anthropic", "6.1.0");
    let mut turns: Vec<TurnSpans> = Vec::new();
    for sess in sessions {
        for c in sess.llm_calls() {
            let mut spans = Vec::new();
            let tmpl = "Message with {request_data[model]!r}";
            let msg = format!("Message with '{}'", c.request_model);
            let mut a = Attrs::new();
            a.str("logfire.msg_template", tmpl)
                .str("logfire.msg", &msg)
                .str("logfire.span_type", "span")
                .strs("logfire.tags", &["LLM"])
                .bool("async", false)
                .str("gen_ai.system", "anthropic");
            if v2 {
                a.str("gen_ai.provider.name", "anthropic")
                    .str("gen_ai.operation.name", "chat")
                    .str("gen_ai.request.model", &c.request_model)
                    .int("gen_ai.request.max_tokens", c.max_tokens)
                    .dbl("gen_ai.request.temperature", c.temperature);
                a.json("request_data", &json!({"model": c.request_model}));
                if opts.content {
                    if let Some(sys) = &c.system {
                        a.json("gen_ai.system_instructions", &otel_system_json(sys));
                    }
                    a.json("gen_ai.input.messages", &otel_msgs_json(&c.input));
                    if let Some(o) = &c.output {
                        a.json(
                            "gen_ai.output.messages",
                            &J::Array(vec![otel_msg_json(o, Some(c.finish.anthropic()))]),
                        );
                    }
                }
                if let Some(u) = &c.usage {
                    a.str("gen_ai.response.id", &c.response_id)
                        .str("gen_ai.response.model", &c.response_model)
                        .strs("gen_ai.response.finish_reasons", &[c.finish.anthropic()])
                        .int("gen_ai.usage.input_tokens", u.input)
                        .int("gen_ai.usage.output_tokens", u.output);
                    if u.cache_read > 0 {
                        a.int("gen_ai.usage.cache_read.input_tokens", u.cache_read);
                    }
                    if u.cache_write > 0 {
                        a.int("gen_ai.usage.cache_creation.input_tokens", u.cache_write);
                    }
                    a.json("gen_ai.usage.raw", &super::anthropic_usage(c));
                    a.dbl("operation.cost", c.cost_usd);
                }
                a.json("logfire.json_schema", &json!({"type": "object", "properties": {"request_data": {"type": "object"}, "gen_ai.input.messages": {"type": "array"}, "gen_ai.output.messages": {"type": "array"}, "gen_ai.system_instructions": {"type": "array"}, "gen_ai.usage.raw": {"type": "object"}}}));
            } else {
                if opts.content {
                    a.json("request_data", &super::anthropic_request(c));
                } else {
                    a.json("request_data", &json!({"model": c.request_model}));
                }
                if c.usage.is_some() {
                    let mut resp = super::anthropic_response(c);
                    if !opts.content {
                        resp["content"] = J::Array(Vec::new());
                    }
                    a.json(
                        "response_data",
                        &json!({"message": resp, "usage": super::anthropic_usage(c)}),
                    );
                    a.dbl("operation.cost", c.cost_usd);
                }
                a.json("logfire.json_schema", &json!({"type": "object", "properties": {"request_data": {"type": "object"}, "response_data": {"type": "object"}}}));
            }
            let end = if c.stream {
                c.start_ns + c.ttft_ns.unwrap_or(0)
            } else {
                c.end_ns
            };
            let sb = SpanB::new(
                &c.ids.trace_id,
                &c.ids.span_id,
                &[],
                tmpl,
                span_kind::CLIENT,
            )
            .time(c.start_ns, end);
            let sp = match &c.error {
                Some(e) => err_span(sb, &mut a, end, &e.kind, &e.message).build(),
                None => sb.attrs(a.done()).build(),
            };
            spans.push((0, sp));
            if c.stream {
                // The stream finishes after the request span: a zero-duration log-type span.
                #[allow(clippy::cast_precision_loss, reason = "seconds")]
                let secs = (c.end_ns - c.start_ns) as f64 / 1e9;
                let mut la = Attrs::new();
                la.str(
                    "logfire.msg_template",
                    "streaming response from {request_data[model]!r} took {duration:.2f}s",
                )
                .str(
                    "logfire.msg",
                    format!(
                        "streaming response from '{}' took {secs:.2}s",
                        c.request_model
                    ),
                )
                .str("logfire.span_type", "log")
                .int("logfire.level_num", 9)
                .dbl("duration", secs)
                .json("request_data", &json!({"model": c.request_model}));
                if let Some(u) = &c.usage {
                    la.int("gen_ai.usage.input_tokens", u.input)
                        .int("gen_ai.usage.output_tokens", u.output);
                }
                let id = derived_id(&c.ids.span_id, "stream-log");
                spans.push((
                    0,
                    SpanB::new(
                        &c.ids.trace_id,
                        &id,
                        &[],
                        "streaming response from {request_data[model]!r} took {duration:.2f}s",
                        span_kind::INTERNAL,
                    )
                    .time(c.end_ns, c.end_ns)
                    .attrs(la.done())
                    .build(),
                ));
            }
            turns.push(spans);
        }
    }
    let mut bundle = Bundle::default();
    emit_traces(&mut bundle, opts, "traces", &resource, &[sc], turns);
    let notes = if v2 {
        vec![
            "Logfire instrument_anthropic version 2: GenAI attributes as JSON strings, gen_ai.usage.input_tokens normalised to include cache, gen_ai.usage.raw keeps the Anthropic usage object, operation.cost in USD.",
            "Span name is the unformatted message template; logfire.json_schema lists JSON-encoded attributes. Scope name logfire.anthropic is UNVERIFIED.",
        ]
    } else {
        vec![
            "Logfire instrument_anthropic version 1: full request body in request_data, full response in response_data; tokens only inside response_data.usage, where Anthropic input_tokens EXCLUDES cache read and cache write.",
        ]
    };
    Rendered {
        bundle,
        caps: Caps {
            content: opts.content,
            cost: true,
            reasoning: false,
            conversation_id: false,
            tools: false,
            ..Caps::FULL
        },
        notes,
    }
}

// ------------------------------------------------------------------ Pydantic AI

fn pai_messages(c: &LlmCall) -> J {
    // Pydantic AI GenAI format: tool results ride in user messages as tool_call_response parts
    // (instrumentation version 5).
    J::Array(
        c.input
            .iter()
            .map(|m| {
                if m.role == Role::Tool {
                    let parts: Vec<J> = m
                        .parts
                        .iter()
                        .filter_map(|p| match p {
                            Part::ToolResult { id, name, response } => Some(json!({"type": "tool_call_response", "id": id, "name": name, "response": response})),
                            _ => None,
                        })
                        .collect();
                    json!({"role": "user", "parts": parts})
                } else {
                    otel_msg_json(m, None)
                }
            })
            .collect(),
    )
}

#[allow(clippy::too_many_lines, reason = "three span types of one source")]
fn pydantic_ai(sessions: &[Session], opts: &Opts) -> Rendered {
    let app = app_of(sessions);
    let resource = service_resource(app, &[]);
    let sc = scope("pydantic-ai", "2.78.0");
    let mut turns: Vec<TurnSpans> = Vec::new();
    for sess in sessions {
        for turn in &sess.turns {
            let mut spans = Vec::new();
            // Agent context of the innermost run, for attributes copied from baggage.
            let mut stack: Vec<(String, String, String)> = Vec::new();
            walk(&turn.root, &[], &mut |node, parent| match node {
                Node::Agent(run, depth) => {
                    let conv = if depth == 0 {
                        sess.conversation_id.clone()
                    } else {
                        format!("{}-{}", sess.conversation_id, run.name)
                    };
                    let call_id = format!("run_{}", crate::rng::hex(&run.ids.span_id));
                    stack.truncate(depth);
                    stack.push((run.name.clone(), call_id.clone(), conv.clone()));
                    let mut a = Attrs::new();
                    a.str("gen_ai.operation.name", "invoke_agent")
                        .str("gen_ai.agent.name", &run.name)
                        .str("agent_name", &run.name)
                        .str("model_name", &run.model)
                        .str("gen_ai.agent.call.id", &call_id)
                        .str("gen_ai.conversation.id", &conv);
                    if depth > 0 {
                        a.str("pydantic_ai.root_conversation_id", &sess.conversation_id);
                    }
                    a.str("logfire.msg", format!("{} run", run.name));
                    let calls = run.llm_calls_direct();
                    if opts.content {
                        if let Some(sys) = calls.first().and_then(|c| c.system.as_ref()) {
                            a.json("gen_ai.system_instructions", &otel_system_json(sys));
                        }
                        if let Some(last) = calls.last() {
                            let mut all = pai_messages(last);
                            if let (Some(arr), Some(o)) = (all.as_array_mut(), &last.output) {
                                arr.push(otel_msg_json(o, Some(last.finish.openai())));
                            }
                            a.json("pydantic_ai.all_messages", &all)
                                .int("pydantic_ai.new_message_index", 0);
                            a.str("final_result", final_text(run));
                        }
                    }
                    let u = run.usage_direct();
                    a.int("gen_ai.aggregated_usage.input_tokens", u.input)
                        .int("gen_ai.aggregated_usage.output_tokens", u.output);
                    if u.cache_read > 0 {
                        a.int(
                            "gen_ai.aggregated_usage.cache_read.input_tokens",
                            u.cache_read,
                        )
                        .int(
                            "gen_ai.aggregated_usage.details.cache_read_tokens",
                            u.cache_read,
                        );
                    }
                    if u.cache_write > 0 {
                        a.int(
                            "gen_ai.aggregated_usage.cache_creation.input_tokens",
                            u.cache_write,
                        )
                        .int(
                            "gen_ai.aggregated_usage.details.cache_write_tokens",
                            u.cache_write,
                        );
                    }
                    a.json("logfire.json_schema", &json!({"type": "object", "properties": {"pydantic_ai.all_messages": {"type": "array"}, "gen_ai.system_instructions": {"type": "array"}, "final_result": {"type": "object"}}}));
                    spans.push((
                        0,
                        SpanB::new(
                            &run.ids.trace_id,
                            &run.ids.span_id,
                            parent,
                            &format!("invoke_agent {}", run.name),
                            span_kind::INTERNAL,
                        )
                        .time(run.start_ns, run.end_ns)
                        .attrs(a.done())
                        .build(),
                    ));
                    Some(run.ids.span_id.clone())
                }
                Node::Llm(c) => {
                    let mut a = Attrs::new();
                    a.str("gen_ai.operation.name", "chat")
                        .str("gen_ai.system", c.provider.legacy_system())
                        .str("gen_ai.provider.name", c.provider.otel_name())
                        .str("gen_ai.request.model", &c.request_model)
                        .int("gen_ai.request.max_tokens", c.max_tokens)
                        .dbl("gen_ai.request.temperature", c.temperature)
                        .str("server.address", c.provider.server_address())
                        .int("server.port", 443)
                        .json("model_request_parameters", &json!({"function_tools": c.tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>(), "allow_text_output": true}));
                    if opts.content {
                        if !c.tools.is_empty() {
                            a.json("gen_ai.tool.definitions", &otel_tool_defs_json(&c.tools));
                        }
                        a.json("gen_ai.input.messages", &pai_messages(c));
                        if let Some(o) = &c.output {
                            a.json(
                                "gen_ai.output.messages",
                                &J::Array(vec![otel_msg_json(o, Some(c.finish.openai()))]),
                            );
                        }
                        if let Some(sys) = &c.system {
                            a.json("gen_ai.system_instructions", &otel_system_json(sys));
                        }
                    }
                    if let Some(u) = &c.usage {
                        a.str("gen_ai.response.model", &c.response_model)
                            .str("gen_ai.response.id", &c.response_id)
                            .strs("gen_ai.response.finish_reasons", &[c.finish.openai()])
                            .int("gen_ai.usage.input_tokens", u.input)
                            .int("gen_ai.usage.output_tokens", u.output);
                        if u.cache_read > 0 {
                            a.int("gen_ai.usage.cache_read.input_tokens", u.cache_read)
                                .int("gen_ai.usage.details.cache_read_tokens", u.cache_read);
                        }
                        if u.cache_write > 0 {
                            a.int("gen_ai.usage.cache_creation.input_tokens", u.cache_write)
                                .int("gen_ai.usage.details.cache_write_tokens", u.cache_write);
                        }
                        if u.reasoning > 0 {
                            a.int("gen_ai.usage.details.reasoning_tokens", u.reasoning);
                        }
                        a.dbl("operation.cost", c.cost_usd);
                    }
                    if let Some((name, call_id, conv)) = stack.last() {
                        a.str("gen_ai.agent.name", name)
                            .str("gen_ai.agent.call.id", call_id)
                            .str("gen_ai.conversation.id", conv);
                    }
                    let sb = SpanB::new(
                        &c.ids.trace_id,
                        &c.ids.span_id,
                        parent,
                        &format!("chat {}", c.request_model),
                        span_kind::CLIENT,
                    )
                    .time(c.start_ns, c.end_ns);
                    spans.push((
                        0,
                        match &c.error {
                            Some(e) => err_span(sb, &mut a, c.end_ns, &e.kind, &e.message).build(),
                            None => sb.attrs(a.done()).build(),
                        },
                    ));
                    None
                }
                Node::Tool(t) => {
                    let mut a = Attrs::new();
                    a.str("gen_ai.operation.name", "execute_tool")
                        .str("gen_ai.tool.name", &t.name)
                        .str("gen_ai.tool.call.id", &t.call_id)
                        .str("logfire.msg", format!("running tool: {}", t.name));
                    if opts.content {
                        a.json("gen_ai.tool.call.arguments", &t.arguments);
                        if t.error.is_none() {
                            a.json("gen_ai.tool.call.result", &t.result);
                        }
                    }
                    if let Some((name, call_id, conv)) = stack.last() {
                        a.str("gen_ai.agent.name", name)
                            .str("gen_ai.agent.call.id", call_id)
                            .str("gen_ai.conversation.id", conv);
                    }
                    let sb = SpanB::new(
                        &t.ids.trace_id,
                        &t.ids.span_id,
                        parent,
                        &format!("execute_tool {}", t.name),
                        span_kind::INTERNAL,
                    )
                    .time(t.start_ns, t.end_ns);
                    spans.push((
                        0,
                        match &t.error {
                            Some(e) => {
                                a.str("pydantic_ai.tool.failure_stage", "execution");
                                err_span(sb, &mut a, t.end_ns, &e.kind, &e.message).build()
                            }
                            None => sb.attrs(a.done()).build(),
                        },
                    ));
                    Some(t.ids.span_id.clone())
                }
                _ => None,
            });
            turns.push(spans);
        }
    }
    let mut bundle = Bundle::default();
    emit_traces(
        &mut bundle,
        opts,
        "traces",
        &resource,
        std::slice::from_ref(&sc),
        turns,
    );
    let mut metrics = genai_metrics(sessions, MetricGen::Legacy { system_key: false });
    metrics.retain(|m| m.name == "gen_ai.client.token.usage");
    let start = sessions.iter().map(|s| s.start_ns).min().unwrap_or(0);
    let end = sessions.iter().map(|s| s.end_ns).max().unwrap_or(0) + NS_PER_S;
    let costs: Vec<f64> = sessions
        .iter()
        .flat_map(Session::llm_calls)
        .filter(|c| c.usage.is_some())
        .map(|c| c.cost_usd)
        .collect();
    let cost_attrs: Vec<KeyValue> = vec![kv("gen_ai.operation.name", s("chat"))];
    metrics.push(histogram_metric(
        "operation.cost",
        "{USD}",
        "Monetary cost",
        temporality::CUMULATIVE,
        vec![histogram_point(
            cost_attrs,
            start,
            end,
            &[0.001, 0.01, 0.1, 1.0],
            &costs,
        )],
    ));
    bundle.push(
        "metrics",
        Payload::Metrics(metrics_request(resource, sc, metrics)),
    );
    Rendered {
        bundle,
        caps: Caps {
            content: opts.content,
            cost: true,
            ..Caps::FULL
        },
        notes: vec![
            "Pydantic AI 2.x (instrumentation version 5): invoke_agent {name} > chat {model} + execute_tool {tool}; sub-agents nest under execute_tool with their own gen_ai.conversation.id and pydantic_ai.root_conversation_id.",
            "Agent spans carry gen_ai.aggregated_usage.* for their own run: sum tokens from chat spans only.",
            "operation.cost (USD) on chat spans; gen_ai.usage.details.* never repeats a first-class key except the back-compat cache_*_tokens.",
        ],
    }
}
