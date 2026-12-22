//! Agent frameworks: OpenAI Agents SDK, LangGraph via LangSmith, CrewAI,
//! Google ADK, Microsoft Agent Framework, Strands Agents and Mastra.

use serde_json::{Value as J, json};

use super::libraries::{oi_llm_attrs, oi_tool_span};
use super::{
    Node, Opts, Rendered, Source, TurnSpans, derived_id, emit_traces, node_resource,
    openai_message, openai_messages, otel_msg_json, otel_msgs_json, otel_system_json,
    otel_tool_defs_json, python_dict, result_text, service_resource, step_end, steps, walk,
};
use crate::emit::{Bundle, Payload};
use crate::expected::Caps;
use crate::model::{AgentRun, LlmCall, Message, Op, Part, Role, Session, ToolExec};
use crate::otlp::build::{
    Attrs, DURATION_BOUNDS, SpanB, TOKEN_BOUNDS, histogram_metric, histogram_point,
    metrics_request, point_int, scope, sum_metric,
};
use crate::otlp::{Span, span_kind, temporality};
use crate::rng::hex;
use crate::sources::otel::{MetricGen, genai_metrics};
use crate::time::{NS_PER_MS, NS_PER_S, iso_us_offset};

pub(super) fn render(src: Source, sessions: &[Session], opts: &Opts) -> Rendered {
    match src {
        Source::OpenAiAgentsNative => openai_agents_native(sessions, opts),
        Source::OpenAiAgentsOpenInference => openai_agents_oi(sessions, opts),
        Source::LangSmith => langsmith(sessions, opts),
        Source::CrewAiOpenLlmetry => crewai(sessions, opts),
        Source::AdkV2 => adk(sessions, opts, true),
        Source::AdkV1 => adk(sessions, opts, false),
        Source::AgentFramework => agent_framework(sessions, opts),
        Source::StrandsLegacy => strands(sessions, opts, false),
        Source::StrandsLatest => strands(sessions, opts, true),
        _ => mastra(sessions, opts),
    }
}

fn app_of(sessions: &[Session]) -> &str {
    sessions.first().map_or("app", |s| s.app.as_str())
}

fn with_error(sb: SpanB, a: &mut Attrs, end: u64, err: Option<&crate::model::ErrorInfo>) -> Span {
    match err {
        Some(e) => {
            a.str("error.type", &e.kind);
            sb.attrs(a.done()).error(end, &e.kind, &e.message).build()
        }
        None => sb.attrs(a.done()).build(),
    }
}

// ------------------------------------------------------------------ OpenAI Agents SDK

fn oa_span_id(id: &[u8]) -> String {
    format!("span_{}{}", hex(id), &hex(&derived_id(id, "oa"))[..8])
}

#[allow(clippy::too_many_lines, reason = "one exporter, all span types")]
fn openai_agents_native(sessions: &[Session], opts: &Opts) -> Rendered {
    let mut items: Vec<J> = Vec::new();
    for sess in sessions {
        let group = sess.conversation_id.clone();
        for turn in &sess.turns {
            let trace_id = format!("trace_{}", hex(&turn.root.ids.trace_id));
            items.push(json!({"object": "trace", "id": trace_id, "workflow_name": "Customer service", "group_id": group, "metadata": {"user": sess.user_id}}));
            let root = &turn.root;
            let task_id = oa_span_id(&root.ids.span_id);
            let span = |id: &str, parent: Option<&str>, start: u64, end: u64, data: J, error: J| {
                json!({
                    "object": "trace.span",
                    "id": id,
                    "trace_id": trace_id,
                    "parent_id": parent,
                    "started_at": iso_us_offset(start),
                    "ended_at": iso_us_offset(end),
                    "span_data": data,
                    "error": error,
                })
            };
            items.push(span(&task_id, None, root.start_ns, root.end_ns, json!({"type": "custom", "name": "task", "data": {"sdk_span_type": "task", "name": "Customer service"}}), J::Null));
            let mut turn_no = 0u64;
            let mut agents: Vec<&AgentRun> = Vec::new();
            for op in &root.ops {
                if let Op::Agent(a) = op {
                    agents.push(a);
                }
            }
            if agents.is_empty() {
                agents.push(root);
            }
            for (ai, agent) in agents.iter().enumerate() {
                let agent_id = oa_span_id(&agent.ids.span_id);
                let handoffs: Vec<String> = agent
                    .ops
                    .iter()
                    .filter_map(|o| match o {
                        Op::Handoff(h) => Some(h.to.clone()),
                        _ => None,
                    })
                    .collect();
                let tools: Vec<String> = agent
                    .llm_calls_direct()
                    .first()
                    .map_or_default(|c| c.tools.iter().map(|t| t.name.clone()).collect());
                items.push(span(&agent_id, Some(&task_id), agent.start_ns, agent.end_ns, json!({"type": "agent", "name": agent.name, "handoffs": handoffs, "tools": tools, "output_type": "str"}), J::Null));
                if ai == 0 {
                    for op in &root.ops {
                        if let Op::Guardrail(g) = op {
                            let gid = oa_span_id(&g.ids.span_id);
                            items.push(span(&gid, Some(&agent_id), g.start_ns, g.end_ns, json!({"type": "guardrail", "name": g.name, "triggered": g.triggered}), J::Null));
                        }
                    }
                }
                for op in &agent.ops {
                    match op {
                        Op::Llm(c) => {
                            turn_no += 1;
                            let turn_id = oa_span_id(&derived_id(&c.ids.span_id, "turn"));
                            items.push(span(&turn_id, Some(&agent_id), c.start_ns, c.end_ns, json!({"type": "custom", "name": "turn", "data": {"sdk_span_type": "turn", "turn": turn_no, "agent_name": agent.name}}), J::Null));
                            let mut data = serde_json::Map::new();
                            data.insert("type".into(), J::String("generation".into()));
                            if opts.content {
                                data.insert("input".into(), openai_messages(c, true));
                                data.insert(
                                    "output".into(),
                                    J::Array(
                                        c.output.as_ref().map_or_default(|o| openai_message(o)),
                                    ),
                                );
                            }
                            data.insert("model".into(), J::String(c.request_model.clone()));
                            data.insert(
                                "model_config".into(),
                                json!({"temperature": c.temperature}),
                            );
                            if let Some(u) = &c.usage {
                                data.insert(
                                    "usage".into(),
                                    json!({"input_tokens": u.input, "output_tokens": u.output, "details": {"requests": 1, "total_tokens": u.total(), "input_tokens_details": {"cached_tokens": u.cache_read}, "output_tokens_details": {"reasoning_tokens": u.reasoning}}}),
                                );
                            }
                            let err = c.error.as_ref().map_or(J::Null, |e| json!({"message": e.message, "data": {"error": e.kind, "status": e.http_status}}));
                            items.push(span(
                                &oa_span_id(&c.ids.span_id),
                                Some(&turn_id),
                                c.start_ns,
                                c.end_ns,
                                J::Object(data),
                                err,
                            ));
                        }
                        Op::Tool(t) => {
                            let mut data =
                                json!({"type": "function", "name": t.name, "mcp_data": null});
                            if opts.content {
                                data["input"] = J::String(t.arguments.to_string());
                                data["output"] = J::String(result_text(&t.result));
                            }
                            let err = t.error.as_ref().map_or(J::Null, |e| json!({"message": "Error running tool", "data": {"tool_name": t.name, "error": e.message}}));
                            items.push(span(
                                &oa_span_id(&t.ids.span_id),
                                Some(&agent_id),
                                t.start_ns,
                                t.end_ns,
                                data,
                                err,
                            ));
                        }
                        Op::Handoff(h) => {
                            items.push(span(
                                &oa_span_id(&h.ids.span_id),
                                Some(&agent_id),
                                h.at_ns,
                                h.at_ns + NS_PER_MS,
                                json!({"type": "handoff", "from_agent": h.from, "to_agent": h.to}),
                                J::Null,
                            ));
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    let mut bundle = Bundle::default();
    for (i, chunk) in items.chunks(128).enumerate() {
        bundle.push(
            format!("ingest-{i:03}"),
            Payload::Json(json!({"data": chunk})),
        );
    }
    Rendered {
        bundle,
        caps: Caps {
            content: opts.content,
            cache_write: false,
            ..Caps::FULL
        },
        notes: vec![
            "OpenAI Agents SDK native export: POST https://api.openai.com/v1/traces/ingest with {\"data\":[...]} batches of at most 128 items (not OTLP).",
            "Exporter keeps only input_tokens / output_tokens at the top of usage and moves the rest into usage.details; usage only on generation spans; no cache write and no cost.",
            "group_id links the traces of one conversation (session id). Nesting of turn spans under agent spans follows our reading of docs/tracing.md; confirm with a capture.",
        ],
    }
}

fn openai_agents_oi(sessions: &[Session], opts: &Opts) -> Rendered {
    let app = app_of(sessions);
    let resource = service_resource(app, &[]);
    let sc = scope("openinference.instrumentation.openai_agents", "1.4.0");
    let mut turns: Vec<TurnSpans> = Vec::new();
    for sess in sessions {
        let group = sess.conversation_id.clone();
        let oi_sess = sess;
        for turn in &sess.turns {
            let mut spans = Vec::new();
            let mut prev_agent: Option<String> = None;
            walk(&turn.root, &[], &mut |node, parent| match node {
                Node::Agent(run, depth) => {
                    let mut a = Attrs::new();
                    let name = if depth == 0 {
                        "Customer service".to_owned()
                    } else {
                        run.name.clone()
                    };
                    a.str("openinference.span.kind", "AGENT");
                    if depth == 0 {
                        a.str("session.id", &group);
                    } else {
                        a.str("agent.name", &run.name)
                            .str("graph.node.id", &run.name);
                        if let Some(p) = &prev_agent {
                            a.str("graph.node.parent_id", p);
                        }
                        prev_agent = Some(run.name.clone());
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
                        .ok()
                        .build(),
                    ));
                    Some(run.ids.span_id.clone())
                }
                Node::Llm(c) => {
                    let mut a = oi_llm_attrs(c, oi_sess, opts.content, false);
                    let sb = SpanB::new(
                        &c.ids.trace_id,
                        &c.ids.span_id,
                        parent,
                        "response",
                        span_kind::INTERNAL,
                    )
                    .time(c.start_ns, c.end_ns);
                    spans.push((
                        0,
                        match &c.error {
                            Some(e) => sb
                                .attrs(a.done())
                                .error(c.end_ns, &e.kind, &e.message)
                                .build(),
                            None => sb.attrs(a.done()).ok().build(),
                        },
                    ));
                    None
                }
                Node::Tool(t) => {
                    spans.push((0, oi_tool_span(t, parent, oi_sess, opts.content)));
                    Some(t.ids.span_id.clone())
                }
                Node::Handoff(h) => {
                    let mut a = Attrs::new();
                    a.str("openinference.span.kind", "TOOL")
                        .str("input.value", &h.from)
                        .str("output.value", &h.to);
                    spans.push((
                        0,
                        SpanB::new(
                            &h.ids.trace_id,
                            &h.ids.span_id,
                            parent,
                            &format!("handoff to {}", h.to),
                            span_kind::INTERNAL,
                        )
                        .time(h.at_ns, h.at_ns + NS_PER_MS)
                        .attrs(a.done())
                        .ok()
                        .build(),
                    ));
                    None
                }
                Node::Guardrail(g) => {
                    let mut a = Attrs::new();
                    a.str("openinference.span.kind", "GUARDRAIL").str(
                        "output.value",
                        if g.triggered { "triggered" } else { "passed" },
                    );
                    spans.push((
                        0,
                        SpanB::new(
                            &g.ids.trace_id,
                            &g.ids.span_id,
                            parent,
                            &g.name,
                            span_kind::INTERNAL,
                        )
                        .time(g.start_ns, g.end_ns)
                        .attrs(a.done())
                        .ok()
                        .build(),
                    ));
                    None
                }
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
            cache_write: false,
            ..Caps::FULL
        },
        notes: vec![
            "OpenAI Agents SDK through the OpenInference TracingProcessor: root span named after the workflow with session.id = group_id; agent spans with graph.node.id / graph.node.parent_id; handoff spans named \"handoff to {agent}\".",
            "LLM spans named \"response\" (Responses API); tokens as llm.token_count.* (prompt includes cached tokens). Task and turn custom spans are not shown.",
        ],
    }
}

// ------------------------------------------------------------------ LangSmith / LangGraph

fn lc_messages(c: &LlmCall) -> J {
    let mut out = Vec::new();
    if let Some(sys) = &c.system {
        out.push(json!({"type": "system", "content": sys.as_str()}));
    }
    for m in &c.input {
        out.push(lc_message(m));
    }
    J::Array(out)
}

fn lc_message(m: &Message) -> J {
    match m.role {
        Role::User | Role::System => {
            json!({"type": if m.role == Role::User { "human" } else { "system" }, "content": m.joined_text()})
        }
        Role::Assistant => {
            let calls: Vec<J> = m.tool_calls().map(|(id, name, args)| json!({"name": name, "args": args, "id": id, "type": "tool_call"})).collect();
            json!({"type": "ai", "content": m.joined_text(), "tool_calls": calls})
        }
        Role::Tool => {
            let (id, content) = m
                .parts
                .iter()
                .find_map(|p| match p {
                    Part::ToolResult { id, response, .. } => {
                        Some((id.clone(), result_text(response)))
                    }
                    _ => None,
                })
                .unwrap_or_default();
            json!({"type": "tool", "content": content, "tool_call_id": id})
        }
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "graph nodes and runs of one exporter"
)]
fn langsmith(sessions: &[Session], opts: &Opts) -> Rendered {
    let resource = service_resource("langsmith", &[]);
    let sc = scope("langsmith", "0.4.40");
    let project_id = "0f3b2c7a-55d1-4c1e-9a7e-2b8d6c4e1f90";
    let mut turns: Vec<TurnSpans> = Vec::new();
    for sess in sessions {
        for turn in &sess.turns {
            let mut spans = Vec::new();
            let root = &turn.root;
            let common = |a: &mut Attrs, kind: &str, op: &str, node: Option<(&str, u64)>| {
                a.str("langsmith.span.kind", kind)
                    .str("langsmith.trace.name", "LangGraph")
                    .str("langsmith.trace.session_id", project_id)
                    .str("langsmith.trace.session_name", "prod-agent")
                    .str("gen_ai.operation.name", op)
                    .str("langsmith.metadata.thread_id", &sess.conversation_id);
                if let Some((n, step)) = node {
                    a.str("langsmith.metadata.langgraph_node", n)
                        .int("langsmith.metadata.langgraph_step", step)
                        .str(
                            "langsmith.metadata.langgraph_path",
                            format!("('__pregel_pull', '{n}')"),
                        );
                }
            };
            let mut ra = Attrs::new();
            common(&mut ra, "chain", "chain", None);
            if opts.content {
                ra.json("gen_ai.prompt", &json!({"messages": [{"type": "human", "content": turn.user_message.joined_text()}]}));
            }
            spans.push((
                0,
                SpanB::new(
                    &root.ids.trace_id,
                    &root.ids.span_id,
                    &[],
                    "LangGraph",
                    span_kind::INTERNAL,
                )
                .time(root.start_ns, root.end_ns)
                .attrs(ra.done())
                .build(),
            ));
            let mut step = 0u64;
            for (c, tools) in steps(root) {
                step += 1;
                let node_id = derived_id(&c.ids.span_id, "agent-node");
                let mut na = Attrs::new();
                common(&mut na, "chain", "chain", Some(("agent", step)));
                spans.push((
                    0,
                    SpanB::new(
                        &c.ids.trace_id,
                        &node_id,
                        &root.ids.span_id,
                        "agent",
                        span_kind::INTERNAL,
                    )
                    .time(c.start_ns, c.end_ns)
                    .attrs(na.done())
                    .build(),
                ));
                let mut a = Attrs::new();
                common(&mut a, "llm", "chat", Some(("agent", step)));
                a.str("langsmith.metadata.ls_provider", c.provider.legacy_system())
                    .str("langsmith.metadata.ls_model_name", &c.request_model)
                    .str("gen_ai.system", c.provider.legacy_system())
                    .str("gen_ai.request.model", &c.request_model)
                    .dbl("gen_ai.request.temperature", c.temperature)
                    .int("gen_ai.request.max_tokens", c.max_tokens);
                if let Some(u) = &c.usage {
                    a.str("gen_ai.response.model", &c.response_model)
                        .str("gen_ai.response.id", &c.response_id)
                        .int("gen_ai.usage.input_tokens", u.input)
                        .int("gen_ai.usage.output_tokens", u.output)
                        .int("gen_ai.usage.total_tokens", u.total())
                        .str(
                            "gen_ai.usage.input_token_details",
                            python_dict(&[
                                ("cache_read", u.cache_read),
                                ("cache_creation", u.cache_write),
                            ]),
                        );
                }
                if opts.content {
                    a.json("gen_ai.prompt", &json!({"messages": [lc_messages(c)]}));
                    if let Some(o) = &c.output {
                        a.json("gen_ai.completion", &json!({"generations": [[{"text": o.joined_text(), "type": "ChatGeneration", "message": lc_message(o)}]], "llm_output": null}));
                    }
                    if !c.tools.is_empty() {
                        a.json("gen_ai.tool.definitions", &otel_tool_defs_json(&c.tools));
                    }
                }
                let sb = SpanB::new(
                    &c.ids.trace_id,
                    &c.ids.span_id,
                    &node_id,
                    "ChatAnthropic",
                    span_kind::INTERNAL,
                )
                .time(c.start_ns, c.end_ns);
                spans.push((0, with_error(sb, &mut a, c.end_ns, c.error.as_ref())));
                if !tools.is_empty() {
                    step += 1;
                    let tnode = derived_id(&c.ids.span_id, "tools-node");
                    let start = tools.first().map_or(c.end_ns, |t| t.start_ns);
                    let mut na = Attrs::new();
                    common(&mut na, "chain", "chain", Some(("tools", step)));
                    spans.push((
                        0,
                        SpanB::new(
                            &c.ids.trace_id,
                            &tnode,
                            &root.ids.span_id,
                            "tools",
                            span_kind::INTERNAL,
                        )
                        .time(start, step_end(c, &tools))
                        .attrs(na.done())
                        .build(),
                    ));
                    for t in tools {
                        let mut a = Attrs::new();
                        common(&mut a, "tool", "execute_tool", Some(("tools", step)));
                        a.str("gen_ai.tool.name", &t.name)
                            .str("gen_ai.tool.call.id", &t.call_id);
                        if opts.content {
                            a.json("gen_ai.prompt", &json!({"input": t.arguments.to_string()}));
                            if t.error.is_none() {
                                a.json("gen_ai.completion", &json!({"output": {"content": result_text(&t.result), "type": "tool", "tool_call_id": t.call_id}}));
                            }
                        }
                        let sb = SpanB::new(
                            &t.ids.trace_id,
                            &t.ids.span_id,
                            &tnode,
                            &t.name,
                            span_kind::INTERNAL,
                        )
                        .time(t.start_ns, t.end_ns);
                        spans.push((0, with_error(sb, &mut a, t.end_ns, t.error.as_ref())));
                    }
                }
            }
            turns.push(spans);
        }
    }
    let mut bundle = Bundle::default();
    emit_traces(&mut bundle, opts, "traces", &resource, &[sc], turns);
    Rendered {
        bundle,
        caps: Caps {
            content: opts.content,
            reasoning: false,
            ..Caps::FULL
        },
        notes: vec![
            "LangGraph through the LangSmith SDK OTel exporter (LANGSMITH_OTEL_ENABLED=true): span per run, langsmith.span.kind = run_type, graph nodes agent / tools as chain spans.",
            "Cache tokens only inside gen_ai.usage.input_token_details as Python str(dict) text with single quotes, not JSON.",
            "langsmith.trace.session_id / session_name are the LangSmith PROJECT; the chat thread is langsmith.metadata.thread_id. Content as whole-run JSON in gen_ai.prompt / gen_ai.completion.",
        ],
    }
}

// ------------------------------------------------------------------ CrewAI via OpenLLMetry

fn crewai(sessions: &[Session], opts: &Opts) -> Rendered {
    let app = app_of(sessions);
    let resource = service_resource(app, &[]);
    let sc = scope("opentelemetry.instrumentation.crewai", "0.63.1");
    let mut turns: Vec<TurnSpans> = Vec::new();
    for sess in sessions {
        for turn in &sess.turns {
            let mut spans = Vec::new();
            let root = &turn.root;
            let mut a = Attrs::new();
            a.str("gen_ai.provider.name", "crewai")
                .str("gen_ai.operation.name", "invoke_agent")
                .str("traceloop.span.kind", "workflow")
                .str("crewai.crew.process", "sequential");
            spans.push((
                0,
                SpanB::new(
                    &root.ids.trace_id,
                    &root.ids.span_id,
                    &[],
                    "crewai.workflow",
                    span_kind::INTERNAL,
                )
                .time(root.start_ns, root.end_ns)
                .attrs(a.done())
                .build(),
            ));
            let agents: Vec<&AgentRun> = root
                .ops
                .iter()
                .filter_map(|o| if let Op::Agent(a) = o { Some(a) } else { None })
                .collect();
            let solo;
            let agents = if agents.is_empty() {
                solo = solo_agent(root);
                vec![&solo]
            } else {
                agents
            };
            for agent in agents {
                let role = titlecase(&agent.name);
                let task = format!("{}_task", agent.name);
                let task_id = derived_id(&agent.ids.span_id, "task");
                let mut ta = Attrs::new();
                ta.str("traceloop.span.kind", "task")
                    .str("crewai.task.name", &task)
                    .str("crewai.task.expected_output", "A short report");
                if opts.content {
                    ta.json(
                        "traceloop.entity.output",
                        &J::String(
                            agent
                                .llm_calls()
                                .last()
                                .and_then(|c| c.output.as_ref().map(|m| m.joined_text()))
                                .unwrap_or_default(),
                        ),
                    );
                }
                spans.push((
                    0,
                    SpanB::new(
                        &agent.ids.trace_id,
                        &task_id,
                        &root.ids.span_id,
                        &format!("{task}.task"),
                        span_kind::INTERNAL,
                    )
                    .time(agent.start_ns, agent.end_ns)
                    .attrs(ta.done())
                    .build(),
                ));
                let u = agent.usage();
                let mut aa = Attrs::new();
                aa.str("traceloop.span.kind", "agent")
                    .str("gen_ai.provider.name", "crewai")
                    .str("gen_ai.operation.name", "invoke_agent")
                    .str("gen_ai.agent.name", &role)
                    .str("gen_ai.agent.id", &agent.id)
                    .str("crewai.agent.role", &role)
                    .str("crewai.agent.goal", "Find sources and answer")
                    .str("gen_ai.request.model", &agent.model)
                    .int("gen_ai.usage.input_tokens", u.input)
                    .int("gen_ai.usage.output_tokens", u.output);
                spans.push((
                    0,
                    SpanB::new(
                        &agent.ids.trace_id,
                        &agent.ids.span_id,
                        &task_id,
                        &format!("{role}.agent"),
                        span_kind::INTERNAL,
                    )
                    .time(agent.start_ns, agent.end_ns)
                    .attrs(aa.done())
                    .build(),
                ));
                for c in agent.llm_calls_direct() {
                    let mut la = Attrs::new();
                    la.str("gen_ai.operation.name", "chat")
                        .str("gen_ai.provider.name", c.provider.otel_name())
                        .str("gen_ai.request.model", &c.request_model);
                    if let Some(u) = &c.usage {
                        la.str("gen_ai.response.model", &c.response_model)
                            .int("gen_ai.usage.input_tokens", u.input)
                            .int("gen_ai.usage.output_tokens", u.output);
                    }
                    if opts.content {
                        la.json(
                            "gen_ai.input.messages",
                            &super::otel_msgs_with_system_json(c),
                        );
                        if let Some(o) = &c.output {
                            la.json(
                                "gen_ai.output.messages",
                                &J::Array(vec![otel_msg_json(o, Some(c.finish.openai()))]),
                            );
                        }
                    }
                    let sb = SpanB::new(
                        &c.ids.trace_id,
                        &c.ids.span_id,
                        &agent.ids.span_id,
                        &format!("{}.llm", c.request_model),
                        span_kind::CLIENT,
                    )
                    .time(c.start_ns, c.end_ns);
                    spans.push((0, with_error(sb, &mut la, c.end_ns, c.error.as_ref())));
                }
            }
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
    let metrics = genai_metrics(sessions, MetricGen::Legacy { system_key: false });
    bundle.push(
        "metrics",
        Payload::Metrics(metrics_request(resource, sc, metrics)),
    );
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
            "CrewAI through OpenLLMetry: crewai.workflow > {task}.task > {role}.agent > {model}.llm. Agent spans repeat the summed usage of their llm spans: count tokens from .llm spans only.",
            "Tool executions and cache tokens are not emitted on this path; no session id.",
        ],
    }
}

/// A run without sub-agents as the agent of its own workflow: its agent span gets an id
/// of its own (the run's id is the workflow span's), so the two spans do not share an id.
fn solo_agent(root: &AgentRun) -> AgentRun {
    let mut a = root.clone();
    a.ids.span_id = derived_id(&root.ids.span_id, "agent");
    a
}

fn titlecase(s: &str) -> String {
    let mut c = s.chars();
    c.next().map_or_else(String::new, |f| {
        f.to_uppercase().collect::<String>() + c.as_str()
    })
}

// ------------------------------------------------------------------ Google ADK

fn gemini_contents(c: &LlmCall) -> J {
    J::Array(
        c.input
            .iter()
            .map(|m| {
                let role = if m.role == Role::Assistant { "model" } else { "user" };
                let parts: Vec<J> = m
                    .parts
                    .iter()
                    .map(|p| match p {
                        Part::ToolCall { name, arguments, .. } => json!({"function_call": {"name": name, "args": arguments}}),
                        Part::ToolResult { name, response, .. } => json!({"function_response": {"name": name, "response": {"result": response}}}),
                        Part::Text(t) | Part::Reasoning(t) => json!({"text": t}),
                        _ => json!({"text": ""}),
                    })
                    .collect();
                json!({"role": role, "parts": parts})
            })
            .collect(),
    )
}

#[allow(clippy::too_many_lines, reason = "two schema versions share one walk")]
fn adk(sessions: &[Session], opts: &Opts, v2: bool) -> Rendered {
    let app = app_of(sessions);
    let resource = service_resource(app, &[]);
    let sc = scope("gcp.vertex.agent", "2.1.0");
    let mut turns: Vec<TurnSpans> = Vec::new();
    for sess in sessions {
        for turn in &sess.turns {
            let invocation = format!("e-{}", hex(&derived_id(&turn.root.ids.span_id, "inv")));
            let mut spans = Vec::new();
            walk(&turn.root, &[], &mut |node, parent| match node {
                Node::Agent(run, depth) => {
                    let mut a = Attrs::new();
                    if depth == 0 && (v2 || run.ops.iter().any(|o| matches!(o, Op::Agent(_)))) {
                        let name = if v2 {
                            format!("invoke_workflow {}", run.name)
                        } else {
                            "invocation".to_owned()
                        };
                        if v2 {
                            a.str("gen_ai.operation.name", "invoke_workflow")
                                .str("gen_ai.workflow.name", &run.name)
                                .bool("gen_ai.workflow.nested", false);
                        }
                        a.str("gen_ai.conversation.id", &sess.conversation_id);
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
                        if run.ops.iter().any(|o| matches!(o, Op::Agent(_))) {
                            return Some(run.ids.span_id.clone());
                        }
                        // A single agent: the agent span hangs under the workflow span.
                        let aid = derived_id(&run.ids.span_id, "agent");
                        let mut aa = Attrs::new();
                        aa.str("gen_ai.operation.name", "invoke_agent")
                            .str("gen_ai.agent.name", &run.name)
                            .str("gen_ai.agent.description", &run.description)
                            .str("gen_ai.conversation.id", &sess.conversation_id);
                        spans.push((
                            0,
                            SpanB::new(
                                &run.ids.trace_id,
                                &aid,
                                &run.ids.span_id,
                                &format!("invoke_agent {}", run.name),
                                span_kind::INTERNAL,
                            )
                            .time(run.start_ns, run.end_ns)
                            .attrs(aa.done())
                            .build(),
                        ));
                        return Some(aid);
                    }
                    a.str("gen_ai.operation.name", "invoke_agent")
                        .str("gen_ai.agent.name", &run.name)
                        .str("gen_ai.agent.description", &run.description)
                        .str("gen_ai.conversation.id", &sess.conversation_id);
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
                    let event_id = hex(&derived_id(&c.ids.span_id, "ev"))[..8].to_owned();
                    let mut gc_parent = parent.to_vec();
                    if !v2 {
                        let call_id = derived_id(&c.ids.span_id, "call_llm");
                        let mut ca = Attrs::new();
                        ca.str("gcp.vertex.agent.invocation_id", &invocation)
                            .str("gcp.vertex.agent.session_id", &sess.conversation_id)
                            .str("gcp.vertex.agent.event_id", &event_id);
                        if opts.content {
                            let mut req = json!({"model": c.request_model, "config": {}, "contents": gemini_contents(c)});
                            if let Some(sys) = &c.system {
                                req["config"]["system_instruction"] = J::String(sys.to_string());
                            }
                            ca.json("gcp.vertex.agent.llm_request", &req);
                            if let (Some(o), Some(u)) = (&c.output, &c.usage) {
                                let resp = json!({
                                    "content": gemini_contents(&LlmCall { input: vec![o.clone()], ..c.clone() })[0],
                                    "finish_reason": "STOP",
                                    "usage_metadata": {"prompt_token_count": u.input, "candidates_token_count": u.output, "cached_content_token_count": u.cache_read, "total_token_count": u.total()}
                                });
                                ca.json("gcp.vertex.agent.llm_response", &resp);
                            }
                        }
                        spans.push((
                            0,
                            SpanB::new(
                                &c.ids.trace_id,
                                &call_id,
                                parent,
                                "call_llm",
                                span_kind::INTERNAL,
                            )
                            .time(c.start_ns, c.end_ns)
                            .attrs(ca.done())
                            .build(),
                        ));
                        gc_parent = call_id;
                    }
                    let mut a = Attrs::new();
                    a.str("gen_ai.operation.name", "generate_content")
                        .str("gen_ai.request.model", &c.request_model)
                        .int("gen_ai.request.max_tokens", c.max_tokens);
                    if let Some(agent) = &c.agent {
                        a.str("gen_ai.agent.name", agent);
                    }
                    a.str("gen_ai.conversation.id", &sess.conversation_id)
                        .str("gcp.vertex.agent.invocation_id", &invocation)
                        .str("gcp.vertex.agent.event_id", &event_id)
                        .str("gen_ai.system", "gcp.gemini");
                    if let Some(u) = &c.usage {
                        a.str("gen_ai.response.model", &c.response_model)
                            .strs("gen_ai.response.finish_reasons", &["stop"])
                            .int("gen_ai.usage.input_tokens", u.input)
                            .int("gen_ai.usage.output_tokens", u.output);
                        if v2 {
                            if u.cache_read > 0 {
                                a.int("gen_ai.usage.cache_read.input_tokens", u.cache_read);
                            }
                            if u.cache_write > 0 {
                                a.int("gen_ai.usage.cache_creation.input_tokens", u.cache_write);
                            }
                            if u.reasoning > 0 {
                                a.int("gen_ai.usage.reasoning.output_tokens", u.reasoning);
                            }
                        }
                    }
                    if v2 && opts.content {
                        if let Some(sys) = &c.system {
                            a.json("gen_ai.system_instructions", &otel_system_json(sys));
                        }
                        a.json("gen_ai.input.messages", &otel_msgs_json(&c.input));
                        if let Some(o) = &c.output {
                            a.json(
                                "gen_ai.output.messages",
                                &J::Array(vec![otel_msg_json(o, Some("stop"))]),
                            );
                        }
                        if !c.tools.is_empty() {
                            a.json("gen_ai.tool.definitions", &otel_tool_defs_json(&c.tools));
                        }
                    }
                    let sb = SpanB::new(
                        &c.ids.trace_id,
                        &c.ids.span_id,
                        &gc_parent,
                        &format!("generate_content {}", c.request_model),
                        span_kind::INTERNAL,
                    )
                    .time(c.start_ns, c.end_ns);
                    spans.push((0, with_error(sb, &mut a, c.end_ns, c.error.as_ref())));
                    None
                }
                Node::Tool(t) => {
                    let mut a = Attrs::new();
                    a.str("gen_ai.operation.name", "execute_tool")
                        .str("gen_ai.tool.name", &t.name)
                        .str("gen_ai.tool.description", &t.description)
                        .str("gen_ai.tool.type", "FunctionTool")
                        .str("gen_ai.tool.call.id", &t.call_id);
                    if let Some(agent) = &t.agent {
                        a.str("gen_ai.agent.name", agent);
                    }
                    a.str(
                        "gcp.vertex.agent.event_id",
                        &hex(&derived_id(&t.ids.span_id, "ev"))[..8],
                    );
                    if opts.content {
                        if v2 {
                            a.json("gen_ai.tool.call.arguments", &t.arguments);
                            if t.error.is_none() {
                                a.json("gen_ai.tool.call.result", &json!({"result": t.result}));
                            }
                        } else {
                            a.json("gcp.vertex.agent.tool_call_args", &t.arguments)
                                .json(
                                    "gcp.vertex.agent.tool_response",
                                    &json!({"result": t.result}),
                                )
                                .str("gcp.vertex.agent.llm_request", "{}")
                                .str("gcp.vertex.agent.llm_response", "{}");
                        }
                    }
                    let sb = SpanB::new(
                        &t.ids.trace_id,
                        &t.ids.span_id,
                        parent,
                        &format!("execute_tool {}", t.name),
                        span_kind::INTERNAL,
                    )
                    .time(t.start_ns, t.end_ns);
                    spans.push((0, with_error(sb, &mut a, t.end_ns, t.error.as_ref())));
                    Some(t.ids.span_id.clone())
                }
                Node::Handoff(h) => {
                    let mut a = Attrs::new();
                    a.str("gen_ai.operation.name", "execute_tool")
                        .str("gen_ai.tool.name", "transfer_to_agent")
                        .str("gen_ai.tool.type", "FunctionTool")
                        .str("gen_ai.agent.name", &h.from);
                    if opts.content {
                        a.json(
                            if v2 {
                                "gen_ai.tool.call.arguments"
                            } else {
                                "gcp.vertex.agent.tool_call_args"
                            },
                            &json!({"agent_name": h.to}),
                        );
                    }
                    spans.push((
                        0,
                        SpanB::new(
                            &h.ids.trace_id,
                            &h.ids.span_id,
                            parent,
                            "execute_tool transfer_to_agent",
                            span_kind::INTERNAL,
                        )
                        .time(h.at_ns, h.at_ns + NS_PER_MS)
                        .attrs(a.done())
                        .build(),
                    ));
                    None
                }
                Node::Guardrail(_) => None,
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
    if v2 {
        let metrics = genai_metrics(sessions, MetricGen::V010);
        bundle.push(
            "metrics",
            Payload::Metrics(metrics_request(resource, sc, metrics)),
        );
    }
    let caps = if v2 {
        Caps {
            content: opts.content,
            ..Caps::FULL
        }
    } else {
        Caps {
            content: opts.content,
            cache_write: false,
            reasoning: false,
            ..Caps::FULL
        }
    };
    let notes = if v2 {
        vec![
            "Google ADK schema v2 (default, SPAN_ONLY content): invoke_workflow > invoke_agent > generate_content {model} + execute_tool {tool}; gen_ai.conversation.id = ADK session id; agent transfer as execute_tool transfer_to_agent.",
            "gen_ai.tool.type is the Python class name (FunctionTool). Output message role assumed \"assistant\" (UNVERIFIED).",
        ]
    } else {
        vec![
            "Google ADK legacy schema v1: invocation > invoke_agent > call_llm (gcp.vertex.agent.llm_request / llm_response JSON) > generate_content {model}; tool content in gcp.vertex.agent.tool_call_args / tool_response.",
            "Tokens on generate_content spans (input/output); cache read only inside llm_response.usage_metadata.cached_content_token_count.",
        ]
    };
    Rendered {
        bundle,
        caps,
        notes,
    }
}

// ------------------------------------------------------------------ Microsoft Agent Framework

#[allow(
    clippy::too_many_lines,
    reason = "workflow, executor, agent, chat and tool spans"
)]
fn agent_framework(sessions: &[Session], opts: &Opts) -> Rendered {
    let resource = service_resource("agent_framework", &[]);
    let sc = scope("agent_framework", "1.0.3");
    let mut turns: Vec<TurnSpans> = Vec::new();
    for sess in sessions {
        for turn in &sess.turns {
            let mut spans = Vec::new();
            let root = &turn.root;
            let wf_id = format!("wf-{}", &hex(&root.ids.span_id)[..8]);
            let build_id = derived_id(&root.ids.span_id, "build");
            let mut ba = Attrs::new();
            ba.str("workflow.id", &wf_id)
                .str("gen_ai.workflow.name", &root.name);
            spans.push((
                0,
                SpanB::new(
                    &root.ids.trace_id,
                    &build_id,
                    &[],
                    "workflow.build",
                    span_kind::INTERNAL,
                )
                .time(root.start_ns, root.start_ns + 2 * NS_PER_MS)
                .attrs(ba.done())
                .build(),
            ));
            let mut wa = Attrs::new();
            wa.str("gen_ai.operation.name", "invoke_workflow")
                .str("workflow.id", &wf_id)
                .str("gen_ai.workflow.name", &root.name)
                .str("gen_ai.conversation.id", &sess.conversation_id);
            spans.push((
                0,
                SpanB::new(
                    &root.ids.trace_id,
                    &root.ids.span_id,
                    &[],
                    "invoke_workflow",
                    span_kind::INTERNAL,
                )
                .time(root.start_ns, root.end_ns)
                .attrs(wa.done())
                .build(),
            ));
            let agents: Vec<&AgentRun> = root
                .ops
                .iter()
                .filter_map(|o| if let Op::Agent(a) = o { Some(a) } else { None })
                .collect();
            let solo;
            let agents = if agents.is_empty() {
                solo = solo_agent(root);
                vec![&solo]
            } else {
                agents
            };
            let mut prev: Option<&AgentRun> = None;
            for agent in agents {
                if let Some(p) = prev {
                    let msg_id = derived_id(&agent.ids.span_id, "msg");
                    let mut ma = Attrs::new();
                    ma.str("message.source_id", &p.name)
                        .str("message.target_id", &agent.name)
                        .str("message.type", "AgentRunResponse")
                        .str(
                            "message.payload_type",
                            "agent_framework.AgentExecutorResponse",
                        );
                    spans.push((
                        0,
                        SpanB::new(
                            &root.ids.trace_id,
                            &msg_id,
                            &root.ids.span_id,
                            "message.send",
                            span_kind::PRODUCER,
                        )
                        .time(p.end_ns, p.end_ns + NS_PER_MS)
                        .attrs(ma.done())
                        .build(),
                    ));
                    let eg_id = derived_id(&agent.ids.span_id, "edge");
                    let mut ea = Attrs::new();
                    ea.str("edge_group.type", "SingleEdgeGroup")
                        .str("edge_group.id", format!("{}->{}", p.name, agent.name))
                        .bool("edge_group.delivered", true)
                        .str("edge_group.delivery_status", "delivered");
                    spans.push((
                        0,
                        SpanB::new(
                            &root.ids.trace_id,
                            &eg_id,
                            &root.ids.span_id,
                            "edge_group.process",
                            span_kind::INTERNAL,
                        )
                        .time(p.end_ns, p.end_ns + NS_PER_MS)
                        .attrs(ea.done())
                        .build(),
                    ));
                }
                prev = Some(agent);
                let ex_id = derived_id(&agent.ids.span_id, "executor");
                let mut xa = Attrs::new();
                xa.str("executor.id", &agent.name)
                    .str("executor.type", "AgentExecutor")
                    .str("workflow.id", &wf_id);
                spans.push((
                    0,
                    SpanB::new(
                        &agent.ids.trace_id,
                        &ex_id,
                        &root.ids.span_id,
                        "executor.process",
                        span_kind::INTERNAL,
                    )
                    .time(agent.start_ns, agent.end_ns)
                    .attrs(xa.done())
                    .build(),
                ));
                let u = agent.usage();
                let mut aa = Attrs::new();
                aa.str("gen_ai.operation.name", "invoke_agent")
                    .str("gen_ai.provider.name", "microsoft.agent_framework")
                    .str("gen_ai.agent.id", &agent.id)
                    .str("gen_ai.agent.name", &agent.name)
                    .str("gen_ai.agent.description", &agent.description)
                    .str("gen_ai.conversation.id", &sess.conversation_id)
                    .str("gen_ai.request.model", &agent.model)
                    .int("gen_ai.usage.input_tokens", u.input)
                    .int("gen_ai.usage.output_tokens", u.output);
                if opts.content
                    && let Some(c) = agent.llm_calls_direct().first()
                {
                    aa.json(
                        "gen_ai.input.messages",
                        &otel_msgs_json(&c.input[..1.min(c.input.len())]),
                    );
                }
                spans.push((
                    0,
                    SpanB::new(
                        &agent.ids.trace_id,
                        &agent.ids.span_id,
                        &ex_id,
                        &format!("invoke_agent {}", agent.name),
                        span_kind::CLIENT,
                    )
                    .time(agent.start_ns, agent.end_ns)
                    .attrs(aa.done())
                    .build(),
                ));
                for op in &agent.ops {
                    match op {
                        Op::Llm(c) => {
                            let mut a = Attrs::new();
                            a.str("gen_ai.operation.name", "chat")
                                .str("gen_ai.provider.name", c.provider.otel_name())
                                .str("gen_ai.request.model", &c.request_model)
                                .dbl("gen_ai.request.temperature", c.temperature)
                                .int("gen_ai.request.max_tokens", c.max_tokens)
                                .str("gen_ai.conversation.id", &sess.conversation_id);
                            if let Some(u) = &c.usage {
                                a.str("gen_ai.response.id", &c.response_id)
                                    .str("gen_ai.response.model", &c.response_model)
                                    .strs("gen_ai.response.finish_reasons", &[c.finish.openai()])
                                    .int("gen_ai.usage.input_tokens", u.input)
                                    .int("gen_ai.usage.output_tokens", u.output);
                                if u.cache_read > 0 {
                                    a.int("gen_ai.usage.cache_read.input_tokens", u.cache_read);
                                }
                                if u.cache_write > 0 {
                                    a.int(
                                        "gen_ai.usage.cache_creation.input_tokens",
                                        u.cache_write,
                                    );
                                }
                                if u.reasoning > 0 {
                                    a.int("gen_ai.usage.reasoning.output_tokens", u.reasoning);
                                }
                            }
                            if opts.content {
                                if let Some(sys) = &c.system {
                                    a.json("gen_ai.system_instructions", &otel_system_json(sys));
                                }
                                a.json("gen_ai.input.messages", &otel_msgs_json(&c.input));
                                if let Some(o) = &c.output {
                                    a.json(
                                        "gen_ai.output.messages",
                                        &J::Array(vec![otel_msg_json(o, Some(c.finish.openai()))]),
                                    );
                                }
                                if !c.tools.is_empty() {
                                    a.json(
                                        "gen_ai.tool.definitions",
                                        &otel_tool_defs_json(&c.tools),
                                    );
                                }
                            }
                            let sb = SpanB::new(
                                &c.ids.trace_id,
                                &c.ids.span_id,
                                &agent.ids.span_id,
                                &format!("chat {}", c.request_model),
                                span_kind::CLIENT,
                            )
                            .time(c.start_ns, c.end_ns);
                            spans.push((0, with_error(sb, &mut a, c.end_ns, c.error.as_ref())));
                        }
                        Op::Tool(t) => {
                            let mut a = Attrs::new();
                            a.str("gen_ai.operation.name", "execute_tool")
                                .str("gen_ai.tool.name", &t.name)
                                .str("gen_ai.tool.description", &t.description)
                                .str("gen_ai.tool.type", "function")
                                .str("gen_ai.tool.call.id", &t.call_id);
                            if opts.content {
                                a.json("gen_ai.tool.call.arguments", &t.arguments);
                                if t.error.is_none() {
                                    a.json("gen_ai.tool.call.result", &t.result);
                                }
                            }
                            let sb = SpanB::new(
                                &t.ids.trace_id,
                                &t.ids.span_id,
                                &agent.ids.span_id,
                                &format!("execute_tool {}", t.name),
                                span_kind::INTERNAL,
                            )
                            .time(t.start_ns, t.end_ns);
                            spans.push((0, with_error(sb, &mut a, t.end_ns, t.error.as_ref())));
                        }
                        _ => {}
                    }
                }
            }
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
    let start = sessions.iter().map(|s| s.start_ns).min().unwrap_or(0);
    let end = sessions.iter().map(|s| s.end_ns).max().unwrap_or(0) + NS_PER_S;
    #[allow(clippy::cast_precision_loss, reason = "durations")]
    let fdur: Vec<f64> = sessions
        .iter()
        .flat_map(Session::tools)
        .map(|t| (t.end_ns - t.start_ns) as f64 / 1e9)
        .collect();
    if !fdur.is_empty() {
        metrics.push(histogram_metric(
            "agent_framework.function.invocation.duration",
            "s",
            "",
            temporality::CUMULATIVE,
            vec![histogram_point(
                Vec::new(),
                start,
                end,
                &DURATION_BOUNDS,
                &fdur,
            )],
        ));
    }
    bundle.push(
        "metrics",
        Payload::Metrics(metrics_request(resource, sc, metrics)),
    );
    Rendered {
        bundle,
        caps: Caps {
            content: opts.content,
            ..Caps::FULL
        },
        notes: vec![
            "Microsoft Agent Framework (OTEL_SEMCONV_STABILITY_OPT_IN=gen_ai_latest_experimental, ENABLE_SENSITIVE_DATA=true): workflow.build, invoke_workflow > executor.process > invoke_agent {name} > chat {model} + execute_tool {tool}; message.send and edge_group.process between executors.",
            "invoke_agent repeats its chat usage: count tokens from chat spans. gen_ai.provider.name=microsoft.agent_framework on agent spans and span kinds are UNVERIFIED.",
        ],
    }
}

// ------------------------------------------------------------------ Strands Agents

fn strands_content(m: &Message) -> J {
    J::Array(
        m.parts
            .iter()
            .map(|p| match p {
                Part::Text(t) => json!({"text": t}),
                Part::Reasoning(t) => json!({"reasoningContent": {"reasoningText": {"text": t}}}),
                Part::ToolCall { id, name, arguments } => json!({"toolUse": {"toolUseId": id, "name": name, "input": arguments}}),
                Part::ToolResult { id, response, .. } => json!({"toolResult": {"toolUseId": id, "status": "success", "content": [{"text": result_text(response)}]}}),
                _ => json!({"text": ""}),
            })
            .collect(),
    )
}

#[allow(
    clippy::too_many_lines,
    reason = "swarm, node, agent, cycle, chat and tool spans"
)]
fn strands(sessions: &[Session], opts: &Opts, latest: bool) -> Rendered {
    let resource = service_resource("strands-agents", &[]);
    let sc = scope("strands.telemetry.tracer", "1.12.0");
    let sys_key = if latest {
        "gen_ai.provider.name"
    } else {
        "gen_ai.system"
    };
    let mut turns: Vec<TurnSpans> = Vec::new();
    for sess in sessions {
        for turn in &sess.turns {
            let mut spans = Vec::new();
            let root = &turn.root;
            let times = |a: &mut Attrs, s: u64, e: u64| {
                a.str("gen_ai.event.start_time", iso_us_offset(s))
                    .str("gen_ai.event.end_time", iso_us_offset(e));
            };
            let mut sw = Attrs::new();
            sw.str("gen_ai.operation.name", "invoke_swarm")
                .str(sys_key, "strands-agents")
                .str("session.id", &sess.conversation_id);
            times(&mut sw, root.start_ns, root.end_ns);
            spans.push((
                0,
                SpanB::new(
                    &root.ids.trace_id,
                    &root.ids.span_id,
                    &[],
                    "invoke_swarm",
                    span_kind::CLIENT,
                )
                .time(root.start_ns, root.end_ns)
                .attrs(sw.done())
                .build(),
            ));
            let agents: Vec<&AgentRun> = root
                .ops
                .iter()
                .filter_map(|o| if let Op::Agent(a) = o { Some(a) } else { None })
                .collect();
            let solo;
            let agents = if agents.is_empty() {
                solo = solo_agent(root);
                vec![&solo]
            } else {
                agents
            };
            for agent in agents {
                let node_id = derived_id(&agent.ids.span_id, "node");
                let mut na = Attrs::new();
                na.str("gen_ai.operation.name", "execute_node")
                    .str(sys_key, "strands-agents")
                    .str("node.id", &agent.name);
                times(&mut na, agent.start_ns, agent.end_ns);
                spans.push((
                    0,
                    SpanB::new(
                        &agent.ids.trace_id,
                        &node_id,
                        &root.ids.span_id,
                        "execute_node",
                        span_kind::INTERNAL,
                    )
                    .time(agent.start_ns, agent.end_ns)
                    .attrs(na.done())
                    .build(),
                ));
                let u = agent.usage_direct();
                let mut aa = Attrs::new();
                aa.str("gen_ai.operation.name", "invoke_agent")
                    .str(sys_key, "strands-agents")
                    .str("gen_ai.agent.name", &agent.name)
                    .str("gen_ai.request.model", &agent.model)
                    .json(
                        "gen_ai.agent.tools",
                        &json!(agent.llm_calls_direct().first().map_or_default(|c| {
                            c.tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>()
                        })),
                    )
                    .str("session.id", &sess.conversation_id)
                    .int("gen_ai.usage.input_tokens", u.input)
                    .int("gen_ai.usage.output_tokens", u.output)
                    .int("gen_ai.usage.total_tokens", u.total());
                if !latest {
                    aa.int("gen_ai.usage.prompt_tokens", u.input)
                        .int("gen_ai.usage.completion_tokens", u.output);
                }
                if latest
                    && opts.content
                    && let Some(sys) = agent
                        .llm_calls_direct()
                        .first()
                        .and_then(|c| c.system.clone())
                {
                    aa.json("gen_ai.system_instructions", &otel_system_json(&sys));
                }
                times(&mut aa, agent.start_ns, agent.end_ns);
                spans.push((
                    0,
                    SpanB::new(
                        &agent.ids.trace_id,
                        &agent.ids.span_id,
                        &node_id,
                        &format!("invoke_agent {}", agent.name),
                        span_kind::INTERNAL,
                    )
                    .time(agent.start_ns, agent.end_ns)
                    .attrs(aa.done())
                    .build(),
                ));
                let mut prev_cycle: Option<String> = None;
                for (c, tools) in steps(agent) {
                    let cycle_span = derived_id(&c.ids.span_id, "cycle");
                    let cycle_id = hex(&derived_id(&c.ids.span_id, "cycle-id"));
                    let mut ca = Attrs::new();
                    ca.str("event_loop.cycle_id", &cycle_id);
                    if let Some(p) = &prev_cycle {
                        ca.str("event_loop.parent_cycle_id", p);
                    }
                    times(&mut ca, c.start_ns, step_end(c, &tools));
                    spans.push((
                        0,
                        SpanB::new(
                            &c.ids.trace_id,
                            &cycle_span,
                            &agent.ids.span_id,
                            "execute_event_loop_cycle",
                            span_kind::INTERNAL,
                        )
                        .time(c.start_ns, step_end(c, &tools))
                        .attrs(ca.done())
                        .build(),
                    ));
                    prev_cycle = Some(cycle_id);
                    // chat span
                    let mut a = Attrs::new();
                    a.str("gen_ai.operation.name", "chat")
                        .str(sys_key, "strands-agents")
                        .str("gen_ai.request.model", &c.request_model)
                        .str("session.id", &sess.conversation_id);
                    times(&mut a, c.start_ns, c.end_ns);
                    if let Some(u) = &c.usage {
                        a.int("gen_ai.usage.input_tokens", u.input)
                            .int("gen_ai.usage.output_tokens", u.output)
                            .int("gen_ai.usage.total_tokens", u.total());
                        if !latest {
                            a.int("gen_ai.usage.prompt_tokens", u.input)
                                .int("gen_ai.usage.completion_tokens", u.output);
                        }
                        a.int("gen_ai.usage.cache_read.input_tokens", u.cache_read)
                            .int("gen_ai.usage.cache_creation.input_tokens", u.cache_write);
                        if !latest {
                            a.int("gen_ai.usage.cache_read_input_tokens", u.cache_read)
                                .int("gen_ai.usage.cache_write_input_tokens", u.cache_write);
                        }
                        a.int(
                            "gen_ai.server.time_to_first_token",
                            c.ttft_ns.unwrap_or(0) / NS_PER_MS,
                        )
                        .int(
                            "gen_ai.server.request.duration",
                            (c.end_ns - c.start_ns) / NS_PER_MS,
                        );
                    }
                    let mut sb = SpanB::new(
                        &c.ids.trace_id,
                        &c.ids.span_id,
                        &cycle_span,
                        "chat",
                        span_kind::INTERNAL,
                    )
                    .time(c.start_ns, c.end_ns);
                    if opts.content {
                        if latest {
                            a.json("gen_ai.input.messages", &otel_msgs_json(&c.input));
                            if let Some(o) = &c.output {
                                a.json(
                                    "gen_ai.output.messages",
                                    &J::Array(vec![otel_msg_json(o, Some(c.finish.anthropic()))]),
                                );
                            }
                        } else {
                            if let Some(sys) = &c.system {
                                sb = sb.event(
                                    c.start_ns,
                                    "gen_ai.system.message",
                                    vec![crate::otlp::build::kv(
                                        "content",
                                        crate::otlp::build::s(
                                            json!([{"text": sys.as_str()}]).to_string(),
                                        ),
                                    )],
                                );
                            }
                            for m in &c.input {
                                let name = match m.role {
                                    Role::Assistant => "gen_ai.assistant.message",
                                    Role::Tool => "gen_ai.tool.message",
                                    _ => "gen_ai.user.message",
                                };
                                sb = sb.event(
                                    c.start_ns,
                                    name,
                                    vec![crate::otlp::build::kv(
                                        "content",
                                        crate::otlp::build::s(strands_content(m).to_string()),
                                    )],
                                );
                            }
                            if let Some(o) = &c.output {
                                sb = sb.event(
                                    c.end_ns,
                                    "gen_ai.choice",
                                    vec![
                                        crate::otlp::build::kv(
                                            "finish_reason",
                                            crate::otlp::build::s(c.finish.anthropic()),
                                        ),
                                        crate::otlp::build::kv(
                                            "message",
                                            crate::otlp::build::s(strands_content(o).to_string()),
                                        ),
                                    ],
                                );
                            }
                        }
                    }
                    spans.push((0, with_error(sb, &mut a, c.end_ns, c.error.as_ref())));
                    for t in tools {
                        let mut ta = Attrs::new();
                        ta.str("gen_ai.operation.name", "execute_tool")
                            .str(sys_key, "strands-agents")
                            .str("gen_ai.tool.name", &t.name)
                            .str("gen_ai.tool.call.id", &t.call_id)
                            .str(
                                "gen_ai.tool.status",
                                if t.error.is_some() {
                                    "error"
                                } else {
                                    "success"
                                },
                            );
                        times(&mut ta, t.start_ns, t.end_ns);
                        let mut tb = SpanB::new(
                            &t.ids.trace_id,
                            &t.ids.span_id,
                            &cycle_span,
                            &format!("execute_tool {}", t.name),
                            span_kind::INTERNAL,
                        )
                        .time(t.start_ns, t.end_ns);
                        if opts.content {
                            if latest {
                                ta.json("gen_ai.tool.call.arguments", &t.arguments);
                                if t.error.is_none() {
                                    ta.json("gen_ai.tool.call.result", &t.result);
                                }
                            } else {
                                tb = tb
                                    .event(
                                        t.start_ns,
                                        "gen_ai.tool.message",
                                        vec![
                                            crate::otlp::build::kv(
                                                "role",
                                                crate::otlp::build::s("tool"),
                                            ),
                                            crate::otlp::build::kv(
                                                "content",
                                                crate::otlp::build::s(t.arguments.to_string()),
                                            ),
                                            crate::otlp::build::kv(
                                                "id",
                                                crate::otlp::build::s(t.call_id.as_str()),
                                            ),
                                        ],
                                    )
                                    .event(
                                        t.end_ns,
                                        "gen_ai.choice",
                                        vec![
                                            crate::otlp::build::kv(
                                                "message",
                                                crate::otlp::build::s(
                                                    json!([{"text": result_text(&t.result)}])
                                                        .to_string(),
                                                ),
                                            ),
                                            crate::otlp::build::kv(
                                                "id",
                                                crate::otlp::build::s(t.call_id.as_str()),
                                            ),
                                        ],
                                    );
                            }
                        }
                        spans.push((0, with_error(tb, &mut ta, t.end_ns, t.error.as_ref())));
                    }
                }
            }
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
    bundle.push(
        "metrics",
        Payload::Metrics(metrics_request(
            resource,
            scope("strands-agents", "1.12.0"),
            strands_metrics(sessions),
        )),
    );
    let notes = if latest {
        vec![
            "Strands Agents with OTEL_SEMCONV_STABILITY_OPT_IN=gen_ai_latest_experimental,gen_ai_span_attributes_only: gen_ai.provider.name=strands-agents, content as span attributes, no deprecated token duplicates.",
            "Agent and swarm spans hold accumulated usage: count tokens from chat spans only.",
        ]
    } else {
        vec![
            "Strands Agents default (legacy): gen_ai.system=strands-agents, content in span events gen_ai.user.message / gen_ai.assistant.message / gen_ai.tool.message / gen_ai.choice with JSON-string attributes, Bedrock-style content blocks.",
            "Token keys duplicated (input_tokens and prompt_tokens, cache_read.input_tokens and cache_read_input_tokens, cache_creation.input_tokens and cache_write_input_tokens): count once.",
            "session.id comes from user trace_attributes; whether Strands copies it onto chat spans is UNVERIFIED (shown on swarm, agent and chat spans here).",
        ]
    };
    Rendered {
        bundle,
        caps: Caps {
            content: opts.content,
            reasoning: false,
            ..Caps::FULL
        },
        notes,
    }
}

#[allow(clippy::cast_precision_loss, reason = "token counts to f64")]
fn strands_metrics(sessions: &[Session]) -> Vec<crate::otlp::Metric> {
    let start = sessions.iter().map(|s| s.start_ns).min().unwrap_or(0);
    let end = sessions.iter().map(|s| s.end_ns).max().unwrap_or(0) + NS_PER_S;
    let calls: Vec<&LlmCall> = sessions.iter().flat_map(Session::llm_calls).collect();
    let tools: Vec<&ToolExec> = sessions.iter().flat_map(Session::tools).collect();
    let ok = tools.iter().filter(|t| t.error.is_none()).count() as u64;
    let vals = |f: &dyn Fn(&crate::model::Usage) -> u64| -> Vec<f64> {
        calls
            .iter()
            .filter_map(|c| c.usage.as_ref())
            .map(|u| f(u) as f64)
            .collect()
    };
    vec![
        sum_metric(
            "strands.event_loop.cycle_count",
            "Count",
            "",
            temporality::CUMULATIVE,
            vec![point_int(Vec::new(), start, end, calls.len() as u64)],
        ),
        sum_metric(
            "strands.tool.call_count",
            "Count",
            "",
            temporality::CUMULATIVE,
            vec![point_int(Vec::new(), start, end, tools.len() as u64)],
        ),
        sum_metric(
            "strands.tool.success_count",
            "Count",
            "",
            temporality::CUMULATIVE,
            vec![point_int(Vec::new(), start, end, ok)],
        ),
        sum_metric(
            "strands.tool.error_count",
            "Count",
            "",
            temporality::CUMULATIVE,
            vec![point_int(Vec::new(), start, end, tools.len() as u64 - ok)],
        ),
        histogram_metric(
            "strands.event_loop.input.tokens",
            "token",
            "",
            temporality::CUMULATIVE,
            vec![histogram_point(
                Vec::new(),
                start,
                end,
                &TOKEN_BOUNDS,
                &vals(&|u| u.input),
            )],
        ),
        histogram_metric(
            "strands.event_loop.output.tokens",
            "token",
            "",
            temporality::CUMULATIVE,
            vec![histogram_point(
                Vec::new(),
                start,
                end,
                &TOKEN_BOUNDS,
                &vals(&|u| u.output),
            )],
        ),
        histogram_metric(
            "strands.event_loop.cache_read.input.tokens",
            "token",
            "",
            temporality::CUMULATIVE,
            vec![histogram_point(
                Vec::new(),
                start,
                end,
                &TOKEN_BOUNDS,
                &vals(&|u| u.cache_read),
            )],
        ),
        histogram_metric(
            "strands.event_loop.cache_write.input.tokens",
            "token",
            "",
            temporality::CUMULATIVE,
            vec![histogram_point(
                Vec::new(),
                start,
                end,
                &TOKEN_BOUNDS,
                &vals(&|u| u.cache_write),
            )],
        ),
    ]
}

// ------------------------------------------------------------------ Mastra

#[allow(
    clippy::too_many_lines,
    reason = "workflow, step, agent, chat and tool spans"
)]
fn mastra(sessions: &[Session], opts: &Opts) -> Rendered {
    let resource = node_resource("mastra-app", &[]);
    let sc = scope("@mastra/otel-exporter", "0.5.2");
    let mut turns: Vec<TurnSpans> = Vec::new();
    for sess in sessions {
        let thread = sess.conversation_id.clone();
        for turn in &sess.turns {
            let mut spans = Vec::new();
            let root = &turn.root;
            let meta = |a: &mut Attrs| {
                a.str("mastra.metadata.threadId", &thread)
                    .str("mastra.metadata.resourceId", &sess.user_id);
            };
            let mut wa = Attrs::new();
            wa.str("gen_ai.operation.name", "invoke_workflow")
                .str("mastra.span.type", "workflow_run")
                .str("gen_ai.workflow.name", &root.name)
                .str("gen_ai.conversation.id", &thread);
            meta(&mut wa);
            wa.str("mastra.tags", "[\"prod\"]");
            if opts.content {
                wa.json(
                    "mastra.workflow_run.input",
                    &json!({"message": turn.user_message.joined_text()}),
                );
            }
            spans.push((
                0,
                SpanB::new(
                    &root.ids.trace_id,
                    &root.ids.span_id,
                    &[],
                    &format!("invoke_workflow {}", root.name),
                    span_kind::INTERNAL,
                )
                .time(root.start_ns, root.end_ns)
                .attrs(wa.done())
                .build(),
            ));
            let agents: Vec<&AgentRun> = root
                .ops
                .iter()
                .filter_map(|o| if let Op::Agent(a) = o { Some(a) } else { None })
                .collect();
            let solo;
            let agents = if agents.is_empty() {
                solo = solo_agent(root);
                vec![&solo]
            } else {
                agents
            };
            for agent in agents {
                let step_id = derived_id(&agent.ids.span_id, "step");
                let step_name = format!("{}-step", agent.name);
                let mut sa = Attrs::new();
                sa.str("mastra.span.type", "workflow_step");
                meta(&mut sa);
                spans.push((
                    0,
                    SpanB::new(
                        &agent.ids.trace_id,
                        &step_id,
                        &root.ids.span_id,
                        &format!("workflow_step {step_name}"),
                        span_kind::INTERNAL,
                    )
                    .time(agent.start_ns, agent.end_ns)
                    .attrs(sa.done())
                    .build(),
                ));
                let mut aa = Attrs::new();
                aa.str("gen_ai.operation.name", "invoke_agent")
                    .str("mastra.span.type", "agent_run")
                    .str("gen_ai.agent.id", format!("{}Agent", agent.name))
                    .str("gen_ai.agent.name", titlecase(&agent.name) + " Agent")
                    .str("gen_ai.conversation.id", &thread);
                meta(&mut aa);
                spans.push((
                    0,
                    SpanB::new(
                        &agent.ids.trace_id,
                        &agent.ids.span_id,
                        &step_id,
                        &format!("invoke_agent {}Agent", agent.name),
                        span_kind::INTERNAL,
                    )
                    .time(agent.start_ns, agent.end_ns)
                    .attrs(aa.done())
                    .build(),
                ));
                for op in &agent.ops {
                    match op {
                        Op::Llm(c) => {
                            let mut a = Attrs::new();
                            a.str("gen_ai.operation.name", "chat")
                                .str("mastra.span.type", "model_inference")
                                .str("gen_ai.provider.name", c.provider.otel_name())
                                .str("gen_ai.request.model", &c.request_model)
                                .dbl("gen_ai.request.temperature", c.temperature);
                            if let Some(u) = &c.usage {
                                a.str("gen_ai.response.model", &c.response_model)
                                    .str("gen_ai.response.id", &c.response_id)
                                    .strs("gen_ai.response.finish_reasons", &[c.finish.openai()])
                                    .int("gen_ai.usage.input_tokens", u.input)
                                    .int("gen_ai.usage.output_tokens", u.output);
                                if u.cache_read > 0 {
                                    a.int("gen_ai.usage.cache_read.input_tokens", u.cache_read);
                                }
                                if u.cache_write > 0 {
                                    a.int(
                                        "gen_ai.usage.cache_creation.input_tokens",
                                        u.cache_write,
                                    );
                                }
                                if u.reasoning > 0 {
                                    a.int("gen_ai.usage.reasoning.output_tokens", u.reasoning);
                                }
                                if let Some(t) = c.ttft_ns {
                                    a.str(
                                        "mastra.completion_start_time",
                                        crate::time::iso_ms(c.start_ns + t),
                                    );
                                }
                            }
                            if opts.content {
                                if let Some(sys) = &c.system {
                                    a.json("gen_ai.system_instructions", &otel_system_json(sys));
                                }
                                a.json("gen_ai.input.messages", &otel_msgs_json(&c.input));
                                if let Some(o) = &c.output {
                                    a.json(
                                        "gen_ai.output.messages",
                                        &J::Array(vec![otel_msg_json(o, Some(c.finish.openai()))]),
                                    );
                                }
                            }
                            meta(&mut a);
                            let sb = SpanB::new(
                                &c.ids.trace_id,
                                &c.ids.span_id,
                                &agent.ids.span_id,
                                &format!("chat {}", c.request_model),
                                span_kind::CLIENT,
                            )
                            .time(c.start_ns, c.end_ns);
                            spans.push((0, with_error(sb, &mut a, c.end_ns, c.error.as_ref())));
                        }
                        Op::Tool(t) => {
                            let mut a = Attrs::new();
                            a.str("gen_ai.operation.name", "execute_tool")
                                .str("mastra.span.type", "tool_call")
                                .str("gen_ai.tool.name", &t.name)
                                .str("gen_ai.tool.call.id", &t.call_id);
                            if opts.content {
                                a.json("gen_ai.tool.call.arguments", &t.arguments);
                                if t.error.is_none() {
                                    a.json("gen_ai.tool.call.result", &t.result);
                                }
                            }
                            meta(&mut a);
                            let sb = SpanB::new(
                                &t.ids.trace_id,
                                &t.ids.span_id,
                                &agent.ids.span_id,
                                &format!("execute_tool {}", t.name),
                                span_kind::CLIENT,
                            )
                            .time(t.start_ns, t.end_ns);
                            spans.push((0, with_error(sb, &mut a, t.end_ns, t.error.as_ref())));
                        }
                        _ => {}
                    }
                }
            }
            turns.push(spans);
        }
    }
    let mut bundle = Bundle::default();
    emit_traces(&mut bundle, opts, "traces", &resource, &[sc], turns);
    Rendered {
        bundle,
        caps: Caps {
            content: opts.content,
            ..Caps::FULL
        },
        notes: vec![
            "Mastra through @mastra/otel-exporter: invoke_workflow > workflow_step > invoke_agent > chat {model} (CLIENT) + execute_tool {tool} (CLIENT); mastra.span.type on every span.",
            "gen_ai.conversation.id = metadata.threadId; also mastra.metadata.threadId and mastra.metadata.resourceId. Scope name and message JSON shape are UNVERIFIED.",
        ],
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::model::Provider;
    use crate::sources::{Opts, Source};
    use crate::workload::{Params, Workload, generate};

    #[test]
    fn a_run_without_sub_agents_gives_every_span_its_own_id() {
        let p = Params::new(
            Provider::OpenAi,
            "gpt-4o-mini",
            "app",
            1_700_000_000_000_000_000,
        );
        let sessions: Vec<Session> = (0..8)
            .flat_map(|seed| {
                [Workload::Single, Workload::ToolLoop, Workload::MultiTurn]
                    .into_iter()
                    .enumerate()
                    .map(move |(i, w)| (w, seed * 10 + i as u64))
            })
            .map(|(w, seed)| generate(w, seed, &p))
            .collect();
        for src in [
            Source::CrewAiOpenLlmetry,
            Source::AgentFramework,
            Source::StrandsLegacy,
            Source::StrandsLatest,
            Source::Mastra,
        ] {
            let r = render(src, &sessions, &Opts::default());
            let mut seen = HashSet::new();
            let mut n = 0;
            for it in &r.bundle.items {
                let Payload::Traces(req) = &it.payload else {
                    continue;
                };
                for s in req
                    .resource_spans
                    .iter()
                    .flat_map(|r| &r.scope_spans)
                    .flat_map(|s| &s.spans)
                {
                    n += 1;
                    assert!(
                        seen.insert((s.trace_id.clone(), s.span_id.clone())),
                        "{src:?}: two spans share an id"
                    );
                }
            }
            assert!(n > 0, "{src:?}: no spans");
        }
    }
}
