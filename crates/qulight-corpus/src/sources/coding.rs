//! Coding agents: Claude Code, Codex CLI, Gemini CLI, Cursor, GitHub
//! Copilot, Cline and Roo Code, Aider and OpenCode.

use std::collections::BTreeMap;

use serde_json::{Value as J, json};

use super::{
    Opts, Rendered, Source, TurnSpans, anthropic_blocks, anthropic_request, anthropic_response,
    derived_id, emit_logs, emit_traces, named_event, otel_msg_json, otel_msgs_json,
    otel_system_json, otel_tool_defs_json, result_text,
};
use crate::emit::{Bundle, Payload};
use crate::expected::Caps;
use crate::model::{AgentRun, LlmCall, Message, Op, Part, Role, Session, ToolExec, Turn, Usage};
use crate::otlp::build::{
    Attrs, LogB, SpanB, histogram_metric, histogram_point, kv, metrics_request, point_double,
    point_int, s, scope, sum_metric,
};
use crate::otlp::{KeyValue, LogRecord, Metric, severity, span_kind, temporality};
use crate::rng::hex;
use crate::sources::otel::{MetricGen, genai_metrics};
use crate::time::{NS_PER_MS, NS_PER_S, iso_ms, unix_ms, unix_s};

pub(super) fn render(src: Source, sessions: &[Session], opts: &Opts) -> Rendered {
    match src {
        Source::ClaudeCode => claude_code(sessions, opts, false),
        Source::ClaudeCodeFull => claude_code(sessions, opts, true),
        Source::ClaudeCodeHooks => claude_hooks(sessions),
        Source::Codex => codex(sessions, opts),
        Source::GeminiCli => gemini_cli(sessions, opts),
        Source::CursorHooks => cursor_hooks(sessions),
        Source::CursorEnterprise => cursor_enterprise(sessions, opts),
        Source::CopilotVsCode => copilot(sessions, opts, false),
        Source::CopilotCli => copilot(sessions, opts, true),
        Source::ClineOtel => cline_otel(sessions, opts),
        Source::ClineTaskFiles => cline_files(sessions),
        Source::Aider => aider(sessions),
        _ => opencode(sessions, opts),
    }
}

/// The coding agents of [`Source::render_small`].
pub(super) fn render_small(src: Source, sessions: &[Session], opts: &Opts) -> Option<Rendered> {
    match src {
        Source::ClaudeCode => Some(claude_code(sessions, opts, false)),
        Source::Codex => Some(codex(sessions, opts)),
        Source::GeminiCli => Some(gemini_cli(sessions, opts)),
        _ => None,
    }
}

// ------------------------------------------------------------------ shared

/// One thing that happened in a coding session, in time order, with the agent it ran in.
enum Ev<'a> {
    Llm {
        c: &'a LlmCall,
        agent: Option<&'a str>,
        parent: Option<&'a str>,
    },
    Tool {
        t: &'a ToolExec,
        agent: Option<&'a str>,
        parent: Option<&'a str>,
    },
    SubStart {
        run: &'a AgentRun,
        parent: Option<&'a str>,
        tool: &'a ToolExec,
    },
    SubDone {
        run: &'a AgentRun,
        parent: Option<&'a str>,
        tool: &'a ToolExec,
    },
}

fn flatten<'a>(run: &'a AgentRun, parent: Option<&'a str>, out: &mut Vec<Ev<'a>>) {
    let me = run.agent_key.as_deref();
    for op in &run.ops {
        match op {
            Op::Llm(c) => out.push(Ev::Llm {
                c,
                agent: me,
                parent,
            }),
            Op::Tool(t) => {
                if let Some(sub) = &t.subagent {
                    out.push(Ev::SubStart {
                        run: sub,
                        parent: me,
                        tool: t,
                    });
                    flatten(sub, me, out);
                    out.push(Ev::SubDone {
                        run: sub,
                        parent: me,
                        tool: t,
                    });
                }
                out.push(Ev::Tool {
                    t,
                    agent: me,
                    parent,
                });
            }
            Op::Agent(a) => flatten(a, me, out),
            _ => {}
        }
    }
}

fn events(turn: &Turn) -> Vec<Ev<'_>> {
    let mut v = Vec::new();
    flatten(&turn.root, None, &mut v);
    v
}

fn resource(name: &str, version: &str, lang: &str, extra: &[(&str, &str)]) -> Vec<KeyValue> {
    let mut v = vec![
        kv("service.name", s(name)),
        kv("service.version", s(version)),
        kv("telemetry.sdk.language", s(lang)),
        kv("telemetry.sdk.name", s("opentelemetry")),
    ];
    for (k, val) in extra {
        v.push(kv(*k, s(*val)));
    }
    v
}

fn ms(a: u64, b: u64) -> u64 {
    b.saturating_sub(a) / NS_PER_MS
}

fn last_text(c: &LlmCall) -> String {
    c.output.as_ref().map_or_default(|m| m.joined_text())
}

fn final_answer(run: &AgentRun) -> String {
    run.llm_calls_direct()
        .last()
        .map_or_default(|c| last_text(c))
}

fn turn_cost(turn: &Turn) -> f64 {
    turn.root.llm_calls().iter().map(|c| c.cost_usd).sum()
}

fn session_bounds(sessions: &[Session]) -> (u64, u64) {
    let start = sessions.iter().map(|s| s.start_ns).min().unwrap_or(0);
    let end = sessions.iter().map(|s| s.end_ns).max().unwrap_or(0) + NS_PER_S;
    (start, end)
}

fn transcript_dir(sess: &Session) -> String {
    format!("/home/dev/.claude/projects/{}", sess.cwd.replace('/', "-"))
}

/// Sum of usage by a key (model, query source).
type UsageBy = BTreeMap<(String, &'static str), Usage>;

fn add_usage(by: &mut UsageBy, model: &str, src: &'static str, u: &Usage) {
    by.entry((model.to_owned(), src)).or_default().add(u);
}

// ------------------------------------------------------------------ Claude Code

const CC_VERSION: &str = "2.1.330";

fn cc_resource() -> Vec<KeyValue> {
    resource(
        "claude-code",
        CC_VERSION,
        "nodejs",
        &[
            ("os.type", "linux"),
            ("os.version", "6.8.0-49-generic"),
            ("host.arch", "amd64"),
        ],
    )
}

struct CcCtx<'a> {
    sess: &'a Session,
    org: String,
    account: String,
    seq: u64,
}

impl CcCtx<'_> {
    fn standard(&self, a: &mut Attrs) {
        a.str("session.id", &self.sess.conversation_id)
            .str("organization.id", &self.org)
            .str("user.account_uuid", &self.account)
            .str("user.id", &self.sess.user_id)
            .str("terminal.type", "vscode");
    }

    fn log(
        &mut self,
        ts: u64,
        name: &str,
        prompt_id: &str,
        opts: &Opts,
        f: impl FnOnce(&mut Attrs),
    ) -> LogRecord {
        self.seq += 1;
        let mut a = Attrs::new();
        a.str("event.name", name)
            .str("event.timestamp", iso_ms(ts))
            .int("event.sequence", self.seq);
        self.standard(&mut a);
        a.str("prompt.id", prompt_id);
        f(&mut a);
        let mut lb = LogB::new(ts)
            .body(s(format!("claude_code.{name}")))
            .attrs(a.done());
        if !opts.event_name_attr {
            lb = lb.event_name(&format!("claude_code.{name}"));
        }
        lb.build()
    }
}

const BODY_MAX: usize = 61_440;

fn body_attrs(a: &mut Attrs, body: &J, req_id: &str) {
    let text = body.to_string();
    let len = text.encode_utf16().count();
    let (shown, truncated) = if len > BODY_MAX {
        let mut cut = String::new();
        let mut n = 0;
        for ch in text.chars() {
            n += ch.len_utf16();
            if n > BODY_MAX {
                break;
            }
            cut.push(ch);
        }
        (cut, true)
    } else {
        (text, false)
    };
    a.str("body", shown)
        .int("body_length", len as u64)
        .bool("body_truncated", truncated)
        .str("request_body_id", req_id);
}

#[allow(
    clippy::too_many_lines,
    reason = "all Claude Code log events in one pass"
)]
fn claude_code(sessions: &[Session], opts: &Opts, full: bool) -> Rendered {
    let res = cc_resource();
    let log_scope = scope("com.anthropic.claude_code.events", CC_VERSION);
    let mut bundle = Bundle::default();
    let mut log_turns: Vec<Vec<LogRecord>> = Vec::new();
    let mut span_turns: Vec<TurnSpans> = Vec::new();
    let mut metric_reqs = Vec::new();
    let content = full && opts.content;
    for sess in sessions {
        let mut cx = CcCtx {
            sess,
            org: format!(
                "org-{}",
                &hex(&derived_id(sess.user_id.as_bytes(), "org"))[..12]
            ),
            account: crate::rng::Rng::new(crate::rng::fnv1a(&sess.user_id)).uuid(),
            seq: 0,
        };
        for (ti, turn) in sess.turns.iter().enumerate() {
            let mut logs = Vec::new();
            let mut spans: TurnSpans = Vec::new();
            let pid = turn.prompt_id.as_str();
            let root = &turn.root;
            let prompt = turn.user_message.joined_text();
            logs.push(cx.log(root.start_ns, "user_prompt", pid, opts, |a| {
                a.int("prompt_length", prompt.chars().count() as u64);
                if content {
                    a.str("prompt", &prompt);
                }
            }));
            let mut by: UsageBy = BTreeMap::new();
            let mut cost_by: BTreeMap<(String, &'static str), f64> = BTreeMap::new();
            let mut added = 0u64;
            let mut removed = 0u64;
            let mut cli_time = 0u64;
            let mut tool_span_of: BTreeMap<&str, Vec<u8>> = BTreeMap::new();
            for ev in events(turn) {
                match ev {
                    Ev::Llm { c, agent, parent } => {
                        let qs = if agent.is_some() { "subagent" } else { "main" };
                        cli_time += c.end_ns - c.start_ns;
                        let req_body_id =
                            format!("rb_{}", &hex(&derived_id(&c.ids.span_id, "rb"))[..16]);
                        if full && content {
                            let rq = anthropic_request(c);
                            logs.push(cx.log(c.start_ns, "api_request_body", pid, opts, |a| {
                                a.str("model", &c.request_model)
                                    .str("request_id", &c.request_id);
                                body_attrs(a, &rq, &req_body_id);
                            }));
                        }
                        if let Some(e) = &c.error {
                            logs.push(cx.log(c.end_ns, "api_error", pid, opts, |a| {
                                a.str("model", &c.request_model)
                                    .str("error", &e.message)
                                    .str(
                                        "status_code",
                                        e.http_status.map_or_else(String::new, |v| v.to_string()),
                                    )
                                    .int("duration_ms", ms(c.start_ns, c.end_ns))
                                    .int("attempt", u64::from(c.attempt))
                                    .str("request_id", &c.request_id);
                                if full {
                                    a.opt_str("agent_id", agent)
                                        .opt_str("parent_agent_id", parent);
                                }
                            }));
                            if full {
                                let mut sa = Attrs::new();
                                sa.str("gen_ai.system", "anthropic")
                                    .str("gen_ai.request.model", &c.request_model)
                                    .int("attempt", u64::from(c.attempt));
                                let pspan = parent_span(&tool_span_of, agent, &root.ids.span_id);
                                spans.push((
                                    0,
                                    SpanB::new(
                                        &c.ids.trace_id,
                                        &c.ids.span_id,
                                        &pspan,
                                        "claude_code.llm_request",
                                        span_kind::INTERNAL,
                                    )
                                    .time(c.start_ns, c.end_ns)
                                    .attrs(sa.done())
                                    .error(c.end_ns, &e.kind, &e.message)
                                    .build(),
                                ));
                            }
                            continue;
                        }
                        let Some(u) = c.usage else { continue };
                        add_usage(&mut by, &c.request_model, qs, &u);
                        *cost_by.entry((c.request_model.clone(), qs)).or_default() += c.cost_usd;
                        logs.push(cx.log(c.end_ns, "api_request", pid, opts, |a| {
                            a.str("model", &c.request_model)
                                .dbl("cost_usd", c.cost_usd)
                                .int("cost_usd_micros", micros(c.cost_usd))
                                .int("duration_ms", ms(c.start_ns, c.end_ns))
                                .int("input_tokens", u.uncached_input())
                                .int("output_tokens", u.output)
                                .int("cache_read_tokens", u.cache_read)
                                .int("cache_creation_tokens", u.cache_write)
                                .int("cache_creation_5m_tokens", u.cache_write)
                                .int("cache_creation_1h_tokens", 0)
                                .str("request_id", &c.request_id)
                                .str("speed", "normal")
                                .str("query_source", qs);
                            if full {
                                a.opt_str("agent_id", agent)
                                    .opt_str("parent_agent_id", parent);
                            }
                        }));
                        if full && content {
                            let rs = anthropic_response(c);
                            logs.push(cx.log(c.end_ns, "api_response_body", pid, opts, |a| {
                                a.str("model", &c.request_model)
                                    .str("request_id", &c.request_id);
                                body_attrs(a, &rs, &req_body_id);
                            }));
                        }
                        if agent.is_none()
                            && c.output
                                .as_ref()
                                .is_some_and(|o| o.tool_calls().next().is_none())
                        {
                            let text = last_text(c);
                            logs.push(cx.log(c.end_ns, "assistant_response", pid, opts, |a| {
                                a.int("response_length", text.chars().count() as u64)
                                    .str("model", &c.request_model)
                                    .str("request_id", &c.request_id)
                                    .str("query_source", qs);
                                if content {
                                    a.str("response", &text);
                                }
                            }));
                        }
                        if full {
                            let mut sa = Attrs::new();
                            sa.str("gen_ai.system", "anthropic")
                                .str("gen_ai.request.model", &c.request_model)
                                .str("gen_ai.response.id", &c.response_id)
                                .int("input_tokens", u.uncached_input())
                                .int("output_tokens", u.output)
                                .int("cache_read_tokens", u.cache_read)
                                .int("cache_creation_tokens", u.cache_write)
                                .int("ttft_ms", c.ttft_ns.unwrap_or(0) / NS_PER_MS)
                                .str("stop_reason", c.finish.anthropic())
                                .opt_str("agent_id", agent)
                                .opt_str("parent_agent_id", parent);
                            let pspan = parent_span(&tool_span_of, agent, &root.ids.span_id);
                            spans.push((
                                0,
                                SpanB::new(
                                    &c.ids.trace_id,
                                    &c.ids.span_id,
                                    &pspan,
                                    "claude_code.llm_request",
                                    span_kind::INTERNAL,
                                )
                                .time(c.start_ns, c.end_ns)
                                .attrs(sa.done())
                                .build(),
                            ));
                        }
                    }
                    Ev::SubStart { run, tool, .. } => {
                        if let Some(k) = run.agent_key.as_deref() {
                            tool_span_of.insert(k, tool.ids.span_id.clone());
                        }
                    }
                    Ev::SubDone { run, parent, tool } => {
                        if full {
                            let u = run.usage();
                            let last = run
                                .llm_calls_direct()
                                .last()
                                .and_then(|c| c.usage)
                                .map_or(0, |u| u.total());
                            logs.push(cx.log(run.end_ns, "subagent_completed", pid, opts, |a| {
                                a.str(
                                    "agent_type",
                                    run.agent_type.as_deref().unwrap_or("general-purpose"),
                                )
                                .str("agent.source", "built-in")
                                .bool("is_built_in", true)
                                .bool("is_async", false)
                                .int("total_tokens", last)
                                .int("total_tool_uses", run.tools().len() as u64)
                                .int("duration_ms", ms(run.start_ns, run.end_ns))
                                .str("model", &run.model)
                                .str("final_model", &run.model)
                                .bool("model_swapped", false)
                                .opt_str("agent_id", run.agent_key.as_deref())
                                .opt_str("parent_agent_id", parent)
                                .str("tool_use_id", &tool.call_id);
                            }));
                            let _ = u;
                        }
                    }
                    Ev::Tool { t, agent, parent } => {
                        let decided = t.start_ns;
                        logs.push(cx.log(decided, "tool_decision", pid, opts, |a| {
                            a.str("tool_name", &t.name)
                                .str("tool_use_id", &t.call_id)
                                .str("decision", "accept")
                                .str(
                                    "source",
                                    if matches!(t.name.as_str(), "Read" | "Grep" | "Glob") {
                                        "config"
                                    } else {
                                        "user_temporary"
                                    },
                                )
                                .str("permission_mode", "default");
                            if full {
                                a.opt_str("agent_id", agent)
                                    .opt_str("parent_agent_id", parent);
                                if content {
                                    a.str("tool_parameters", t.arguments.to_string());
                                }
                            }
                        }));
                        let out_len = result_text(&t.result).len() as u64;
                        logs.push(cx.log(t.end_ns, "tool_result", pid, opts, |a| {
                            a.str("tool_name", &t.name)
                                .str("tool_use_id", &t.call_id)
                                .str("success", if t.error.is_some() { "false" } else { "true" })
                                .int("duration_ms", ms(t.start_ns, t.end_ns))
                                .str("decision_type", "accept")
                                .str("decision_source", "config")
                                .int(
                                    "tool_input_size_bytes",
                                    t.arguments.to_string().len() as u64,
                                )
                                .int("tool_result_size_bytes", out_len);
                            if let Some(e) = &t.error {
                                a.str("error_type", &e.kind);
                                if full {
                                    a.str("error", &e.message);
                                }
                            }
                            if full {
                                a.opt_str("agent_id", agent)
                                    .opt_str("parent_agent_id", parent);
                                if content {
                                    a.str("tool_parameters", t.arguments.to_string())
                                        .str("tool_input", t.arguments.to_string());
                                }
                            }
                        }));
                        if let Some((ad, rm)) = t.lines_changed {
                            added += ad;
                            removed += rm;
                        }
                        if full {
                            let mut sa = Attrs::new();
                            sa.str("tool_name", &t.name)
                                .str("tool_use_id", &t.call_id)
                                .str("gen_ai.tool.call.id", &t.call_id);
                            if let Some(sub) = &t.subagent {
                                sa.str(
                                    "subagent_type",
                                    sub.agent_type.as_deref().unwrap_or("general-purpose"),
                                );
                            }
                            if let Some(p) = t.arguments.get("file_path").and_then(J::as_str) {
                                sa.str("file_path", p);
                            }
                            if let Some(cmd) = t.arguments.get("command").and_then(J::as_str) {
                                sa.str("full_command", cmd);
                            }
                            let pspan = parent_span(&tool_span_of, agent, &root.ids.span_id);
                            let mut sb = SpanB::new(
                                &t.ids.trace_id,
                                &t.ids.span_id,
                                &pspan,
                                "claude_code.tool",
                                span_kind::INTERNAL,
                            )
                            .time(t.start_ns, t.end_ns)
                            .attrs(sa.done());
                            if content && t.error.is_none() {
                                sb = sb.event(
                                    t.end_ns,
                                    "tool.output",
                                    vec![kv("output", s(result_text(&t.result)))],
                                );
                            }
                            spans.push((
                                0,
                                match &t.error {
                                    Some(e) => sb.error(t.end_ns, &e.kind, &e.message).build(),
                                    None => sb.build(),
                                },
                            ));
                            let ex = derived_id(&t.ids.span_id, "exec");
                            spans.push((
                                0,
                                SpanB::new(
                                    &t.ids.trace_id,
                                    &ex,
                                    &t.ids.span_id,
                                    "claude_code.tool.execution",
                                    span_kind::INTERNAL,
                                )
                                .time(t.start_ns + NS_PER_MS.min(t.end_ns - t.start_ns), t.end_ns)
                                .build(),
                            ));
                        }
                    }
                }
            }
            if full {
                let mut ia = Attrs::new();
                ia.str("session.id", &sess.conversation_id)
                    .str("prompt.id", pid)
                    .int("interaction.sequence", ti as u64 + 1);
                if content {
                    ia.str("user_prompt", &prompt);
                }
                spans.push((
                    0,
                    SpanB::new(
                        &root.ids.trace_id,
                        &root.ids.span_id,
                        &[],
                        "claude_code.interaction",
                        span_kind::INTERNAL,
                    )
                    .time(root.start_ns, root.end_ns)
                    .attrs(ia.done())
                    .build(),
                ));
            }
            log_turns.push(logs);
            span_turns.push(spans);
            // Delta metrics: one export per turn (the 60 s interval rounded to a turn).
            let start = if ti == 0 {
                sess.start_ns
            } else {
                sess.turns[ti - 1].root.end_ns
            };
            let end = root.end_ns;
            metric_reqs.push(cc_metrics(
                &cx,
                start,
                end,
                ti == 0,
                &by,
                &cost_by,
                (added, removed),
                cli_time,
            ));
        }
    }
    emit_logs(&mut bundle, opts, "logs", &res, &log_scope, log_turns);
    if full {
        emit_traces(
            &mut bundle,
            opts,
            "traces",
            &res,
            &[scope("com.anthropic.claude_code.tracing", CC_VERSION)],
            span_turns,
        );
    }
    for (i, m) in metric_reqs.into_iter().enumerate() {
        bundle.push(
            format!("metrics-{i:03}"),
            Payload::Metrics(metrics_request(
                res.clone(),
                scope("com.anthropic.claude_code", CC_VERSION),
                m,
            )),
        );
    }
    let caps = Caps {
        content,
        reasoning: false,
        cost: true,
        ..Caps::FULL
    };
    let notes = if full {
        vec![
            "Claude Code with OTEL_LOG_USER_PROMPTS, OTEL_LOG_ASSISTANT_RESPONSES, OTEL_LOG_TOOL_DETAILS, OTEL_LOG_TOOL_CONTENT and OTEL_LOG_RAW_API_BODIES on, plus CLAUDE_CODE_ENHANCED_TELEMETRY_BETA traces.",
            "api_request input_tokens EXCLUDE cache (Anthropic style): input = input_tokens + cache_read_tokens + cache_creation_tokens. Sub-agent events carry agent_id; parent_agent_id is absent for the main agent.",
            "Sub-agent llm_request spans hang under the Task tool span. api_request_body / api_response_body are cut at 61440 UTF-16 units with body_truncated=true.",
            "Log body holds claude_code.<name> and event.name holds the short name (body placement UNVERIFIED). Metrics are DELTA sums with double values, one export per turn here.",
        ]
    } else {
        vec![
            "Claude Code defaults with telemetry on: logs and delta metrics, all content flags off (no prompt, response, tool parameters or bodies).",
            "api_request input_tokens EXCLUDE cache (Anthropic style): input = input_tokens + cache_read_tokens + cache_creation_tokens. Cost from cost_usd (illustrative prices).",
            "Metrics are DELTA temporality (the Claude Code default): sum the points, never take the last value. Value types of log attributes are UNVERIFIED; ints are used here.",
        ]
    };
    Rendered {
        bundle,
        caps,
        notes,
    }
}

fn parent_span(
    tool_span_of: &BTreeMap<&str, Vec<u8>>,
    agent: Option<&str>,
    root: &[u8],
) -> Vec<u8> {
    agent
        .and_then(|k| tool_span_of.get(k).cloned())
        .unwrap_or_else(|| root.to_vec())
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "cost in micro dollars"
)]
fn micros(usd: f64) -> u64 {
    (usd * 1_000_000.0).round().max(0.0) as u64
}

#[allow(
    clippy::cast_precision_loss,
    reason = "metric values are doubles in the JS SDK"
)]
fn cc_metrics(
    cx: &CcCtx<'_>,
    start: u64,
    end: u64,
    first: bool,
    by: &UsageBy,
    cost_by: &BTreeMap<(String, &'static str), f64>,
    lines: (u64, u64),
    cli_ns: u64,
) -> Vec<Metric> {
    let base = || {
        let mut a = Attrs::new();
        cx.standard(&mut a);
        a
    };
    let mut out = Vec::new();
    if first {
        let mut a = base();
        a.str("start_type", "fresh");
        out.push(sum_metric(
            "claude_code.session.count",
            "count",
            "Count of CLI sessions started",
            temporality::DELTA,
            vec![point_double(a.done(), start, end, 1.0)],
        ));
    }
    let mut tok = Vec::new();
    for ((model, qs), u) in by {
        for (ty, v) in [
            ("input", u.uncached_input()),
            ("output", u.output),
            ("cacheRead", u.cache_read),
            ("cacheCreation", u.cache_write),
        ] {
            if v > 0 {
                let mut a = base();
                a.str("model", model)
                    .str("query_source", *qs)
                    .str("speed", "normal")
                    .str("type", ty);
                tok.push(point_double(a.done(), start, end, v as f64));
            }
        }
    }
    if !tok.is_empty() {
        out.push(sum_metric(
            "claude_code.token.usage",
            "tokens",
            "Number of tokens used",
            temporality::DELTA,
            tok,
        ));
    }
    let cost: Vec<_> = cost_by
        .iter()
        .map(|((model, qs), v)| {
            let mut a = base();
            a.str("model", model)
                .str("query_source", *qs)
                .str("speed", "normal");
            point_double(a.done(), start, end, *v)
        })
        .collect();
    if !cost.is_empty() {
        out.push(sum_metric(
            "claude_code.cost.usage",
            "USD",
            "Cost of the Claude Code session",
            temporality::DELTA,
            cost,
        ));
    }
    if lines.0 + lines.1 > 0 {
        let model = by.keys().next().map_or_default(|k| k.0.clone());
        let pts = [("added", lines.0), ("removed", lines.1)]
            .iter()
            .filter(|(_, v)| *v > 0)
            .map(|(ty, v)| {
                let mut a = base();
                a.str("type", *ty).str("model", &model);
                point_double(a.done(), start, end, *v as f64)
            })
            .collect();
        out.push(sum_metric(
            "claude_code.lines_of_code.count",
            "count",
            "Count of lines of code modified",
            temporality::DELTA,
            pts,
        ));
    }
    let mut a = base();
    a.str("type", "cli");
    out.push(sum_metric(
        "claude_code.active_time.total",
        "s",
        "Total active time in seconds",
        temporality::DELTA,
        vec![point_double(a.done(), start, end, cli_ns as f64 / 1e9)],
    ));
    out
}

// ------------------------------------------------------------------ Claude Code hooks + transcript

#[allow(clippy::too_many_lines, reason = "hook events and transcript lines")]
fn claude_hooks(sessions: &[Session]) -> Rendered {
    let mut bundle = Bundle::default();
    let mut n = 0usize;
    for sess in sessions {
        let tpath = format!("{}/{}.jsonl", transcript_dir(sess), sess.conversation_id);
        let mut push = |b: &mut Bundle,
                        ev: &str,
                        extra: J,
                        prompt_id: Option<&str>,
                        agent: Option<(&str, &str)>| {
            n += 1;
            let mut o = json!({
                "session_id": sess.conversation_id,
                "transcript_path": tpath,
                "cwd": sess.cwd,
                "permission_mode": "default",
                "hook_event_name": ev,
            });
            if let Some(p) = prompt_id {
                o["prompt_id"] = J::String(p.to_owned());
            }
            if let Some((id, ty)) = agent {
                o["agent_id"] = J::String(id.to_owned());
                o["agent_type"] = J::String(ty.to_owned());
            }
            if let (J::Object(m), J::Object(x)) = (&mut o, extra) {
                m.extend(x);
            }
            b.push(format!("hooks/{n:03}-{ev}"), Payload::Json(o));
        };
        let model = sess
            .turns
            .first()
            .map_or_else(String::new, |t| t.root.model.clone());
        push(
            &mut bundle,
            "SessionStart",
            json!({"source": "startup", "model": model}),
            None,
            None,
        );
        let mut lines: Vec<J> = Vec::new();
        let mut sub_lines: BTreeMap<String, Vec<J>> = BTreeMap::new();
        let mut parent_uuid: Option<String> = None;
        let line = |lines: &mut Vec<J>,
                    parent_uuid: &mut Option<String>,
                    ts: u64,
                    kind: &str,
                    msg: J,
                    side: bool,
                    seed: &[u8]| {
            let uuid = crate::rng::Rng::new(crate::rng::fnv1a(&hex(seed))).uuid();
            let mut l = json!({
                "parentUuid": parent_uuid.clone(),
                "isSidechain": side,
                "userType": "external",
                "cwd": sess.cwd,
                "sessionId": sess.conversation_id,
                "version": CC_VERSION,
                "type": kind,
                "message": msg,
                "uuid": uuid,
                "timestamp": iso_ms(ts),
            });
            if kind == "assistant" {
                l["requestId"] = J::String(format!("req_{}", &hex(seed)[..16]));
            }
            *parent_uuid = Some(uuid);
            lines.push(l);
        };
        for turn in &sess.turns {
            let pid = Some(turn.prompt_id.as_str());
            let prompt = turn.user_message.joined_text();
            push(
                &mut bundle,
                "UserPromptSubmit",
                json!({"prompt": prompt}),
                pid,
                None,
            );
            line(
                &mut lines,
                &mut parent_uuid,
                turn.root.start_ns,
                "user",
                json!({"role": "user", "content": prompt}),
                false,
                &derived_id(&turn.root.ids.span_id, "u"),
            );
            let mut sub_parent: BTreeMap<String, Option<String>> = BTreeMap::new();
            for ev in events(turn) {
                match ev {
                    Ev::Llm { c, agent, .. } => {
                        let Some(o) = &c.output else { continue };
                        let mut msg = json!({"id": c.response_id, "type": "message", "role": "assistant", "model": c.response_model, "content": anthropic_blocks(o), "stop_reason": c.finish.anthropic(), "stop_sequence": null, "usage": super::anthropic_usage(c)});
                        msg["usage"]["service_tier"] = J::String("standard".into());
                        match agent {
                            Some(k) => {
                                let v = sub_lines.entry(k.to_owned()).or_default();
                                let p = sub_parent.entry(k.to_owned()).or_default();
                                line(v, p, c.end_ns, "assistant", msg, true, &c.ids.span_id);
                            }
                            None => line(
                                &mut lines,
                                &mut parent_uuid,
                                c.end_ns,
                                "assistant",
                                msg,
                                false,
                                &c.ids.span_id,
                            ),
                        }
                    }
                    Ev::Tool { t, agent, .. } => {
                        let ag = agent.map(|k| (k, "Explore"));
                        push(
                            &mut bundle,
                            "PreToolUse",
                            json!({"tool_name": t.name, "tool_input": t.arguments, "tool_use_id": t.call_id}),
                            pid,
                            ag,
                        );
                        let block = match &t.error {
                            Some(e) => {
                                json!({"type": "tool_result", "tool_use_id": t.call_id, "content": e.message, "is_error": true})
                            }
                            None => {
                                json!({"type": "tool_result", "tool_use_id": t.call_id, "content": result_text(&t.result)})
                            }
                        };
                        match &t.error {
                            Some(e) => push(
                                &mut bundle,
                                "PostToolUseFailure",
                                json!({"tool_name": t.name, "tool_input": t.arguments, "tool_use_id": t.call_id, "error": e.message, "is_interrupt": false, "duration_ms": ms(t.start_ns, t.end_ns)}),
                                pid,
                                ag,
                            ),
                            None => push(
                                &mut bundle,
                                "PostToolUse",
                                json!({"tool_name": t.name, "tool_input": t.arguments, "tool_response": cc_tool_response(t), "tool_use_id": t.call_id, "duration_ms": ms(t.start_ns, t.end_ns)}),
                                pid,
                                ag,
                            ),
                        }
                        let msg = json!({"role": "user", "content": [block]});
                        match agent {
                            Some(k) => {
                                let v = sub_lines.entry(k.to_owned()).or_default();
                                let p = sub_parent.entry(k.to_owned()).or_default();
                                line(
                                    v,
                                    p,
                                    t.end_ns,
                                    "user",
                                    msg,
                                    true,
                                    &derived_id(&t.ids.span_id, "r"),
                                );
                            }
                            None => line(
                                &mut lines,
                                &mut parent_uuid,
                                t.end_ns,
                                "user",
                                msg,
                                false,
                                &derived_id(&t.ids.span_id, "r"),
                            ),
                        }
                    }
                    Ev::SubStart { run, .. } => {
                        let k = run.agent_key.clone().unwrap_or_default();
                        let ty = run.agent_type.clone().unwrap_or_default();
                        push(
                            &mut bundle,
                            "SubagentStart",
                            json!({}),
                            pid,
                            Some((&k, &ty)),
                        );
                        let first = run
                            .llm_calls_direct()
                            .first()
                            .and_then(|c| c.input.first().map(|m| m.joined_text()))
                            .unwrap_or_default();
                        let v = sub_lines.entry(k.clone()).or_default();
                        let p = sub_parent.entry(k.clone()).or_default();
                        line(
                            v,
                            p,
                            run.start_ns,
                            "user",
                            json!({"role": "user", "content": first}),
                            true,
                            &derived_id(&run.ids.span_id, "u"),
                        );
                    }
                    Ev::SubDone { run, .. } => {
                        let k = run.agent_key.clone().unwrap_or_default();
                        let ty = run.agent_type.clone().unwrap_or_default();
                        let path = format!(
                            "{}/{}/subagents/agent-{k}.jsonl",
                            transcript_dir(sess),
                            sess.conversation_id
                        );
                        push(
                            &mut bundle,
                            "SubagentStop",
                            json!({"stop_hook_active": false, "agent_transcript_path": path, "last_assistant_message": final_answer(run)}),
                            pid,
                            Some((&k, &ty)),
                        );
                    }
                }
            }
            push(
                &mut bundle,
                "Stop",
                json!({"stop_hook_active": false, "last_assistant_message": final_answer(&turn.root), "background_tasks": [], "session_crons": []}),
                pid,
                None,
            );
        }
        push(
            &mut bundle,
            "SessionEnd",
            json!({"reason": "prompt_input_exit"}),
            None,
            None,
        );
        bundle.push(
            format!("transcript/{}", sess.conversation_id),
            Payload::JsonLines(lines),
        );
        for (k, v) in sub_lines {
            bundle.push(
                format!("transcript/{}/subagents/agent-{k}", sess.conversation_id),
                Payload::JsonLines(v),
            );
        }
    }
    Rendered {
        bundle,
        caps: Caps {
            reasoning: false,
            failed_calls: false,
            ..Caps::FULL
        },
        notes: vec![
            "Claude Code command hooks: one stdin JSON per event under hooks/, plus the session transcript JSONL (main and subagents/agent-<id>.jsonl).",
            "Hooks carry no tokens or cost: tokens come from transcript assistant lines message.usage (input_tokens EXCLUDES cache). The transcript line schema is UNVERIFIED (undocumented); one line per message here, real files may split a message per content block.",
            "Failed API calls do not appear in the transcript. tool_response shapes for PostToolUse are illustrative.",
        ],
    }
}

fn cc_tool_response(t: &ToolExec) -> J {
    match t.name.as_str() {
        "Write" | "Edit" => {
            json!({"filePath": t.arguments.get("file_path").cloned().unwrap_or(J::Null), "type": if t.name == "Write" { "create" } else { "update" }})
        }
        "Bash" => json!({"stdout": result_text(&t.result), "stderr": "", "interrupted": false}),
        _ => t.result.clone(),
    }
}

// ------------------------------------------------------------------ Codex CLI

const CODEX_VERSION: &str = "0.71.0";

fn codex_tool(name: &str) -> &'static str {
    match name {
        "Edit" | "Write" => "apply_patch",
        "Task" => "spawn_agent",
        _ => "shell",
    }
}

fn codex_conv(sess: &Session, agent: Option<&str>) -> String {
    agent.map_or_else(
        || sess.conversation_id.clone(),
        |k| crate::rng::Rng::new(crate::rng::fnv1a(&format!("{}{k}", sess.conversation_id))).uuid(),
    )
}

#[allow(
    clippy::too_many_lines,
    reason = "logs, traces, metrics and rollout of one tool"
)]
fn codex(sessions: &[Session], opts: &Opts) -> Rendered {
    let res = resource("codex_cli_rs", CODEX_VERSION, "rust", &[("env", "dev")]);
    let sc = scope("codex_otel", CODEX_VERSION);
    let mut bundle = Bundle::default();
    let mut log_turns = Vec::new();
    let mut span_turns: Vec<TurnSpans> = Vec::new();
    let mut tool_calls = 0u64;
    let mut api_calls = 0u64;
    let mut tok_points: BTreeMap<(String, &'static str), u64> = BTreeMap::new();
    let mut cost_points = Vec::new();
    let (mstart, mend) = session_bounds(sessions);
    for sess in sessions {
        let model = sess
            .turns
            .first()
            .map_or_else(String::new, |t| t.root.model.clone());
        let common = |a: &mut Attrs, ts: u64, name: &str, conv: &str| {
            a.str("event.name", name)
                .str("event.timestamp", iso_ms(ts))
                .str("conversation.id", conv)
                .str("app.version", CODEX_VERSION)
                .str("auth_mode", "ApiKey")
                .str("originator", "codex_cli_rs")
                .str("user.account_id", &sess.user_id)
                .str("terminal.type", "xterm-256color")
                .str("model", &model)
                .str("slug", &model);
        };
        let mk = |ts: u64, name: &str, conv: &str, f: &dyn Fn(&mut Attrs)| {
            let mut a = Attrs::new();
            common(&mut a, ts, name, conv);
            f(&mut a);
            named_event(
                LogB::new(ts).severity(severity::INFO, "INFO"),
                name,
                a.done(),
                &Opts {
                    event_name_attr: true,
                    ..*opts
                },
            )
            .build()
        };
        let mut rollout: Vec<J> = vec![
            json!({"timestamp": iso_ms(sess.start_ns), "type": "session_meta", "payload": {"id": sess.conversation_id, "session_id": sess.conversation_id, "timestamp": iso_ms(sess.start_ns), "cwd": sess.cwd, "originator": "codex_cli_rs", "cli_version": CODEX_VERSION, "source": "cli", "model_provider": "openai"}}),
        ];
        let mut total = Usage::default();
        let mut first = true;
        for (ti, turn) in sess.turns.iter().enumerate() {
            let mut logs = Vec::new();
            let mut spans: TurnSpans = Vec::new();
            let conv = sess.conversation_id.as_str();
            let turn_id = format!("{}", ti + 1);
            if first {
                logs.push(mk(sess.start_ns, "codex.conversation_starts", conv, &|a| {
                    a.str("provider_name", "openai")
                        .str("reasoning_effort", "medium")
                        .str("reasoning_summary", "auto")
                        .int("context_window", 272_000)
                        .str("approval_policy", "on-request")
                        .str("sandbox_policy", "workspace-write")
                        .int("mcp_server_count", 0);
                }));
                first = false;
            }
            let prompt = turn.user_message.joined_text();
            logs.push(mk(turn.root.start_ns, "codex.user_prompt", conv, &|a| {
                a.int("prompt_length", prompt.chars().count() as u64).str(
                    "prompt",
                    if opts.content {
                        prompt.clone()
                    } else {
                        "[REDACTED]".to_owned()
                    },
                );
            }));
            rollout.push(json!({"timestamp": iso_ms(turn.root.start_ns), "type": "turn_context", "payload": {"cwd": sess.cwd, "approval_policy": "on-request", "sandbox_policy": {"mode": "workspace-write"}, "model": model, "effort": "medium", "summary": "auto"}}));
            rollout.push(json!({"timestamp": iso_ms(turn.root.start_ns), "type": "response_item", "payload": {"type": "message", "role": "user", "content": [{"type": "input_text", "text": prompt}]}}));
            let tspan = turn.root.ids.span_id.clone();
            let mut ta = Attrs::new();
            ta.str("conversation.id", conv)
                .str("turn.id", &turn_id)
                .str("model", &model);
            spans.push((
                0,
                SpanB::new(
                    &turn.root.ids.trace_id,
                    &tspan,
                    &[],
                    "session_task.turn",
                    span_kind::INTERNAL,
                )
                .time(turn.root.start_ns, turn.root.end_ns)
                .attrs(ta.done())
                .build(),
            ));
            let mut seq = 0u64;
            for ev in events(turn) {
                match ev {
                    Ev::Llm { c, agent, .. } => {
                        let cv = codex_conv(sess, agent);
                        api_calls += 1;
                        let status = c.error.as_ref().and_then(|e| e.http_status).unwrap_or(200);
                        logs.push(mk(
                            c.start_ns + c.ttft_ns.unwrap_or(0) / 2,
                            "codex.api_request",
                            &cv,
                            &|a| {
                                a.int("duration_ms", ms(c.start_ns, c.end_ns))
                                    .int("http.response.status_code", u64::from(status))
                                    .int("attempt", u64::from(c.attempt))
                                    .str("endpoint", "/v1/responses");
                                if let Some(e) = &c.error {
                                    a.str("error.message", &e.message);
                                }
                            },
                        ));
                        let mut sa = Attrs::new();
                        sa.str("conversation.id", &cv)
                            .str("model", &c.request_model)
                            .int("http.response.status_code", u64::from(status));
                        let sb = SpanB::new(
                            &c.ids.trace_id,
                            &c.ids.span_id,
                            &tspan,
                            "model_client.stream_responses",
                            span_kind::CLIENT,
                        )
                        .time(c.start_ns, c.end_ns)
                        .attrs(sa.done());
                        spans.push((
                            0,
                            match &c.error {
                                Some(e) => sb.error(c.end_ns, &e.kind, &e.message).build(),
                                None => sb.build(),
                            },
                        ));
                        let Some(u) = c.usage else { continue };
                        total.add(&u);
                        for (ty, v) in [
                            ("input", u.input),
                            ("cached_input", u.cache_read),
                            ("output", u.output),
                            ("reasoning_output", u.reasoning),
                        ] {
                            *tok_points.entry((cv.clone(), ty)).or_default() += v;
                        }
                        logs.push(mk(c.end_ns, "codex.sse_event", &cv, &|a| {
                            a.str("event.kind", "response.completed")
                                .int("duration_ms", ms(c.start_ns, c.end_ns))
                                .int("input_token_count", u.input)
                                .int("output_token_count", u.output)
                                .int("cached_token_count", u.cache_read)
                                .int("cache_write_token_count", u.cache_write)
                                .int("reasoning_token_count", u.reasoning)
                                .int("tool_token_count", 0)
                                .int("ttft_ms", c.ttft_ns.unwrap_or(0) / NS_PER_MS)
                                .str("service_tier", "default")
                                .str("model_reasoning_effort", "medium");
                        }));
                        if agent.is_none() {
                            if let Some(o) = &c.output {
                                for p in &o.parts {
                                    match p {
                                        Part::Reasoning(t) => rollout.push(json!({"timestamp": iso_ms(c.end_ns), "type": "response_item", "payload": {"type": "reasoning", "summary": [{"type": "summary_text", "text": t}], "encrypted_content": null}})),
                                        Part::Text(t) => rollout.push(json!({"timestamp": iso_ms(c.end_ns), "type": "response_item", "payload": {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": t}]}})),
                                        Part::ToolCall { id, name, arguments } => rollout.push(json!({"timestamp": iso_ms(c.end_ns), "type": "response_item", "payload": {"type": "function_call", "name": codex_tool(name), "arguments": arguments.to_string(), "call_id": id}})),
                                        _ => {}
                                    }
                                }
                            }
                            let last = json!({"input_tokens": u.input, "cached_input_tokens": u.cache_read, "cache_write_input_tokens": u.cache_write, "output_tokens": u.output, "reasoning_output_tokens": u.reasoning, "total_tokens": u.total()});
                            rollout.push(json!({"timestamp": iso_ms(c.end_ns), "type": "event_msg", "payload": {"type": "token_count", "info": {"total_token_usage": {"input_tokens": total.input, "cached_input_tokens": total.cache_read, "cache_write_input_tokens": total.cache_write, "output_tokens": total.output, "reasoning_output_tokens": total.reasoning, "total_tokens": total.total()}, "last_token_usage": last, "model_context_window": 272_000}}}));
                        }
                    }
                    Ev::Tool { t, agent, .. } => {
                        let cv = codex_conv(sess, agent);
                        tool_calls += 1;
                        seq += 1;
                        let tn = codex_tool(&t.name);
                        logs.push(mk(t.start_ns, "codex.tool_decision", &cv, &|a| {
                            a.str("tool_name", tn)
                                .str("tool_namespace", "")
                                .str("call_id", &t.call_id)
                                .str("decision", "approved")
                                .str("source", "config");
                        }));
                        let out = result_text(&t.result);
                        let preview: String = out.chars().take(2048).collect();
                        logs.push(mk(t.end_ns, "codex.tool_result", &cv, &|a| {
                            a.int("tool_result_seq", seq)
                                .str("tool_name", tn)
                                .str("tool_namespace", "")
                                .str("call_id", &t.call_id)
                                .int("duration_ms", ms(t.start_ns, t.end_ns))
                                .str("success", if t.error.is_some() { "false" } else { "true" })
                                .str(
                                    "output_truncated",
                                    if out.len() > preview.len() {
                                        "true"
                                    } else {
                                        "false"
                                    },
                                )
                                .str("arguments", t.arguments.to_string())
                                .str("output", &preview);
                        }));
                        let mut sa = Attrs::new();
                        sa.str("tool_name", tn)
                            .str("call_id", &t.call_id)
                            .str("conversation.id", &cv);
                        spans.push((
                            0,
                            SpanB::new(
                                &t.ids.trace_id,
                                &t.ids.span_id,
                                &tspan,
                                "handle_tool_call",
                                span_kind::INTERNAL,
                            )
                            .time(t.start_ns, t.end_ns)
                            .attrs(sa.done())
                            .build(),
                        ));
                        if agent.is_none() {
                            rollout.push(json!({"timestamp": iso_ms(t.end_ns), "type": "response_item", "payload": {"type": "function_call_output", "call_id": t.call_id, "output": match &t.error { Some(e) => e.message.clone(), None => out }}}));
                        }
                    }
                    Ev::SubStart { run, parent, .. } => {
                        let child = codex_conv(sess, run.agent_key.as_deref());
                        let root_conv = codex_conv(sess, parent);
                        logs.push(mk(
                            run.start_ns,
                            "codex.conversation_starts",
                            &child,
                            &|a| {
                                a.str("provider_name", "openai")
                                    .str("root_thread_id", &root_conv)
                                    .str("child_thread_id", &child)
                                    .str("agent.role", "explorer");
                            },
                        ));
                    }
                    Ev::SubDone { run, parent, .. } => {
                        let child = codex_conv(sess, run.agent_key.as_deref());
                        let parent_conv = codex_conv(sess, parent);
                        let resp = final_answer(run);
                        logs.push(mk(run.end_ns, "codex.agent_response", &child, &|a| {
                            a.str("agent.type", "explorer")
                                .str("turn.id", "1")
                                .str("parent.conversation.id", &parent_conv)
                                .str("parent.turn.id", &turn_id)
                                .str("root.turn.id", &turn_id)
                                .int("response_length", resp.chars().count() as u64)
                                .str("response_truncated", "false");
                            if opts.content {
                                a.str("response", &resp);
                            }
                        }));
                    }
                }
            }
            let usd = turn_cost(turn);
            logs.push(mk(turn.root.end_ns, "codex.turn_cost", conv, &|a| {
                a.str("turn.id", &turn_id)
                    .dbl("usage.estimated_usd", crate::expected::round8(usd))
                    .str("turn.interrupted", "false")
                    .str("speed", "default")
                    .str("reasoning_effort", "medium");
            }));
            let mut ca = Attrs::new();
            ca.str("turn.id", &turn_id)
                .str("conversation.id", conv)
                .str("turn.interrupted", "false")
                .str("model", &model);
            cost_points.push(point_int(
                ca.done(),
                turn.root.start_ns,
                turn.root.end_ns,
                micros(usd),
            ));
            rollout.push(json!({"timestamp": iso_ms(turn.root.end_ns), "type": "event_msg", "payload": {"type": "task_complete", "last_agent_message": final_answer(&turn.root)}}));
            log_turns.push(logs);
            span_turns.push(spans);
        }
        let stamp = crate::time::file_stamp(sess.start_ns);
        bundle.push(
            format!("rollout-{stamp}-{}", sess.conversation_id),
            Payload::JsonLines(rollout),
        );
    }
    emit_logs(&mut bundle, opts, "logs", &res, &sc, log_turns);
    emit_traces(
        &mut bundle,
        opts,
        "traces",
        &res,
        std::slice::from_ref(&sc),
        span_turns,
    );
    let tok: Vec<_> = tok_points
        .into_iter()
        .map(|((conv, ty), v)| {
            let mut a = Attrs::new();
            a.str("conversation.id", conv)
                .str("token_type", ty)
                .str("originator", "codex_cli_rs");
            point_int(a.done(), mstart, mend, v)
        })
        .collect();
    let metrics = vec![
        sum_metric(
            "codex.api_request",
            "",
            "",
            temporality::CUMULATIVE,
            vec![point_int(Vec::new(), mstart, mend, api_calls)],
        ),
        sum_metric(
            "codex.tool.call",
            "",
            "",
            temporality::CUMULATIVE,
            vec![point_int(Vec::new(), mstart, mend, tool_calls)],
        ),
        sum_metric(
            "codex.turn.token_usage",
            "",
            "",
            temporality::CUMULATIVE,
            tok,
        ),
        sum_metric(
            "codex.turn.cost_microusd",
            "",
            "",
            temporality::CUMULATIVE,
            cost_points,
        ),
    ];
    bundle.push(
        "metrics",
        Payload::Metrics(metrics_request(res, sc, metrics)),
    );
    Rendered {
        bundle,
        caps: Caps {
            content: false,
            cost: true,
            ..Caps::FULL
        },
        notes: vec![
            "Codex CLI [otel] logs (event.name attribute), trace_exporter spans, metrics and the rollout JSONL file of the same session.",
            "sse_event response.completed input_token_count INCLUDES cached_token_count (OpenAI style). Cost from codex.turn_cost usage.estimated_usd per turn (illustrative prices).",
            "Sub-agent threads get their own conversation.id; link them by parent.conversation.id / root_thread_id. Expected totals cover the parent and its child threads under the parent id.",
            "Span names, metric value shapes and the event_msg tag token_count are UNVERIFIED. tool_result arguments and output preview are not gated by log_user_prompt.",
        ],
    }
}

// ------------------------------------------------------------------ Gemini CLI

#[allow(
    clippy::too_many_lines,
    reason = "logs, traces and metrics of one tool"
)]
fn gemini_cli(sessions: &[Session], opts: &Opts) -> Rendered {
    let res = node_res("gemini-cli", "0.21.0");
    let sc = scope("gemini-cli", "0.21.0");
    let mut bundle = Bundle::default();
    let mut log_turns = Vec::new();
    let mut span_turns: Vec<TurnSpans> = Vec::new();
    let install = "0b6a2d1e-6c1f-4d8e-9f3a-5e2b7c4d1a90";
    for sess in sessions {
        let common = |a: &mut Attrs, ts: u64, name: &str| {
            a.str("session.id", &sess.conversation_id)
                .str("installation.id", install)
                .str("active_approval_mode", "default")
                .str("user.email", format!("{}@example.com", sess.user_id))
                .bool("interactive", true)
                .str("event.name", name)
                .str("event.timestamp", iso_ms(ts));
        };
        let mk = |ts: u64, name: &str, body: String, f: &dyn Fn(&mut Attrs)| {
            let mut a = Attrs::new();
            common(&mut a, ts, name);
            f(&mut a);
            LogB::new(ts).body(s(body)).attrs(a.done()).build()
        };
        for turn in &sess.turns {
            let mut logs = Vec::new();
            let mut spans: TurnSpans = Vec::new();
            let pid = format!("{}########{}", sess.conversation_id, &turn.prompt_id[..8]);
            let prompt = turn.user_message.joined_text();
            logs.push(mk(
                turn.root.start_ns,
                "gemini_cli.user_prompt",
                "User prompt.".into(),
                &|a| {
                    a.int("prompt_length", prompt.chars().count() as u64)
                        .str("prompt_id", &pid)
                        .str("auth_type", "gemini-api-key");
                    if opts.content {
                        a.str("prompt", &prompt);
                    }
                },
            ));
            let root = &turn.root;
            let mut ra = Attrs::new();
            ra.str("gen_ai.operation.name", "user_prompt")
                .str("gen_ai.agent.name", "gemini-cli")
                .str("gen_ai.conversation.id", &sess.conversation_id)
                .str("prompt_id", &pid);
            if opts.content {
                ra.json(
                    "gen_ai.input.messages",
                    &otel_msgs_json(std::slice::from_ref(&turn.user_message)),
                );
            }
            spans.push((
                0,
                SpanB::new(
                    &root.ids.trace_id,
                    &root.ids.span_id,
                    &[],
                    "user_prompt",
                    span_kind::INTERNAL,
                )
                .time(root.start_ns, root.end_ns)
                .attrs(ra.done())
                .build(),
            ));
            let mut agent_span: BTreeMap<&str, Vec<u8>> = BTreeMap::new();
            for ev in events(turn) {
                match ev {
                    Ev::Llm { c, agent, .. } => {
                        let parent = agent
                            .and_then(|k| agent_span.get(k).cloned())
                            .unwrap_or_else(|| root.ids.span_id.clone());
                        logs.push(mk(
                            c.start_ns,
                            "gemini_cli.api_request",
                            format!("API request to {}.", c.request_model),
                            &|a| {
                                a.str("model", &c.request_model)
                                    .str("prompt_id", &pid)
                                    .str("role", "user");
                                if opts.content {
                                    a.str(
                                        "request_text",
                                        super::otel_msgs_with_system_json(c).to_string(),
                                    );
                                }
                            },
                        ));
                        let mut sa = Attrs::new();
                        sa.str("gen_ai.operation.name", "llm_call")
                            .str("gen_ai.agent.name", "gemini-cli")
                            .str("gen_ai.request.model", &c.request_model)
                            .str("gen_ai.conversation.id", &sess.conversation_id);
                        if let Some(e) = &c.error {
                            logs.push(mk(
                                c.end_ns,
                                "gemini_cli.api_error",
                                format!("API error for {}. Error: {}.", c.request_model, e.message),
                                &|a| {
                                    a.str("error.message", &e.message)
                                        .str("model_name", &c.request_model)
                                        .int("duration", ms(c.start_ns, c.end_ns))
                                        .str("prompt_id", &pid)
                                        .str("error_type", &e.kind)
                                        .int(
                                            "status_code",
                                            u64::from(e.http_status.unwrap_or(500)),
                                        );
                                },
                            ));
                            spans.push((
                                0,
                                SpanB::new(
                                    &c.ids.trace_id,
                                    &c.ids.span_id,
                                    &parent,
                                    "llm_call",
                                    span_kind::CLIENT,
                                )
                                .time(c.start_ns, c.end_ns)
                                .attrs(sa.done())
                                .error(c.end_ns, &e.kind, &e.message)
                                .build(),
                            ));
                            continue;
                        }
                        let u = c.usage.unwrap_or_default();
                        let fin = c.finish.native(c.provider);
                        logs.push(mk(
                            c.end_ns,
                            "gemini_cli.api_response",
                            format!(
                                "API response from {}. Status: 200. Duration: {}ms.",
                                c.request_model,
                                ms(c.start_ns, c.end_ns)
                            ),
                            &|a| {
                                a.str("model", &c.request_model)
                                    .int("status_code", 200)
                                    .int("duration_ms", ms(c.start_ns, c.end_ns))
                                    .int("input_token_count", u.input)
                                    .int("output_token_count", u.output - u.reasoning)
                                    .int("cached_content_token_count", u.cache_read)
                                    .int("thoughts_token_count", u.reasoning)
                                    .int("tool_token_count", 0)
                                    .int("total_token_count", u.total())
                                    .str("prompt_id", &pid)
                                    .str("auth_type", "gemini-api-key")
                                    .strs("finish_reasons", &[fin]);
                                if opts.content {
                                    a.str("response_text", last_text(c));
                                }
                            },
                        ));
                        logs.push(mk(
                            c.end_ns,
                            "gen_ai.client.inference.operation.details",
                            "GenAI operation details from {}.".replace("{}", &c.request_model),
                            &|a| {
                                a.str("gen_ai.request.model", &c.request_model)
                                    .str("gen_ai.provider.name", "gcp.gen_ai")
                                    .str("gen_ai.operation.name", "generate_content")
                                    .strs("gen_ai.response.finish_reasons", &[fin])
                                    .int("gen_ai.usage.input_tokens", u.input)
                                    .int("gen_ai.usage.output_tokens", u.output)
                                    .str("server.address", "generativelanguage.googleapis.com")
                                    .int("server.port", 443);
                                if opts.content {
                                    a.json("gen_ai.input.messages", &otel_msgs_json(&c.input));
                                    if let Some(o) = &c.output {
                                        a.json(
                                            "gen_ai.output.messages",
                                            &J::Array(vec![otel_msg_json(
                                                o,
                                                Some(c.finish.otel()),
                                            )]),
                                        );
                                    }
                                    if let Some(sys) = &c.system {
                                        a.json(
                                            "gen_ai.system_instructions",
                                            &otel_system_json(sys),
                                        );
                                    }
                                }
                            },
                        ));
                        sa.int("gen_ai.usage.input_tokens", u.input)
                            .int("gen_ai.usage.output_tokens", u.output);
                        if opts.content {
                            sa.json("gen_ai.input.messages", &otel_msgs_json(&c.input));
                            if let Some(o) = &c.output {
                                sa.json(
                                    "gen_ai.output.messages",
                                    &J::Array(vec![otel_msg_json(o, Some(c.finish.otel()))]),
                                );
                            }
                        }
                        spans.push((
                            0,
                            SpanB::new(
                                &c.ids.trace_id,
                                &c.ids.span_id,
                                &parent,
                                "llm_call",
                                span_kind::CLIENT,
                            )
                            .time(c.start_ns, c.end_ns)
                            .attrs(sa.done())
                            .build(),
                        ));
                    }
                    Ev::Tool { t, agent, .. } => {
                        let parent = agent
                            .and_then(|k| agent_span.get(k).cloned())
                            .unwrap_or_else(|| root.ids.span_id.clone());
                        let tn = gemini_tool(&t.name);
                        let ok = t.error.is_none();
                        logs.push(mk(t.end_ns, "gemini_cli.tool_call", format!("Tool call: {tn}. Decision: auto_accept. Success: {ok}. Duration: {}ms.", ms(t.start_ns, t.end_ns)), &|a| {
                            a.str("function_name", tn)
                                .str("function_args", t.arguments.to_string())
                                .int("duration_ms", ms(t.start_ns, t.end_ns))
                                .bool("success", ok)
                                .str("decision", "auto_accept")
                                .str("prompt_id", &pid)
                                .str("tool_type", "native")
                                .int("content_length", result_text(&t.result).len() as u64);
                            if let Some(e) = &t.error {
                                a.str("error", &e.message).str("error_type", &e.kind);
                            }
                        }));
                        let mut sa = Attrs::new();
                        sa.str("gen_ai.operation.name", "tool_call")
                            .str("gen_ai.agent.name", "gemini-cli")
                            .str("gen_ai.tool.name", tn)
                            .str("gen_ai.tool.call_id", &t.call_id)
                            .str("gen_ai.conversation.id", &sess.conversation_id);
                        let sb = SpanB::new(
                            &t.ids.trace_id,
                            &t.ids.span_id,
                            &parent,
                            "tool_call",
                            span_kind::INTERNAL,
                        )
                        .time(t.start_ns, t.end_ns)
                        .attrs(sa.done());
                        spans.push((
                            0,
                            match &t.error {
                                Some(e) => sb.error(t.end_ns, &e.kind, &e.message).build(),
                                None => sb.build(),
                            },
                        ));
                    }
                    Ev::SubStart { run, tool, .. } => {
                        let k = run.agent_key.as_deref().unwrap_or_default();
                        agent_span.insert(k, run.ids.span_id.clone());
                        logs.push(mk(
                            run.start_ns,
                            "gemini_cli.agent.start",
                            format!("Agent {} started.", run.name),
                            &|a| {
                                a.str("agent_id", k)
                                    .str("agent_name", "codebase_investigator")
                                    .str("prompt_id", &pid);
                            },
                        ));
                        let mut sa = Attrs::new();
                        sa.str("gen_ai.operation.name", "agent_call")
                            .str("gen_ai.agent.name", "codebase_investigator")
                            .str("gen_ai.conversation.id", &sess.conversation_id);
                        spans.push((
                            0,
                            SpanB::new(
                                &run.ids.trace_id,
                                &run.ids.span_id,
                                &tool.ids.span_id,
                                "agent_call",
                                span_kind::INTERNAL,
                            )
                            .time(run.start_ns, run.end_ns)
                            .attrs(sa.done())
                            .build(),
                        ));
                    }
                    Ev::SubDone { run, .. } => {
                        let k = run.agent_key.as_deref().unwrap_or_default();
                        logs.push(mk(
                            run.end_ns,
                            "gemini_cli.agent.finish",
                            format!("Agent {} finished.", run.name),
                            &|a| {
                                a.str("agent_id", k)
                                    .str("agent_name", "codebase_investigator")
                                    .int("duration_ms", ms(run.start_ns, run.end_ns))
                                    .int("turn_count", run.llm_calls_direct().len() as u64)
                                    .str("terminate_reason", "GOAL")
                                    .str("prompt_id", &pid);
                            },
                        ));
                    }
                }
            }
            log_turns.push(logs);
            span_turns.push(spans);
        }
    }
    emit_logs(&mut bundle, opts, "logs", &res, &sc, log_turns);
    emit_traces(
        &mut bundle,
        opts,
        "traces",
        &res,
        std::slice::from_ref(&sc),
        span_turns,
    );
    let mut metrics = genai_metrics(sessions, MetricGen::V010);
    metrics.extend(gemini_metrics(sessions));
    bundle.push(
        "metrics",
        Payload::Metrics(metrics_request(res, sc, metrics)),
    );
    Rendered {
        bundle,
        caps: Caps {
            cache_write: false,
            ..Caps::FULL
        },
        notes: vec![
            "Gemini CLI telemetry (default gRPC transport; payloads are the same messages). logPrompts defaults to true once telemetry is on.",
            "api_response input_token_count INCLUDES cached_content_token_count; output_token_count EXCLUDES thoughts_token_count (output = output + thoughts). No cost and no cache write.",
            "gen_ai.client.inference.operation.details log repeats the call in semconv form: count each call once (by prompt_id and time). Span names are UNVERIFIED.",
        ],
    }
}

fn node_res(name: &str, version: &str) -> Vec<KeyValue> {
    resource(name, version, "nodejs", &[])
}

fn gemini_tool(name: &str) -> &'static str {
    match name {
        "Read" => "read_file",
        "Edit" => "replace",
        "Write" => "write_file",
        "Bash" => "run_shell_command",
        "Grep" => "search_file_content",
        "Glob" => "glob",
        _ => "codebase_investigator",
    }
}

#[allow(clippy::cast_precision_loss, reason = "latencies")]
fn gemini_metrics(sessions: &[Session]) -> Vec<Metric> {
    let (start, end) = session_bounds(sessions);
    let calls: Vec<&LlmCall> = sessions.iter().flat_map(Session::llm_calls).collect();
    let tools: Vec<&ToolExec> = sessions.iter().flat_map(Session::tools).collect();
    let mut by: BTreeMap<(String, &str), u64> = BTreeMap::new();
    for c in &calls {
        if let Some(u) = c.usage {
            for (ty, v) in [
                ("input", u.input),
                ("output", u.output - u.reasoning),
                ("thought", u.reasoning),
                ("cache", u.cache_read),
            ] {
                *by.entry((c.request_model.clone(), ty)).or_default() += v;
            }
        }
    }
    let tok = by
        .into_iter()
        .map(|((m, ty), v)| {
            let mut a = Attrs::new();
            a.str("model", m).str("type", ty);
            point_int(a.done(), start, end, v)
        })
        .collect();
    let lat: Vec<f64> = tools
        .iter()
        .map(|t| ms(t.start_ns, t.end_ns) as f64)
        .collect();
    vec![
        sum_metric(
            "gemini_cli.session.count",
            "",
            "",
            temporality::CUMULATIVE,
            vec![point_int(Vec::new(), start, end, sessions.len() as u64)],
        ),
        sum_metric(
            "gemini_cli.api.request.count",
            "",
            "",
            temporality::CUMULATIVE,
            vec![point_int(Vec::new(), start, end, calls.len() as u64)],
        ),
        sum_metric(
            "gemini_cli.tool.call.count",
            "",
            "",
            temporality::CUMULATIVE,
            vec![point_int(Vec::new(), start, end, tools.len() as u64)],
        ),
        histogram_metric(
            "gemini_cli.tool.call.latency",
            "ms",
            "",
            temporality::CUMULATIVE,
            vec![histogram_point(
                Vec::new(),
                start,
                end,
                &[10.0, 100.0, 1000.0, 10_000.0],
                &lat,
            )],
        ),
        sum_metric(
            "gemini_cli.token.usage",
            "",
            "",
            temporality::CUMULATIVE,
            tok,
        ),
    ]
}

// ------------------------------------------------------------------ Cursor

fn cursor_tool(name: &str) -> &'static str {
    match name {
        "Read" => "Read",
        "Edit" | "Write" => "Write",
        "Bash" => "Shell",
        "Grep" => "Grep",
        "Glob" => "Glob",
        _ => "Task",
    }
}

#[allow(clippy::too_many_lines, reason = "all hook events of one session")]
fn cursor_hooks(sessions: &[Session]) -> Rendered {
    let mut bundle = Bundle::default();
    let mut n = 0usize;
    for sess in sessions {
        let model = sess
            .turns
            .first()
            .map_or_else(String::new, |t| t.root.model.clone());
        let mut push = |b: &mut Bundle, ev: &str, generation: &str, extra: J| {
            n += 1;
            let mut o = json!({
                "conversation_id": sess.conversation_id,
                "generation_id": generation,
                "model": format!("{model}-thinking"),
                "model_id": model,
                "hook_event_name": ev,
                "cursor_version": "3.1.0",
                "workspace_roots": [sess.cwd],
                "user_email": format!("{}@example.com", sess.user_id),
                "transcript_path": format!("/home/dev/.cursor/projects/work-app/agent-transcripts/{}.txt", sess.conversation_id),
            });
            if let (J::Object(m), J::Object(x)) = (&mut o, extra) {
                m.extend(x);
            }
            b.push(format!("hooks/{n:03}-{ev}"), Payload::Json(o));
        };
        push(&mut bundle, "sessionStart", "", json!({}));
        for turn in &sess.turns {
            let generation = crate::rng::Rng::new(crate::rng::fnv1a(&turn.prompt_id)).uuid();
            push(
                &mut bundle,
                "beforeSubmitPrompt",
                &generation,
                json!({"prompt": turn.user_message.joined_text(), "attachments": []}),
            );
            for ev in events(turn) {
                match ev {
                    Ev::Tool { t, .. } => {
                        let tn = cursor_tool(&t.name);
                        let dur = ms(t.start_ns, t.end_ns);
                        if t.name == "Bash" {
                            let cmd = t.arguments.get("command").cloned().unwrap_or(J::Null);
                            push(
                                &mut bundle,
                                "beforeShellExecution",
                                &generation,
                                json!({"command": cmd, "cwd": sess.cwd}),
                            );
                            push(
                                &mut bundle,
                                "afterShellExecution",
                                &generation,
                                json!({"command": cmd, "output": result_text(&t.result), "duration": dur}),
                            );
                        } else {
                            push(
                                &mut bundle,
                                "preToolUse",
                                &generation,
                                json!({"tool_name": tn, "tool_input": t.arguments, "tool_use_id": t.call_id, "cwd": sess.cwd}),
                            );
                        }
                        match &t.error {
                            Some(e) => push(
                                &mut bundle,
                                "postToolUseFailure",
                                &generation,
                                json!({"tool_name": tn, "tool_input": t.arguments, "tool_use_id": t.call_id, "error_message": e.message, "failure_type": "error", "duration": dur, "cwd": sess.cwd}),
                            ),
                            None => push(
                                &mut bundle,
                                "postToolUse",
                                &generation,
                                json!({"tool_name": tn, "tool_input": t.arguments, "tool_output": json!({"output": result_text(&t.result)}).to_string(), "tool_use_id": t.call_id, "duration": dur, "cwd": sess.cwd}),
                            ),
                        }
                        if matches!(t.name.as_str(), "Edit" | "Write") && t.error.is_none() {
                            let path = t.arguments.get("file_path").cloned().unwrap_or(J::Null);
                            let new = t
                                .arguments
                                .get("new_string")
                                .or_else(|| t.arguments.get("content"))
                                .cloned()
                                .unwrap_or(J::Null);
                            let old = t
                                .arguments
                                .get("old_string")
                                .cloned()
                                .unwrap_or(J::String(String::new()));
                            push(
                                &mut bundle,
                                "afterFileEdit",
                                &generation,
                                json!({"file_path": path, "edits": [{"old_string": old, "new_string": new}]}),
                            );
                        }
                    }
                    Ev::SubStart { run, tool, .. } => {
                        push(
                            &mut bundle,
                            "subagentStart",
                            &generation,
                            json!({"subagent_id": run.agent_key, "subagent_type": "explore", "parent_conversation_id": sess.conversation_id, "tool_call_id": tool.call_id, "subagent_model": run.model}),
                        );
                    }
                    Ev::SubDone { run, .. } => {
                        let msgs = run
                            .llm_calls_direct()
                            .last()
                            .map_or(0, |c| c.input.len() + 1);
                        push(
                            &mut bundle,
                            "subagentStop",
                            &generation,
                            json!({"subagent_id": run.agent_key, "subagent_type": "explore", "status": "completed", "duration_ms": ms(run.start_ns, run.end_ns), "message_count": msgs, "tool_call_count": run.tools().len(), "agent_transcript_path": format!("/home/dev/.cursor/projects/work-app/agent-transcripts/{}.txt", run.agent_key.clone().unwrap_or_default())}),
                        );
                    }
                    Ev::Llm { .. } => {}
                }
            }
            push(
                &mut bundle,
                "afterAgentResponse",
                &generation,
                json!({"text": final_answer(&turn.root)}),
            );
            push(
                &mut bundle,
                "stop",
                &generation,
                json!({"status": "completed", "loop_count": 0}),
            );
        }
        push(
            &mut bundle,
            "sessionEnd",
            "",
            json!({"reason": "user_closed"}),
        );
    }
    Rendered {
        bundle,
        caps: Caps {
            tokens: false,
            cache_read: false,
            cache_write: false,
            reasoning: false,
            failed_calls: false,
            ..Caps::FULL
        },
        notes: vec![
            "Cursor hooks (hooks.json, stdin JSON per event). No tokens, no cost and no per-call model requests: llm_calls in expected.json are not observable here (one generation_id per prompt).",
            "Shell commands use beforeShellExecution / afterShellExecution, other tools preToolUse; every tool ends with postToolUse or postToolUseFailure. Event payload keys beyond the documented common keys are illustrative.",
        ],
    }
}

#[allow(clippy::too_many_lines, reason = "logs and metrics of one push")]
fn cursor_enterprise(sessions: &[Session], opts: &Opts) -> Rendered {
    let mut bundle = Bundle::default();
    let sc = scope("cursor.telemetry", "0.1.0");
    let mut res = resource(
        "cursor",
        "3.1.0",
        "nodejs",
        &[
            ("cursor.team.id", "team_4821"),
            ("cursor.surface", "ide"),
            ("cursor.entrypoint", "agent"),
            ("cursor.project.id", "prj_7f3a"),
        ],
    );
    if let Some(sess) = sessions.first() {
        res.push(kv("cursor.user.id", s(sess.user_id.as_str())));
        res.push(kv(
            "cursor.user.email",
            s(format!("{}@example.com", sess.user_id)),
        ));
    }
    let mut log_turns = Vec::new();
    let mut metric_reqs = Vec::new();
    for sess in sessions {
        for (ti, turn) in sess.turns.iter().enumerate() {
            let mut logs = Vec::new();
            let mut by: BTreeMap<(String, &str), u64> = BTreeMap::new();
            let mut cost: BTreeMap<String, f64> = BTreeMap::new();
            let mut tools: BTreeMap<(&str, &str), u64> = BTreeMap::new();
            for ev in events(turn) {
                match ev {
                    Ev::Llm { c, agent, .. } => {
                        let Some(u) = c.usage else { continue };
                        let conv = agent.map_or_else(
                            || sess.conversation_id.clone(),
                            |k| crate::rng::Rng::new(crate::rng::fnv1a(k)).uuid(),
                        );
                        let eid =
                            crate::rng::Rng::new(crate::rng::fnv1a(&hex(&c.ids.span_id))).uuid();
                        let mut a = Attrs::new();
                        a.str("cursor.event.id", &eid)
                            .str("cursor.source_event.id", &c.response_id)
                            .str("cursor.request.id", &c.request_id)
                            .str("cursor.conversation.id", &conv)
                            .str("cursor.usage_event.id", format!("ue_{}", &eid[..8]))
                            .str("cursor.project.name", "app")
                            .str("cursor.model.name", &c.request_model)
                            .int("cursor.api.request.input_tokens", u.uncached_input())
                            .int("cursor.api.request.output_tokens", u.output)
                            .int("cursor.api.request.cache_read_tokens", u.cache_read)
                            .int("cursor.api.request.cache_creation_tokens", u.cache_write);
                        if let Some(k) = agent {
                            a.str("cursor.subagent.id", k);
                        }
                        logs.push(
                            named_event(
                                LogB::new(c.end_ns).body(s("api_request")),
                                "cursor.api.request",
                                a.done(),
                                opts,
                            )
                            .build(),
                        );
                        for (ty, v) in [
                            ("input", u.uncached_input()),
                            ("output", u.output),
                            ("cache_read", u.cache_read),
                            ("cache_creation", u.cache_write),
                        ] {
                            *by.entry((c.request_model.clone(), ty)).or_default() += v;
                        }
                        *cost.entry(c.request_model.clone()).or_default() += c.cost_usd;
                    }
                    Ev::Tool { t, .. } => {
                        *tools
                            .entry((
                                cursor_tool(&t.name),
                                if t.error.is_some() {
                                    "error"
                                } else {
                                    "success"
                                },
                            ))
                            .or_default() += 1;
                    }
                    _ => {}
                }
            }
            log_turns.push(logs);
            let start = if ti == 0 {
                sess.start_ns
            } else {
                sess.turns[ti - 1].root.end_ns
            };
            let end = turn.root.end_ns;
            let tok = by
                .into_iter()
                .filter(|(_, v)| *v > 0)
                .map(|((m, ty), v)| {
                    let mut a = Attrs::new();
                    a.str("cursor.token.type", ty).str("cursor.model.name", m);
                    point_int(a.done(), start, end, v)
                })
                .collect();
            let tc = tools
                .into_iter()
                .map(|((name, status), v)| {
                    let mut a = Attrs::new();
                    a.str("cursor.tool.kind", "builtin")
                        .str("cursor.tool.name", name)
                        .str("cursor.tool.status", status);
                    point_int(a.done(), start, end, v)
                })
                .collect();
            let co = cost
                .into_iter()
                .map(|(m, v)| {
                    let mut a = Attrs::new();
                    a.str("cursor.model.name", m);
                    point_double(a.done(), start, end, crate::expected::round8(v))
                })
                .collect();
            metric_reqs.push(vec![
                sum_metric("cursor.token.usage", "{token}", "", temporality::DELTA, tok),
                sum_metric("cursor.tool.calls", "{call}", "", temporality::DELTA, tc),
                sum_metric(
                    "cursor.cost.usage",
                    "USD",
                    "Estimated cost",
                    temporality::DELTA,
                    co,
                ),
            ]);
        }
    }
    emit_logs(&mut bundle, opts, "logs", &res, &sc, log_turns);
    for (i, m) in metric_reqs.into_iter().enumerate() {
        bundle.push(
            format!("metrics-{i:03}"),
            Payload::Metrics(metrics_request(res.clone(), sc.clone(), m)),
        );
    }
    Rendered {
        bundle,
        caps: Caps {
            content: false,
            reasoning: false,
            cost: true,
            tools: true,
            failed_calls: false,
            ..Caps::FULL
        },
        notes: vec![
            "Cursor Enterprise server-side OTLP push: HTTP protobuf only (the .pb files are the wire form; .json is for reading). Logs at-least-once (dedupe on cursor.event.id), metrics DELTA at-most-once.",
            "cursor.api.request.input_tokens assumed to EXCLUDE cache (UNVERIFIED). Cost only on the cursor.cost.usage metric (an estimate). Content logs are off by default and not shown.",
            "Task sub-agents report under their own cursor.conversation.id with cursor.subagent.id. Whether the event name sits in the body or an attribute is UNVERIFIED.",
        ],
    }
}

// ------------------------------------------------------------------ GitHub Copilot

fn copilot_tool(name: &str, cli: bool) -> &'static str {
    match (name, cli) {
        ("Read", false) => "read_file",
        ("Edit" | "Write", false) => "replace_string_in_file",
        ("Bash", false) => "run_in_terminal",
        ("Grep" | "Glob", false) => "grep_search",
        (_, false) => "runSubagent",
        ("Read", true) => "view",
        ("Edit" | "Write", true) => "edit",
        ("Bash", true) => "bash",
        ("Grep" | "Glob", true) => "grep",
        (_, true) => "task",
    }
}

#[allow(clippy::too_many_lines, reason = "two Copilot variants share one walk")]
fn copilot(sessions: &[Session], opts: &Opts, cli: bool) -> Rendered {
    let (svc, scope_name) = if cli {
        ("github-copilot", "github.copilot")
    } else {
        ("copilot-chat", "copilot-chat")
    };
    let mut res = node_res(svc, if cli { "1.0.12" } else { "0.36.0" });
    if let Some(sess) = sessions.first() {
        res.push(kv("session.id", s(sess.conversation_id.as_str())));
    }
    let sc = scope(scope_name, "1.0.0");
    let cache_write_key = if cli {
        "gen_ai.usage.cache_write.input_tokens"
    } else {
        "gen_ai.usage.cache_creation.input_tokens"
    };
    let mut turns: Vec<TurnSpans> = Vec::new();
    for sess in sessions {
        for turn in &sess.turns {
            let mut spans: TurnSpans = Vec::new();
            let mut agent_span: BTreeMap<&str, Vec<u8>> = BTreeMap::new();
            let push_agent =
                |spans: &mut TurnSpans, run: &AgentRun, id: &[u8], parent: &[u8], root: bool| {
                    let u = run.usage_direct();
                    let mut a = Attrs::new();
                    a.str("gen_ai.operation.name", "invoke_agent")
                        .str("gen_ai.provider.name", "github")
                        .str(
                            "gen_ai.agent.name",
                            if root { "GitHub Copilot" } else { "explore" },
                        )
                        .str(
                            "gen_ai.agent.id",
                            run.agent_key.clone().unwrap_or_else(|| {
                                format!("agent-{}", &hex(&run.ids.span_id)[..8])
                            }),
                        )
                        .str("gen_ai.conversation.id", &sess.conversation_id)
                        .str("gen_ai.request.model", &run.model)
                        .int("gen_ai.usage.input_tokens", u.input)
                        .int("gen_ai.usage.output_tokens", u.output)
                        .int("gen_ai.usage.cache_read.input_tokens", u.cache_read);
                    if cli {
                        a.int(cache_write_key, u.cache_write).str(
                            "enduser.pseudo.id",
                            &hex(&derived_id(sess.user_id.as_bytes(), "pseudo"))[..16],
                        );
                        if root {
                            let nano = run
                                .llm_calls()
                                .iter()
                                .map(|c| micros(c.cost_usd) * 100)
                                .sum::<u64>();
                            a.dbl("github.copilot.cost", 1.0)
                                .int("github.copilot.nano_aiu", nano);
                        }
                    }
                    spans.push((
                        0,
                        SpanB::new(
                            &run.ids.trace_id,
                            id,
                            parent,
                            &format!(
                                "invoke_agent {}",
                                if root { "GitHub Copilot" } else { "explore" }
                            ),
                            span_kind::INTERNAL,
                        )
                        .time(run.start_ns, run.end_ns)
                        .attrs(a.done())
                        .build(),
                    ));
                };
            push_agent(&mut spans, &turn.root, &turn.root.ids.span_id, &[], true);
            for ev in events(turn) {
                match ev {
                    Ev::Llm { c, agent, .. } => {
                        let parent = agent
                            .and_then(|k| agent_span.get(k).cloned())
                            .unwrap_or_else(|| turn.root.ids.span_id.clone());
                        let mut a = Attrs::new();
                        a.str("gen_ai.operation.name", "chat")
                            .str("gen_ai.provider.name", c.provider.otel_name())
                            .str("gen_ai.request.model", &c.request_model)
                            .str("gen_ai.conversation.id", &sess.conversation_id)
                            .int("gen_ai.request.max_tokens", c.max_tokens);
                        if let Some(u) = c.usage {
                            a.str("gen_ai.response.model", &c.response_model)
                                .str("gen_ai.response.id", &c.response_id)
                                .strs("gen_ai.response.finish_reasons", &[c.finish.openai()])
                                .int("gen_ai.usage.input_tokens", u.input)
                                .int("gen_ai.usage.output_tokens", u.output)
                                .int("gen_ai.usage.cache_read.input_tokens", u.cache_read)
                                .int(cache_write_key, u.cache_write);
                            if u.reasoning > 0 {
                                a.int("gen_ai.usage.reasoning.output_tokens", u.reasoning);
                            }
                            if let Some(t) = c.ttft_ns {
                                a.dbl(
                                    if cli {
                                        "github.copilot.time_to_first_chunk"
                                    } else {
                                        "copilot_chat.time_to_first_token"
                                    },
                                    crate::expected::round8(ns_to_s(t)),
                                );
                            }
                        }
                        if opts.content {
                            a.json("gen_ai.input.messages", &otel_msgs_json(&c.input));
                            if let Some(o) = &c.output {
                                a.json(
                                    "gen_ai.output.messages",
                                    &J::Array(vec![otel_msg_json(o, Some(c.finish.openai()))]),
                                );
                            }
                            if let Some(sys) = &c.system {
                                a.json("gen_ai.system_instructions", &otel_system_json(sys));
                            }
                            if !c.tools.is_empty() {
                                a.json("gen_ai.tool.definitions", &otel_tool_defs_json(&c.tools));
                            }
                        }
                        let sb = SpanB::new(
                            &c.ids.trace_id,
                            &c.ids.span_id,
                            &parent,
                            &format!("chat {}", c.request_model),
                            span_kind::CLIENT,
                        )
                        .time(c.start_ns, c.end_ns);
                        spans.push((
                            0,
                            match &c.error {
                                Some(e) => {
                                    a.str("error.type", &e.kind);
                                    sb.attrs(a.done())
                                        .error(c.end_ns, &e.kind, &e.message)
                                        .build()
                                }
                                None => sb.attrs(a.done()).build(),
                            },
                        ));
                    }
                    Ev::Tool { t, agent, .. } => {
                        let parent = agent
                            .and_then(|k| agent_span.get(k).cloned())
                            .unwrap_or_else(|| turn.root.ids.span_id.clone());
                        let tn = copilot_tool(&t.name, cli);
                        let mut a = Attrs::new();
                        a.str("gen_ai.operation.name", "execute_tool")
                            .str("gen_ai.tool.name", tn)
                            .str("gen_ai.tool.call.id", &t.call_id)
                            .str("gen_ai.tool.type", "function");
                        if opts.content {
                            a.json("gen_ai.tool.call.arguments", &t.arguments);
                            if t.error.is_none() {
                                a.str("gen_ai.tool.call.result", result_text(&t.result));
                            }
                        }
                        let sb = SpanB::new(
                            &t.ids.trace_id,
                            &t.ids.span_id,
                            &parent,
                            &format!("execute_tool {tn}"),
                            span_kind::INTERNAL,
                        )
                        .time(t.start_ns, t.end_ns);
                        spans.push((
                            0,
                            match &t.error {
                                Some(e) => {
                                    a.str("error.type", &e.kind);
                                    sb.attrs(a.done())
                                        .error(t.end_ns, &e.kind, &e.message)
                                        .build()
                                }
                                None => sb.attrs(a.done()).build(),
                            },
                        ));
                    }
                    Ev::SubStart { run, tool, .. } => {
                        if let Some(k) = run.agent_key.as_deref() {
                            agent_span.insert(k, run.ids.span_id.clone());
                        }
                        push_agent(&mut spans, run, &run.ids.span_id, &tool.ids.span_id, false);
                    }
                    Ev::SubDone { .. } => {}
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
        &res,
        std::slice::from_ref(&sc),
        turns,
    );
    let metrics = genai_metrics(sessions, MetricGen::V010);
    bundle.push(
        "metrics",
        Payload::Metrics(metrics_request(res, sc, metrics)),
    );
    let notes = if cli {
        vec![
            "GitHub Copilot CLI (service github-copilot, scope github.copilot, OTLP http/json default): invoke_agent > chat {model} + execute_tool; cache writes as gen_ai.usage.cache_write.input_tokens.",
            "invoke_agent spans repeat their chat usage: count tokens from chat spans. github.copilot.nano_aiu (root span only) is a usage unit, NOT money; github.copilot.cost is a multiplier. No USD cost.",
        ]
    } else {
        vec![
            "VS Code Copilot Chat (service copilot-chat): invoke_agent > chat {model} + execute_tool; cache writes as gen_ai.usage.cache_creation.input_tokens; resource session.id per window.",
            "Sub-agent invoke_agent is a child of the runSubagent execute_tool span. invoke_agent spans repeat their chat usage: count tokens from chat spans. No cost.",
        ]
    };
    Rendered {
        bundle,
        caps: Caps {
            content: opts.content,
            ..Caps::FULL
        },
        notes,
    }
}

#[allow(clippy::cast_precision_loss, reason = "durations")]
fn ns_to_s(ns: u64) -> f64 {
    ns as f64 / 1e9
}

// ------------------------------------------------------------------ Cline

fn cline_tool(name: &str) -> &'static str {
    match name {
        "Read" => "read_file",
        "Edit" => "replace_in_file",
        "Write" => "write_to_file",
        "Bash" => "execute_command",
        "Grep" => "search_files",
        "Glob" => "list_files",
        _ => "use_subagents",
    }
}

#[allow(clippy::too_many_lines, reason = "all Cline task events")]
fn cline_otel(sessions: &[Session], opts: &Opts) -> Rendered {
    let res = vec![
        kv("service_name", s("cline")),
        kv("service.name", s("cline")),
        kv("service.version", s("3.40.0")),
        kv("host_type", s("vscode")),
    ];
    let sc = scope("cline", "3.40.0");
    let mut log_turns = Vec::new();
    for sess in sessions {
        let task = sess.conversation_id.as_str();
        let model = sess
            .turns
            .first()
            .map_or_else(String::new, |t| t.root.model.clone());
        let provider = sess
            .turns
            .first()
            .and_then(|t| {
                t.root
                    .llm_calls()
                    .first()
                    .map(|c| c.provider.legacy_system())
            })
            .unwrap_or("anthropic");
        let mk = |ts: u64, name: &str, f: &dyn Fn(&mut Attrs)| {
            let mut a = Attrs::new();
            a.str("task_id", task);
            f(&mut a);
            named_event(LogB::new(ts).body(s(name)), name, a.done(), opts).build()
        };
        let mut total = 0u64;
        for (ti, turn) in sess.turns.iter().enumerate() {
            let mut logs = Vec::new();
            if ti == 0 {
                logs.push(mk(sess.start_ns, "task.created", &|a| {
                    a.str("mode", "act")
                        .str("model", &model)
                        .str("provider", provider);
                }));
            }
            for ev in events(turn) {
                match ev {
                    Ev::Llm { c, .. } => {
                        let Some(u) = c.usage else { continue };
                        total += u.total();
                        logs.push(mk(c.end_ns, "task.conversation_turn", &|a| {
                            a.str("role", "assistant")
                                .int("tokens_in", u.uncached_input())
                                .int("tokens_out", u.output)
                                .str("model", &c.request_model)
                                .str("provider", provider);
                        }));
                        logs.push(mk(c.end_ns, "task.tokens", &|a| {
                            a.int("tokens_in", u.uncached_input())
                                .int("tokens_out", u.output)
                                .int("cached_tokens", u.cache_read)
                                .dbl("cost", crate::expected::round8(c.cost_usd))
                                .str("model", &c.request_model)
                                .str("provider", provider);
                        }));
                    }
                    Ev::Tool { t, .. } => {
                        logs.push(mk(t.end_ns, "task.tool_used", &|a| {
                            a.str("tool_name", cline_tool(&t.name))
                                .bool("success", t.error.is_none())
                                .int("duration_ms", ms(t.start_ns, t.end_ns))
                                .bool(
                                    "auto_approved",
                                    matches!(t.name.as_str(), "Read" | "Grep" | "Glob"),
                                );
                        }));
                    }
                    Ev::SubStart { run, .. } => {
                        logs.push(mk(run.start_ns, "task.subagent_started", &|a| {
                            a.str("subagent_id", run.agent_key.clone().unwrap_or_default());
                        }));
                    }
                    Ev::SubDone { run, .. } => {
                        logs.push(mk(run.end_ns, "task.subagent_completed", &|a| {
                            a.str("subagent_id", run.agent_key.clone().unwrap_or_default());
                        }));
                    }
                }
            }
            if ti + 1 == sess.turns.len() {
                logs.push(mk(turn.root.end_ns, "task.completed", &|a| {
                    a.int("tokens_total", total);
                }));
            }
            log_turns.push(logs);
        }
    }
    let mut bundle = Bundle::default();
    emit_logs(&mut bundle, opts, "logs", &res, &sc, log_turns);
    Rendered {
        bundle,
        caps: Caps {
            content: false,
            cache_write: false,
            reasoning: false,
            cost: true,
            failed_calls: false,
            ..Caps::FULL
        },
        notes: vec![
            "Cline OTel logs (no traces, no content). Session key task_id. task.tokens tokens_in EXCLUDES cache (Anthropic style, UNVERIFIED); cached_tokens are cache reads; no cache-write key, so input = tokens_in + cached_tokens and cache writes are lost.",
            "Count tokens from task.tokens only: task.conversation_turn repeats them. Event placement (body vs attribute) is UNVERIFIED; this fixture sets both. This fixture omits metrics because their names are unverified.",
        ],
    }
}

fn cline_history(msgs: &[crate::model::Msg], out: &Message) -> J {
    let mut v: Vec<J> = msgs
        .iter()
        .map(|m| {
            let role = if m.role == Role::Assistant {
                "assistant"
            } else {
                "user"
            };
            json!({"role": role, "content": anthropic_blocks(m)})
        })
        .collect();
    v.push(json!({"role": "assistant", "content": anthropic_blocks(out)}));
    J::Array(v)
}

#[allow(clippy::too_many_lines, reason = "task folder files")]
fn cline_files(sessions: &[Session]) -> Rendered {
    let mut bundle = Bundle::default();
    for sess in sessions {
        let mut tasks: Vec<(String, &AgentRun, bool)> = Vec::new();
        for turn in &sess.turns {
            tasks.push((sess.conversation_id.clone(), &turn.root, false));
            for t in turn.root.tools() {
                if let Some(sub) = &t.subagent {
                    tasks.push((format!("{}", unix_ms(sub.start_ns)), sub, true));
                }
            }
        }
        let mut grouped: BTreeMap<String, Vec<&AgentRun>> = BTreeMap::new();
        let mut order = Vec::new();
        for (id, run, _) in &tasks {
            if !grouped.contains_key(id) {
                order.push(id.clone());
            }
            grouped.entry(id.clone()).or_default().push(run);
        }
        for id in order {
            let runs = &grouped[&id];
            let mut ui: Vec<J> = Vec::new();
            let mut last_call: Option<&LlmCall> = None;
            let mut tokens = Usage::default();
            let mut cost = 0.0;
            for run in runs {
                let first_user = run
                    .llm_calls_direct()
                    .first()
                    .and_then(|c| {
                        c.input
                            .iter()
                            .rev()
                            .find(|m| m.role == Role::User && m.tool_calls().next().is_none())
                            .map(|m| m.joined_text())
                    })
                    .unwrap_or_default();
                ui.push(json!({"ts": unix_ms(run.start_ns), "type": "say", "say": if ui.is_empty() { "task" } else { "user_feedback" }, "text": first_user}));
                for op in &run.ops {
                    match op {
                        Op::Llm(c) => {
                            let u = c.usage.unwrap_or_default();
                            let info = json!({"request": format!("<task>\n{first_user}\n</task>"), "tokensIn": u.uncached_input(), "tokensOut": u.output, "cacheWrites": u.cache_write, "cacheReads": u.cache_read, "cost": crate::expected::round8(c.cost_usd)});
                            ui.push(json!({"ts": unix_ms(c.start_ns), "type": "say", "say": "api_req_started", "text": info.to_string()}));
                            if c.usage.is_some() {
                                tokens.add(&u);
                                cost += c.cost_usd;
                                last_call = Some(c);
                            }
                            if let Some(o) = &c.output {
                                for p in &o.parts {
                                    match p {
                                        Part::Reasoning(t) => ui.push(json!({"ts": unix_ms(c.end_ns), "type": "say", "say": "reasoning", "text": t, "partial": false})),
                                        Part::Text(t) => ui.push(json!({"ts": unix_ms(c.end_ns), "type": "say", "say": "text", "text": t, "partial": false})),
                                        Part::ToolCall { name, arguments, .. } => ui.push(json!({"ts": unix_ms(c.end_ns), "type": "ask", "ask": if name == "Bash" { "command" } else { "tool" }, "text": json!({"tool": cline_tool(name), "params": arguments}).to_string(), "partial": false})),
                                        _ => {}
                                    }
                                }
                            }
                        }
                        Op::Tool(t) if t.name == "Bash" => {
                            ui.push(json!({"ts": unix_ms(t.end_ns), "type": "say", "say": "command_output", "text": result_text(&t.result)}));
                        }
                        _ => {}
                    }
                }
                ui.push(json!({"ts": unix_ms(run.end_ns), "type": "say", "say": "completion_result", "text": final_answer(run)}));
            }
            let history = last_call.map_or(J::Array(Vec::new()), |c| {
                c.output
                    .as_ref()
                    .map_or(J::Array(Vec::new()), |o| cline_history(&c.input, o))
            });
            bundle.push(
                format!("tasks/{id}/api_conversation_history"),
                Payload::Json(history),
            );
            bundle.push(
                format!("tasks/{id}/ui_messages"),
                Payload::Json(J::Array(ui)),
            );
            let model = runs.first().map_or_else(String::new, |r| r.model.clone());
            bundle.push(
                format!("tasks/{id}/task_metadata"),
                Payload::Json(json!({"files_in_context": [], "model_usage": [{"ts": runs.first().map_or(0, |r| unix_ms(r.start_ns)), "model_id": model, "model_provider_id": "anthropic", "mode": "act"}], "environment_history": [], "totals_note": {"tokensIn": tokens.uncached_input(), "tokensOut": tokens.output, "cost": crate::expected::round8(cost)}})),
            );
        }
    }
    Rendered {
        bundle,
        caps: Caps {
            reasoning: false,
            failed_calls: false,
            conversation_id: false,
            ..Caps::FULL
        },
        notes: vec![
            "Cline / Roo Code task folders: tasks/<taskId>/api_conversation_history.json (final Anthropic message array), ui_messages.json, task_metadata.json.",
            "Tokens and cost per request from say=api_req_started text JSON (tokensIn EXCLUDES cache; cacheWrites, cacheReads, cost). Sub-agent runs are written as their own task folders here (UNVERIFIED); expected totals cover all folders.",
            "task_metadata.totals_note is a fixture-only helper, not a Cline key. The task id is a folder name, not a conversation id on the wire.",
        ],
    }
}

// ------------------------------------------------------------------ Aider

fn aider(sessions: &[Session]) -> Rendered {
    let mut bundle = Bundle::default();
    let mut md = String::new();
    let mut llm = String::new();
    let mut analytics: Vec<J> = Vec::new();
    for sess in sessions {
        let model = sess
            .turns
            .first()
            .map_or_else(String::new, |t| t.root.model.clone());
        let main = format!("anthropic/{model}");
        md.push_str(&format!(
            "\n# aider chat started at {}\n\n",
            iso_ms(sess.start_ns)
                .replace('T', " ")
                .trim_end_matches('Z')
                .split('.')
                .next()
                .unwrap_or_default()
        ));
        md.push_str(&format!("> aider --model {main}\n> Aider v0.86.1\n> Main model: {main} with diff edit format, infinite output\n> Git repo: .git with 214 files\n\n"));
        analytics.push(json!({"event": "launched", "properties": {"main_model": main, "edit_format": "diff"}, "user_id": sess.user_id, "time": unix_s(sess.start_ns)}));
        let mut total_cost = 0.0;
        for turn in &sess.turns {
            let prompt = turn.user_message.joined_text();
            md.push_str(&format!("#### {prompt}\n\n"));
            for c in turn.root.llm_calls() {
                let Some(u) = c.usage else { continue };
                total_cost += c.cost_usd;
                llm.push_str(&format!("TO LLM {}\n", iso_ms(c.start_ns)));
                for m in &c.input {
                    llm.push_str(&format!("-------\n{}\n", m.role.as_str().to_uppercase()));
                    llm.push_str(&m.joined_text());
                    llm.push('\n');
                }
                llm.push_str(&format!(
                    "\n\nLLM RESPONSE {}\nASSISTANT {}\n",
                    iso_ms(c.end_ns),
                    last_text(c)
                ));
                analytics.push(json!({"event": "message_send", "properties": {"main_model": main, "weak_model": "anthropic/claude-haiku-4-5", "editor_model": main, "edit_format": "diff", "prompt_tokens": u.input, "completion_tokens": u.output, "total_tokens": u.total(), "cost": crate::expected::round8(c.cost_usd), "total_cost": crate::expected::round8(total_cost)}, "user_id": sess.user_id, "time": unix_s(c.end_ns)}));
                md.push_str(&last_text(c));
                md.push_str("\n\n");
            }
            md.push_str(&format!(
                "> Tokens: {} sent, {} received. Cost: ${:.4} message, ${:.2} session.\n\n",
                turn.root.usage().input,
                turn.root.usage().output,
                turn_cost(turn),
                total_cost
            ));
        }
        analytics.push(json!({"event": "exit", "properties": {"reason": "Control-D"}, "user_id": sess.user_id, "time": unix_s(sess.end_ns)}));
    }
    bundle.push(".aider.chat.history.md", Payload::Text(md));
    bundle.push(".aider.llm.history", Payload::Text(llm));
    bundle.push("analytics", Payload::JsonLines(analytics));
    Rendered {
        bundle,
        caps: Caps {
            cache_read: false,
            cache_write: false,
            reasoning: false,
            cost: true,
            conversation_id: false,
            tools: false,
            failed_calls: false,
            ..Caps::FULL
        },
        notes: vec![
            "Aider: .aider.chat.history.md, --llm-history-file text and --analytics-log JSONL. No OTel, no hooks, no session id (one history per repo).",
            "message_send prompt_tokens INCLUDE cache tokens (no separate cache keys); cost per message plus running total_cost. Aider has no tool calls: the coding session's tool steps appear only as model text.",
        ],
    }
}

// ------------------------------------------------------------------ OpenCode

#[allow(clippy::too_many_lines, reason = "spans and logs of one tool")]
fn opencode(sessions: &[Session], opts: &Opts) -> Rendered {
    let mut bundle = Bundle::default();
    let sc = scope("opencode", "2.0.4");
    let mut span_turns: Vec<TurnSpans> = Vec::new();
    let mut log_turns = Vec::new();
    let run_id = sessions.first().map_or_else(String::new, |s| {
        format!(
            "run_{}",
            &hex(&derived_id(s.conversation_id.as_bytes(), "run"))[..12]
        )
    });
    let res = resource(
        "opencode",
        "2.0.4",
        "js",
        &[
            ("deployment.environment.name", "local"),
            ("opencode.client", "tui"),
            ("opencode.run", &run_id),
        ],
    );
    for sess in sessions {
        let sid = format!("ses_{}", sess.conversation_id.replace('-', ""));
        for turn in &sess.turns {
            let mut spans: TurnSpans = Vec::new();
            let mut logs = Vec::new();
            let root = &turn.root;
            let mut ra = Attrs::new();
            ra.str("opencode.session.id", &sid)
                .str("gen_ai.agent.name", "build");
            spans.push((
                0,
                SpanB::new(
                    &root.ids.trace_id,
                    &root.ids.span_id,
                    &[],
                    "SessionPrompt.run",
                    span_kind::INTERNAL,
                )
                .time(root.start_ns, root.end_ns)
                .attrs(ra.done())
                .build(),
            ));
            let mut agent_span: BTreeMap<&str, Vec<u8>> = BTreeMap::new();
            for ev in events(turn) {
                match ev {
                    Ev::Llm { c, agent, .. } => {
                        let parent = agent
                            .and_then(|k| agent_span.get(k).cloned())
                            .unwrap_or_else(|| root.ids.span_id.clone());
                        let step = derived_id(&c.ids.span_id, "step");
                        let mut a = Attrs::new();
                        a.str("gen_ai.provider.name", c.provider.otel_name())
                            .str("gen_ai.request.model", &c.request_model)
                            .str(
                                "gen_ai.agent.name",
                                if agent.is_some() { "explore" } else { "build" },
                            )
                            .str("opencode.session.id", &sid)
                            .int(
                                "opencode.retry.attempt",
                                u64::from(c.attempt.saturating_sub(1)),
                            );
                        if let Some(u) = c.usage {
                            a.strs("gen_ai.response.finish_reasons", &[c.finish.otel()])
                                .int("gen_ai.usage.input_tokens", u.input)
                                .int("gen_ai.usage.output_tokens", u.output)
                                .int("gen_ai.usage.cache_read.input_tokens", u.cache_read)
                                .int("gen_ai.usage.cache_creation.input_tokens", u.cache_write)
                                .dbl(
                                    "opencode.usage.cost_usd",
                                    crate::expected::round8(c.cost_usd),
                                )
                                .int(
                                    "opencode.llm.first_output_ms",
                                    c.ttft_ns.unwrap_or(0) / NS_PER_MS,
                                );
                        }
                        let sb = SpanB::new(
                            &c.ids.trace_id,
                            &step,
                            &parent,
                            "SessionStep.attempt",
                            span_kind::INTERNAL,
                        )
                        .time(c.start_ns, c.end_ns);
                        spans.push((
                            0,
                            match &c.error {
                                Some(e) => {
                                    a.str("error.type", &e.kind);
                                    sb.attrs(a.done())
                                        .error(c.end_ns, &e.kind, &e.message)
                                        .build()
                                }
                                None => sb.attrs(a.done()).build(),
                            },
                        ));
                        spans.push((
                            0,
                            SpanB::new(
                                &c.ids.trace_id,
                                &c.ids.span_id,
                                &step,
                                "LLM.stream",
                                span_kind::CLIENT,
                            )
                            .time(c.start_ns, c.end_ns)
                            .build(),
                        ));
                        let mut la = Attrs::new();
                        la.str("opencode.session.id", &sid)
                            .str("model", &c.request_model);
                        let (sev, txt, msg) = match &c.error {
                            Some(e) => (
                                severity::ERROR,
                                "ERROR",
                                format!("step failed: {}", e.message),
                            ),
                            None => (severity::INFO, "INFO", "step finished".to_owned()),
                        };
                        logs.push(
                            LogB::new(c.end_ns)
                                .severity(sev, txt)
                                .body(s(msg))
                                .attrs(la.done())
                                .trace(&c.ids.trace_id, &step)
                                .build(),
                        );
                    }
                    Ev::Tool { t, agent, .. } => {
                        let parent = agent
                            .and_then(|k| agent_span.get(k).cloned())
                            .unwrap_or_else(|| root.ids.span_id.clone());
                        let mut a = Attrs::new();
                        a.str("opencode.session.id", &sid)
                            .str("opencode.tool.name", t.name.to_lowercase())
                            .str("opencode.tool.call.id", &t.call_id);
                        let sb = SpanB::new(
                            &t.ids.trace_id,
                            &t.ids.span_id,
                            &parent,
                            "Tool.execute",
                            span_kind::INTERNAL,
                        )
                        .time(t.start_ns, t.end_ns);
                        spans.push((
                            0,
                            match &t.error {
                                Some(e) => {
                                    a.str("error.type", &e.kind);
                                    sb.attrs(a.done())
                                        .error(t.end_ns, &e.kind, &e.message)
                                        .build()
                                }
                                None => sb.attrs(a.done()).build(),
                            },
                        ));
                    }
                    Ev::SubStart { run, tool, .. } => {
                        if let Some(k) = run.agent_key.as_deref() {
                            agent_span.insert(k, run.ids.span_id.clone());
                        }
                        let mut a = Attrs::new();
                        a.str(
                            "opencode.session.id",
                            format!("ses_{}", run.agent_key.clone().unwrap_or_default()),
                        )
                        .str("opencode.parent.session.id", &sid)
                        .str("gen_ai.agent.name", "explore");
                        spans.push((
                            0,
                            SpanB::new(
                                &run.ids.trace_id,
                                &run.ids.span_id,
                                &tool.ids.span_id,
                                "SessionPrompt.run",
                                span_kind::INTERNAL,
                            )
                            .time(run.start_ns, run.end_ns)
                            .attrs(a.done())
                            .build(),
                        ));
                    }
                    Ev::SubDone { .. } => {}
                }
            }
            span_turns.push(spans);
            log_turns.push(logs);
        }
    }
    emit_traces(
        &mut bundle,
        opts,
        "traces",
        &res,
        std::slice::from_ref(&sc),
        span_turns,
    );
    emit_logs(&mut bundle, opts, "logs", &res, &sc, log_turns);
    Rendered {
        bundle,
        caps: Caps {
            content: false,
            reasoning: false,
            cost: true,
            conversation_id: false,
            ..Caps::FULL
        },
        notes: vec![
            "OpenCode v2 native OTel: OTLP/HTTP JSON only (the .json files are the wire form; .pb is for comparison). No metrics.",
            "Model steps SessionStep.attempt carry gen_ai.usage.* (input INCLUDES cache, assumed) and opencode.usage.cost_usd. Session id key, tool span names, sub-agent linkage and log bodies are UNVERIFIED (opencode.session.id here, which is why conversation_id is null in expected).",
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Provider;
    use crate::time::BASE_NS;
    use crate::workload::{Params, Workload, generate};

    fn session() -> Session {
        let mut p = Params::new(
            Provider::Anthropic,
            "claude-sonnet-4-5",
            "claude-code",
            BASE_NS,
        );
        p.coding = true;
        p.coding_subagent = true;
        p.text_scale = 20;
        generate(Workload::Coding, 11, &p)
    }

    #[test]
    fn every_coding_source_renders_something() {
        let s = vec![session()];
        for src in Source::ALL.iter().filter(|s| s.is_coding_agent()) {
            let (b, e) = src.render(&s, &Opts::default());
            assert!(!b.items.is_empty(), "{}", src.id());
            let c = e.counts;
            assert!(
                c.spans + c.log_records + c.metric_points + c.other_records > 0,
                "{}",
                src.id()
            );
        }
    }

    #[test]
    fn claude_code_api_request_tokens_add_up() {
        let s = vec![session()];
        let (b, e) = Source::ClaudeCode.render(&s, &Opts::default());
        let mut input = 0;
        for it in &b.items {
            if let Payload::Logs(r) = &it.payload {
                for rec in r
                    .resource_logs
                    .iter()
                    .flat_map(|x| &x.scope_logs)
                    .flat_map(|x| &x.log_records)
                {
                    let get = |k: &str| {
                        rec.attributes.iter().find(|a| a.key == k).and_then(|a| {
                            match a.value.as_ref().and_then(|v| v.value.as_ref()) {
                                Some(crate::otlp::Value::IntValue(i)) => u64::try_from(*i).ok(),
                                _ => None,
                            }
                        })
                    };
                    if let (Some(i), Some(r), Some(w)) = (
                        get("input_tokens"),
                        get("cache_read_tokens"),
                        get("cache_creation_tokens"),
                    ) {
                        input += i + r + w;
                    }
                }
            }
        }
        assert_eq!(Some(input), e.sessions[0].input_tokens);
    }
}
