//! Turns a stream of hook events into spans.
//!
//! Each hook run is a separate short process, so the start of a turn, tool call, sub-agent
//! or model request is kept in a small per-session state file until its end event arrives.
//! Ids are derived from the session, turn and call ids, so a child span can name its parent
//! before the parent itself is sent, and the server sees one tree per turn:
//!
//! ```text
//! invoke_agent <agent>              one trace per turn (gen_ai.conversation.id = session)
//! ├── execute_tool <tool>
//! ├── chat <model>                  where the agent reports model requests
//! └── invoke_agent <sub-agent>
//!     └── execute_tool <tool>
//! ```
//!
//! Every hook event also becomes one log record linked to its span, carrying the payload.

use std::collections::BTreeMap;
use std::fs::{self, File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::event::{Agent, HookEvent, Kind, Usage};
use crate::otlp::{
    Attrs, LogRecord, SEVERITY_ERROR, SEVERITY_INFO, SPAN_KIND_CLIENT, SPAN_KIND_INTERNAL, Span,
    span_id, trace_id,
};
use crate::private;

/// Open items per kind kept in state; past this the oldest are forgotten, so a session
/// whose end events never arrive cannot grow its state file without bound.
const MAX_OPEN: usize = 256;

/// Longest prompt or response kept in the state file between hook runs, in bytes.
const MAX_STATE_TEXT: usize = 64 * 1024;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct State {
    #[serde(default)]
    turn_count: u64,
    #[serde(default)]
    turn: Option<Turn>,
    /// The last turn that ended, kept so events that come after its end under the same
    /// turn id (a Stop hook that blocks and lets the agent go on, a late `SubagentStop`)
    /// reopen it instead of starting a second turn span with the same ids.
    #[serde(default)]
    ended: Option<Turn>,
    /// Open tool calls: call id (or `name:<tool>`) to start times, oldest first.
    #[serde(default)]
    tools: BTreeMap<String, Vec<u64>>,
    #[serde(default)]
    agents: BTreeMap<String, OpenAgent>,
    /// Open model requests: start times, oldest first.
    #[serde(default)]
    models: Vec<u64>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    updated_ns: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Turn {
    key: String,
    index: u64,
    start_ns: u64,
    trace_id: String,
    span_id: String,
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    response: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct OpenAgent {
    start_ns: u64,
    #[serde(default)]
    agent_type: Option<String>,
    trace_id: String,
    span_id: String,
    #[serde(default)]
    parent_span_id: Option<String>,
}

/// What one hook event produced.
#[derive(Debug)]
pub(crate) struct Output {
    pub(crate) spans: Vec<Span>,
    pub(crate) log: LogRecord,
    /// The session ended: its state file can go.
    pub(crate) session_over: bool,
}

/// Where a span sits: its trace and parent.
struct Place {
    trace_id: String,
    parent: Option<String>,
}

fn cut(text: Option<String>) -> Option<String> {
    text.map(|mut t| {
        if t.len() > MAX_STATE_TEXT {
            let mut end = MAX_STATE_TEXT;
            while !t.is_char_boundary(end) {
                end -= 1;
            }
            t.truncate(end);
        }
        t
    })
}

fn user_messages(prompt: Option<&str>) -> Option<Value> {
    prompt.map(|p| json!([{ "role": "user", "parts": [{ "type": "text", "content": p }] }]))
}

fn assistant_messages(response: Option<&str>) -> Option<Value> {
    response.map(|r| {
        json!([{
            "role": "assistant",
            "parts": [{ "type": "text", "content": r }],
            "finish_reason": "stop",
        }])
    })
}

fn usage_attrs(attrs: &mut Attrs, usage: &Usage) {
    attrs
        .int("gen_ai.usage.input_tokens", usage.input)
        .int("gen_ai.usage.output_tokens", usage.output)
        .int("gen_ai.usage.cache_read.input_tokens", usage.cache_read)
        .int("gen_ai.usage.cache_write.input_tokens", usage.cache_write)
        .int("gen_ai.usage.reasoning.output_tokens", usage.reasoning)
        .int("qulight.usage.total_tokens", usage.total);
}

/// MCP tools are named `mcp__server__tool` (Claude Code) or `mcp_...`; the rest run in the
/// agent itself.
fn tool_type(name: &str) -> &'static str {
    if name.starts_with("mcp__") || name.starts_with("mcp_") {
        "extension"
    } else {
        "function"
    }
}

fn duration_back(now: u64, ms: Option<u64>) -> u64 {
    ms.map_or(now, |ms| now.saturating_sub(ms.saturating_mul(1_000_000)))
}

struct Ctx<'a> {
    ev: &'a HookEvent,
    session: String,
    now: u64,
}

impl Ctx<'_> {
    fn agent(&self) -> Agent {
        self.ev.agent
    }

    fn session_trace(&self) -> String {
        trace_id(&[self.agent().id(), &self.session, "session"])
    }

    /// Attributes every span from this agent carries.
    fn base_attrs(&self, operation: &str) -> Attrs {
        let mut a = Attrs::new();
        a.str("gen_ai.operation.name", Some(operation))
            .str("gen_ai.conversation.id", Some(&self.session))
            .str("qulight.hook.agent", Some(self.agent().id()));
        a
    }
}

/// Starts a new turn (not yet stored in `state.turn`).
fn new_turn(state: &mut State, cx: &Ctx<'_>, key: Option<&str>, start_ns: u64) -> Turn {
    state.turn_count += 1;
    let index = state.turn_count;
    let key = key.map_or_else(|| format!("{index}-{start_ns}"), str::to_owned);
    let trace = trace_id(&[cx.agent().id(), &cx.session, "turn", &key]);
    let span = span_id(&[&trace, "turn"]);
    state.tools.clear();
    state.models.clear();
    Turn {
        key,
        index,
        start_ns,
        trace_id: trace,
        span_id: span,
        prompt: None,
        response: None,
    }
}

fn turn_span(
    state: &State,
    turn: &Turn,
    cx: &Ctx<'_>,
    error: Option<String>,
    incomplete: bool,
) -> Span {
    let mut attrs = cx.base_attrs("invoke_agent");
    attrs
        .str("gen_ai.agent.name", Some(cx.agent().service_name()))
        .str("gen_ai.request.model", state.model.as_deref())
        .value(
            "gen_ai.input.messages",
            user_messages(turn.prompt.as_deref()),
        )
        .value(
            "gen_ai.output.messages",
            assistant_messages(turn.response.as_deref()),
        )
        .int("qulight.turn.index", Some(turn.index))
        .str("qulight.turn.id", Some(&turn.key));
    if incomplete {
        attrs.bool("qulight.turn.incomplete", true);
    }
    if error.is_some() {
        attrs.str("error.type", Some("agent_error"));
    }
    Span {
        trace_id: turn.trace_id.clone(),
        span_id: turn.span_id.clone(),
        parent_span_id: None,
        name: format!("invoke_agent {}", cx.agent().service_name()),
        kind: SPAN_KIND_INTERNAL,
        start_ns: turn.start_ns,
        end_ns: cx.now,
        attrs,
        error,
    }
}

/// Where a tool call or model request made by this event belongs.
fn place_in_turn(state: &State, cx: &Ctx<'_>) -> Place {
    let turn_trace = state
        .turn
        .as_ref()
        .map_or_else(|| cx.session_trace(), |t| t.trace_id.clone());
    if let Some(agent_id) = &cx.ev.agent_id {
        if let Some(open) = state.agents.get(agent_id) {
            return Place {
                trace_id: open.trace_id.clone(),
                parent: Some(open.span_id.clone()),
            };
        }
        // The sub-agent's start was missed, but its span id is still known.
        return Place {
            parent: Some(span_id(&[&turn_trace, "agent", agent_id])),
            trace_id: turn_trace,
        };
    }
    Place {
        trace_id: turn_trace,
        parent: state.turn.as_ref().map(|t| t.span_id.clone()),
    }
}

fn tool_key(ev: &HookEvent) -> String {
    ev.tool_call_id
        .clone()
        .unwrap_or_else(|| format!("name:{}", ev.tool_name.as_deref().unwrap_or("unknown")))
}

fn trim_open<T>(map: &mut BTreeMap<String, T>) {
    while map.len() > MAX_OPEN {
        let Some(first) = map.keys().next().cloned() else {
            break;
        };
        map.remove(&first);
    }
}

/// Closes the open turn (opening one first when its start was missed).
fn turn_end(state: &mut State, cx: &Ctx<'_>) -> Span {
    let ev = cx.ev;
    let mut turn = state
        .turn
        .take()
        .unwrap_or_else(|| new_turn(state, cx, None, duration_back(cx.now, ev.duration_ms)));
    if ev.prompt.is_some() {
        turn.prompt = cut(ev.prompt.clone());
    }
    if ev.response.is_some() {
        turn.response = cut(ev.response.clone());
    }
    if ev.model.is_some() {
        state.model.clone_from(&ev.model);
    }
    state.tools.clear();
    state.models.clear();
    let span = turn_span(state, &turn, cx, ev.error.clone(), false);
    state.ended = Some(turn);
    span
}

/// Applies one event to the session state and returns the spans and log record it makes.
pub(crate) fn apply(state: &mut State, ev: &HookEvent, now: u64) -> Output {
    let cx = Ctx {
        ev,
        session: ev
            .session_id
            .clone()
            .unwrap_or_else(|| "unknown".to_owned()),
        now,
    };
    let mut spans = Vec::new();
    let mut session_over = false;
    // The span this event closes, and the span the log record links to.
    let mut produced: Option<Span> = None;
    let mut linked: Option<(String, String)> = None;

    // A new agent-side turn id means a new turn, even if the prompt hook was missed.
    if let Some(key) = ev.turn_key.as_deref() {
        let lifecycle = matches!(ev.kind, Kind::SessionStart | Kind::SessionEnd | Kind::Other);
        let same = state.turn.as_ref().is_some_and(|t| t.key == key);
        if !lifecycle && !same {
            if let Some(old) = state.turn.take() {
                spans.push(turn_span(state, &old, &cx, None, true));
            }
            state.turn = match state.ended.take() {
                // Same ids, start, prompt and index: the span sent again at the next end
                // describes the whole turn.
                Some(ended) if ended.key == key => Some(ended),
                _ => {
                    let start = if ev.kind == Kind::TurnEnd {
                        duration_back(now, ev.duration_ms)
                    } else {
                        now
                    };
                    Some(new_turn(state, &cx, Some(key), start))
                }
            };
        }
    }

    match ev.kind {
        Kind::SessionStart => {
            if ev.model.is_some() {
                state.model.clone_from(&ev.model);
            }
        }
        Kind::Prompt => {
            if ev.turn_key.is_none() {
                if let Some(old) = state.turn.take() {
                    spans.push(turn_span(state, &old, &cx, None, true));
                }
                state.turn = Some(new_turn(state, &cx, None, now));
            }
            if let Some(turn) = state.turn.as_mut() {
                turn.prompt = cut(ev.prompt.clone());
            }
        }
        Kind::Response => {
            if let Some(turn) = state.turn.as_mut() {
                turn.response = cut(ev.response.clone());
            }
        }
        Kind::TurnEnd => produced = Some(turn_end(state, &cx)),
        Kind::ToolStart => {
            let starts = state.tools.entry(tool_key(ev)).or_default();
            starts.push(now);
            trim_open(&mut state.tools);
        }
        Kind::ToolEnd => produced = Some(tool_end(state, &cx)),
        Kind::AgentStart => linked = Some(agent_start(state, &cx)),
        Kind::AgentEnd => produced = Some(agent_end(state, &cx)),
        Kind::ModelStart => {
            state.models.push(now);
            if state.models.len() > MAX_OPEN {
                state.models.remove(0);
            }
        }
        Kind::ModelEnd => produced = Some(model_end(state, &cx)),
        Kind::SessionEnd => {
            if let Some(old) = state.turn.take() {
                spans.push(turn_span(state, &old, &cx, None, true));
            }
            session_over = true;
        }
        Kind::Other => {}
    }

    if let Some(span) = produced {
        linked = Some((span.trace_id.clone(), span.span_id.clone()));
        spans.push(span);
    }
    if linked.is_none() {
        linked = state
            .turn
            .as_ref()
            .map(|t| (t.trace_id.clone(), t.span_id.clone()));
    }
    state.updated_ns = now;

    let log = log_record(state, &cx, linked);
    Output {
        spans,
        log,
        session_over,
    }
}

fn tool_end(state: &mut State, cx: &Ctx<'_>) -> Span {
    let ev = cx.ev;
    let now = cx.now;
    let key = tool_key(ev);
    let start = match state.tools.get_mut(&key) {
        Some(starts) if !starts.is_empty() => {
            let s = starts.remove(0);
            if starts.is_empty() {
                state.tools.remove(&key);
            }
            s
        }
        _ => duration_back(now, ev.duration_ms),
    };
    let place = place_in_turn(state, cx);
    let id = match &ev.tool_call_id {
        Some(call) => span_id(&[&place.trace_id, "tool", call]),
        None => span_id(&[&place.trace_id, "tool", &key, &start.to_string()]),
    };
    let name = ev.tool_name.as_deref().unwrap_or("unknown");
    let mut attrs = cx.base_attrs("execute_tool");
    attrs
        .str("gen_ai.agent.name", Some(cx.agent().service_name()))
        .str("gen_ai.agent.id", ev.agent_id.as_deref())
        .str("gen_ai.tool.name", Some(name))
        .str("gen_ai.tool.type", Some(tool_type(name)))
        .str("gen_ai.tool.call.id", ev.tool_call_id.as_deref())
        .value("gen_ai.tool.call.arguments", ev.tool_input.clone())
        .value("gen_ai.tool.call.result", ev.tool_output.clone())
        .int("qulight.turn.index", state.turn.as_ref().map(|t| t.index));
    if ev.error.is_some() {
        attrs.str("error.type", Some("tool_error"));
    }
    Span {
        trace_id: place.trace_id,
        span_id: id,
        parent_span_id: place.parent,
        name: format!("execute_tool {name}"),
        kind: SPAN_KIND_INTERNAL,
        start_ns: start,
        end_ns: now,
        attrs,
        error: ev.error.clone(),
    }
}

/// Records a sub-agent start; returns its (trace, span) ids.
fn agent_start(state: &mut State, cx: &Ctx<'_>) -> (String, String) {
    let ev = cx.ev;
    let key = ev
        .agent_id
        .clone()
        .or_else(|| ev.agent_type.clone())
        .unwrap_or_else(|| "agent".to_owned());
    let turn_trace = state
        .turn
        .as_ref()
        .map_or_else(|| cx.session_trace(), |t| t.trace_id.clone());
    let parent = match &ev.parent_tool_call_id {
        Some(call) => Some(span_id(&[&turn_trace, "tool", call])),
        None => state.turn.as_ref().map(|t| t.span_id.clone()),
    };
    let open = OpenAgent {
        start_ns: cx.now,
        agent_type: ev.agent_type.clone(),
        span_id: span_id(&[&turn_trace, "agent", &key]),
        trace_id: turn_trace,
        parent_span_id: parent,
    };
    let ids = (open.trace_id.clone(), open.span_id.clone());
    state.agents.insert(key, open);
    trim_open(&mut state.agents);
    ids
}

fn agent_end(state: &mut State, cx: &Ctx<'_>) -> Span {
    let ev = cx.ev;
    let now = cx.now;
    // Look up by id, else by type (Cursor's subagentStop has no id).
    let key = ev
        .agent_id
        .clone()
        .filter(|id| state.agents.contains_key(id))
        .or_else(|| {
            state
                .agents
                .iter()
                .filter(|(_, a)| a.agent_type.is_some() && a.agent_type == ev.agent_type)
                .min_by_key(|(_, a)| a.start_ns)
                .map(|(k, _)| k.clone())
        });
    let open = key
        .and_then(|k| state.agents.remove(&k))
        .unwrap_or_else(|| {
            let turn_trace = state
                .turn
                .as_ref()
                .map_or_else(|| cx.session_trace(), |t| t.trace_id.clone());
            let key = ev
                .agent_id
                .clone()
                .or_else(|| ev.agent_type.clone())
                .unwrap_or_else(|| "agent".to_owned());
            OpenAgent {
                start_ns: duration_back(now, ev.duration_ms),
                agent_type: ev.agent_type.clone(),
                span_id: span_id(&[&turn_trace, "agent", &key]),
                trace_id: turn_trace,
                parent_span_id: state.turn.as_ref().map(|t| t.span_id.clone()),
            }
        });
    let agent_name = ev
        .agent_type
        .clone()
        .or_else(|| open.agent_type.clone())
        .unwrap_or_else(|| "subagent".to_owned());
    let mut attrs = cx.base_attrs("invoke_agent");
    attrs
        .str("gen_ai.agent.name", Some(&agent_name))
        .str("gen_ai.agent.id", ev.agent_id.as_deref())
        .str("gen_ai.request.model", ev.model.as_deref())
        .value(
            "gen_ai.output.messages",
            assistant_messages(ev.response.as_deref()),
        )
        .str("qulight.parent_agent.name", Some(cx.agent().service_name()))
        .int("qulight.turn.index", state.turn.as_ref().map(|t| t.index));
    if ev.error.is_some() {
        attrs.str("error.type", Some("agent_error"));
    }
    Span {
        trace_id: open.trace_id,
        span_id: open.span_id,
        parent_span_id: open.parent_span_id,
        name: format!("invoke_agent {agent_name}"),
        kind: SPAN_KIND_INTERNAL,
        start_ns: open.start_ns,
        end_ns: now,
        attrs,
        error: ev.error.clone(),
    }
}

fn model_end(state: &mut State, cx: &Ctx<'_>) -> Span {
    let ev = cx.ev;
    let now = cx.now;
    let start = if state.models.is_empty() {
        duration_back(now, ev.duration_ms)
    } else {
        state.models.remove(0)
    };
    let place = place_in_turn(state, cx);
    let model = ev.model.clone().or_else(|| state.model.clone());
    let mut attrs = cx.base_attrs("chat");
    attrs
        .str("gen_ai.request.model", model.as_deref())
        .str("gen_ai.agent.name", Some(cx.agent().service_name()))
        .str("gen_ai.agent.id", ev.agent_id.as_deref())
        .value(
            "gen_ai.output.messages",
            assistant_messages(ev.response.as_deref()),
        )
        .int("qulight.turn.index", state.turn.as_ref().map(|t| t.index));
    usage_attrs(&mut attrs, &ev.usage);
    if ev.error.is_some() {
        attrs.str("error.type", Some("model_error"));
    }
    Span {
        span_id: span_id(&[&place.trace_id, "model", &start.to_string()]),
        trace_id: place.trace_id,
        parent_span_id: place.parent,
        name: model.map_or_else(|| "chat".to_owned(), |m| format!("chat {m}")),
        kind: SPAN_KIND_CLIENT,
        start_ns: start,
        end_ns: now,
        attrs,
        error: ev.error.clone(),
    }
}

fn log_record(state: &State, cx: &Ctx<'_>, linked: Option<(String, String)>) -> LogRecord {
    let ev = cx.ev;
    let event_name = format!("qulight.hook.{}", ev.kind.name());
    let mut attrs = Attrs::new();
    attrs
        .str("event.name", Some(&event_name))
        .str("qulight.hook.agent", Some(ev.agent.id()))
        .str("qulight.hook.event", Some(&ev.native))
        .str("gen_ai.conversation.id", Some(&cx.session))
        .str("gen_ai.agent.name", Some(ev.agent.service_name()))
        .str("gen_ai.agent.id", ev.agent_id.as_deref())
        .str("qulight.agent.type", ev.agent_type.as_deref())
        .str("qulight.parent_agent.id", ev.parent_agent_id.as_deref())
        .str("gen_ai.tool.name", ev.tool_name.as_deref())
        .str("gen_ai.tool.call.id", ev.tool_call_id.as_deref())
        .str(
            "gen_ai.request.model",
            ev.model.as_deref().or(state.model.as_deref()),
        )
        .int("qulight.turn.index", state.turn.as_ref().map(|t| t.index))
        .str("qulight.turn.id", ev.turn_key.as_deref())
        .int("qulight.duration_ms", ev.duration_ms)
        .str("user.id", ev.user_id.as_deref())
        .str("user.email", ev.user_email.as_deref());
    usage_attrs(&mut attrs, &ev.usage);
    if let Some(e) = &ev.error {
        attrs
            .str("error.type", Some("error"))
            .str("error.message", Some(e));
    }
    let (trace, span) = linked.map_or((None, None), |(t, s)| (Some(t), Some(s)));
    LogRecord {
        time_ns: cx.now,
        event_name,
        severity: if ev.error.is_some() {
            SEVERITY_ERROR
        } else {
            SEVERITY_INFO
        },
        body: ev.raw.clone(),
        attrs,
        trace_id: trace,
        span_id: span,
    }
}

// ---------------------------------------------------------------------------------------
// State files.

/// A session's state file, held under an exclusive lock until dropped.
pub(crate) struct StateFile {
    path: PathBuf,
    _lock: File,
}

/// How long a hook run waits for another run of the same session to finish with the state.
const LOCK_WAIT: Duration = Duration::from_millis(1500);

impl StateFile {
    /// Opens and locks the state for one agent session. `None` when the lock could not be
    /// taken in time: the caller then works without state rather than block the agent.
    pub(crate) fn open(dir: &Path, agent: Agent, session: &str) -> Option<Self> {
        let sessions = dir.join("sessions");
        private::create_dir_all(&sessions).ok()?;
        let name = format!("{}-{}", agent.id(), span_id(&[session]));
        let lock_path = sessions.join(format!("{name}.lock"));
        let lock = private::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .ok()?;
        let deadline = Instant::now() + LOCK_WAIT;
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => return None,
            }
        }
        Some(Self {
            path: sessions.join(format!("{name}.json")),
            _lock: lock,
        })
    }

    pub(crate) fn load(&self) -> State {
        fs::read(&self.path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub(crate) fn save(&self, state: &State) -> io::Result<()> {
        let bytes = serde_json::to_vec(state).map_err(io::Error::other)?;
        let tmp = self.path.with_extension("json.tmp");
        private::write(&tmp, bytes)?;
        fs::rename(&tmp, &self.path)
    }

    pub(crate) fn remove(&self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Deletes state files untouched for longer than `max_age` (sessions whose end was never
/// seen). Lock files of other sessions are left alone.
pub(crate) fn sweep_old_state(dir: &Path, max_age: Duration) {
    let Ok(entries) = fs::read_dir(dir.join("sessions")) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > max_age);
        if !old {
            continue;
        }
        // Opening a lock file does not touch its time, so a long session's lock looks old
        // too: only remove one nobody holds.
        if path.extension().is_some_and(|e| e == "lock") {
            let free = File::open(&path).is_ok_and(|f| f.try_lock().is_ok());
            if !free {
                continue;
            }
        }
        let _ = fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::parse;

    const MS: u64 = 1_000_000;

    fn ev(agent: Agent, raw: Value) -> HookEvent {
        parse(agent, None, raw)
    }

    fn attr<'a>(span: &'a Span, key: &str) -> Option<&'a Value> {
        span.attrs.get(key)
    }

    #[test]
    #[allow(clippy::too_many_lines, reason = "one scenario, step by step")]
    fn claude_turn_with_tool_and_subagent() {
        let mut st = State::default();
        let base = 1_000_000 * MS;
        let s = "abc123";
        let out = apply(
            &mut st,
            &ev(
                Agent::ClaudeCode,
                json!({"hook_event_name": "SessionStart", "session_id": s, "source": "startup", "model": "claude-sonnet-4-5"}),
            ),
            base,
        );
        assert!(out.spans.is_empty());
        assert!(out.log.trace_id.is_none());

        apply(
            &mut st,
            &ev(
                Agent::ClaudeCode,
                json!({"hook_event_name": "UserPromptSubmit", "session_id": s, "prompt": "fix the test"}),
            ),
            base + MS,
        );
        let turn_trace = st.turn.as_ref().unwrap().trace_id.clone();
        let turn_span_id = st.turn.as_ref().unwrap().span_id.clone();

        apply(
            &mut st,
            &ev(
                Agent::ClaudeCode,
                json!({"hook_event_name": "PreToolUse", "session_id": s, "tool_name": "Bash", "tool_use_id": "toolu_1", "tool_input": {"command": "npm test"}}),
            ),
            base + 2 * MS,
        );
        let out = apply(
            &mut st,
            &ev(
                Agent::ClaudeCode,
                json!({"hook_event_name": "PostToolUse", "session_id": s, "tool_name": "Bash", "tool_use_id": "toolu_1", "tool_input": {"command": "npm test"}, "tool_response": {"stdout": "ok"}, "duration_ms": 1}),
            ),
            base + 5 * MS,
        );
        assert_eq!(out.spans.len(), 1);
        let tool = &out.spans[0];
        assert_eq!(tool.name, "execute_tool Bash");
        assert_eq!(tool.trace_id, turn_trace);
        assert_eq!(tool.parent_span_id.as_deref(), Some(turn_span_id.as_str()));
        assert_eq!(tool.start_ns, base + 2 * MS, "start comes from PreToolUse");
        assert_eq!(attr(tool, "gen_ai.tool.call.id"), Some(&json!("toolu_1")));
        assert_eq!(
            attr(tool, "gen_ai.tool.call.result"),
            Some(&json!({"stdout": "ok"}))
        );
        assert_eq!(out.log.span_id.as_deref(), Some(tool.span_id.as_str()));

        apply(
            &mut st,
            &ev(
                Agent::ClaudeCode,
                json!({"hook_event_name": "SubagentStart", "session_id": s, "agent_id": "a1", "agent_type": "Explore"}),
            ),
            base + 6 * MS,
        );
        let out = apply(
            &mut st,
            &ev(
                Agent::ClaudeCode,
                json!({"hook_event_name": "PostToolUse", "session_id": s, "agent_id": "a1", "agent_type": "Explore", "tool_name": "Read", "tool_use_id": "toolu_2", "duration_ms": 2}),
            ),
            base + 8 * MS,
        );
        let inner = &out.spans[0];
        let out = apply(
            &mut st,
            &ev(
                Agent::ClaudeCode,
                json!({"hook_event_name": "SubagentStop", "session_id": s, "agent_id": "a1", "agent_type": "Explore", "last_assistant_message": "found it"}),
            ),
            base + 9 * MS,
        );
        let sub = &out.spans[0];
        assert_eq!(sub.name, "invoke_agent Explore");
        assert_eq!(inner.parent_span_id.as_deref(), Some(sub.span_id.as_str()));
        assert_eq!(sub.parent_span_id.as_deref(), Some(turn_span_id.as_str()));
        assert_eq!(sub.start_ns, base + 6 * MS);
        assert_eq!(
            inner.start_ns,
            base + 6 * MS,
            "start from duration_ms when PreToolUse is missing"
        );

        let out = apply(
            &mut st,
            &ev(
                Agent::ClaudeCode,
                json!({"hook_event_name": "Stop", "session_id": s, "last_assistant_message": "done"}),
            ),
            base + 10 * MS,
        );
        let turn = &out.spans[0];
        assert_eq!(turn.name, "invoke_agent claude-code");
        assert_eq!(turn.span_id, turn_span_id);
        assert!(turn.parent_span_id.is_none());
        assert_eq!(turn.start_ns, base + MS);
        assert_eq!(turn.end_ns, base + 10 * MS);
        assert_eq!(
            attr(turn, "gen_ai.request.model"),
            Some(&json!("claude-sonnet-4-5"))
        );
        assert_eq!(
            attr(turn, "gen_ai.input.messages").unwrap()[0]["parts"][0]["content"],
            "fix the test"
        );
        assert_eq!(
            attr(turn, "gen_ai.output.messages").unwrap()[0]["parts"][0]["content"],
            "done"
        );
        assert_eq!(attr(turn, "qulight.turn.index"), Some(&json!(1)));
        assert!(st.turn.is_none());

        let out = apply(
            &mut st,
            &ev(
                Agent::ClaudeCode,
                json!({"hook_event_name": "SessionEnd", "session_id": s, "reason": "other"}),
            ),
            base + 11 * MS,
        );
        assert!(out.session_over);
        assert!(out.spans.is_empty());
    }

    #[test]
    fn new_prompt_closes_an_unfinished_turn() {
        let mut st = State::default();
        apply(
            &mut st,
            &ev(
                Agent::Gemini,
                json!({"hook_event_name": "BeforeAgent", "session_id": "g", "prompt": "one"}),
            ),
            10,
        );
        let out = apply(
            &mut st,
            &ev(
                Agent::Gemini,
                json!({"hook_event_name": "BeforeAgent", "session_id": "g", "prompt": "two"}),
            ),
            20,
        );
        assert_eq!(out.spans.len(), 1);
        assert_eq!(
            attr(&out.spans[0], "qulight.turn.incomplete"),
            Some(&json!(true))
        );
        assert_eq!(st.turn.as_ref().unwrap().index, 2);
    }

    #[test]
    fn codex_turn_id_groups_events_and_model_usage() {
        let mut st = State::default();
        let e = |raw: Value| ev(Agent::Codex, raw);
        apply(
            &mut st,
            &e(
                json!({"hook_event_name": "UserPromptSubmit", "session_id": "c", "turn_id": "t1", "prompt": "hi", "model": "gpt-5"}),
            ),
            100,
        );
        apply(
            &mut st,
            &e(
                json!({"hook_event_name": "PreModelRequest", "session_id": "c", "turn_id": "t1", "model": "gpt-5"}),
            ),
            110,
        );
        let out = apply(
            &mut st,
            &e(
                json!({"hook_event_name": "PostModelRequest", "session_id": "c", "turn_id": "t1", "model": "gpt-5", "status": "completed", "error": null, "token_usage": {"input_tokens": 1200, "cached_input_tokens": 1000, "output_tokens": 40, "reasoning_output_tokens": 12}}),
            ),
            150,
        );
        let chat = &out.spans[0];
        assert_eq!(chat.name, "chat gpt-5");
        assert_eq!(chat.kind, SPAN_KIND_CLIENT);
        assert_eq!(chat.start_ns, 110);
        assert!(chat.error.is_none());
        assert_eq!(attr(chat, "gen_ai.usage.input_tokens"), Some(&json!(1200)));
        assert_eq!(
            attr(chat, "gen_ai.usage.cache_read.input_tokens"),
            Some(&json!(1000))
        );
        assert_eq!(
            attr(chat, "gen_ai.usage.reasoning.output_tokens"),
            Some(&json!(12))
        );

        // Stop for a different turn id: the old turn closes as incomplete, a new one opens.
        let out = apply(
            &mut st,
            &e(
                json!({"hook_event_name": "Stop", "session_id": "c", "turn_id": "t2", "last_assistant_message": "ok"}),
            ),
            200,
        );
        assert_eq!(out.spans.len(), 2);
        assert_eq!(attr(&out.spans[0], "qulight.turn.id"), Some(&json!("t1")));
        assert_eq!(
            attr(&out.spans[0], "qulight.turn.incomplete"),
            Some(&json!(true))
        );
        assert_eq!(attr(&out.spans[1], "qulight.turn.id"), Some(&json!("t2")));
    }

    #[test]
    fn cursor_subagent_stop_without_id_matches_by_type() {
        let mut st = State::default();
        let e = |raw: Value| ev(Agent::Cursor, raw);
        apply(
            &mut st,
            &e(
                json!({"hook_event_name": "beforeSubmitPrompt", "conversation_id": "cv", "generation_id": "g1", "prompt": "go"}),
            ),
            10,
        );
        apply(
            &mut st,
            &e(
                json!({"hook_event_name": "subagentStart", "conversation_id": "cv", "generation_id": "g1", "subagent_id": "sa1", "subagent_type": "explore", "tool_call_id": "tc9"}),
            ),
            20,
        );
        let out = apply(
            &mut st,
            &e(
                json!({"hook_event_name": "subagentStop", "conversation_id": "cv", "generation_id": "g1", "subagent_type": "explore", "status": "completed", "summary": "ok", "duration_ms": 5}),
            ),
            40,
        );
        let sub = &out.spans[0];
        assert_eq!(sub.start_ns, 20);
        let trace = st.turn.as_ref().unwrap().trace_id.clone();
        assert_eq!(
            sub.parent_span_id,
            Some(span_id(&[&trace, "tool", "tc9"])),
            "parent is the spawning tool call"
        );
        assert!(st.agents.is_empty());
    }

    #[test]
    fn events_without_a_turn_use_the_session_trace() {
        let mut st = State::default();
        let out = apply(
            &mut st,
            &ev(
                Agent::Copilot,
                json!({"sessionId": "cp", "toolName": "bash", "toolResult": {"resultType": "failure", "textResultForLlm": "exit 1"}}),
            ),
            50,
        );
        let tool = &out.spans[0];
        assert!(tool.parent_span_id.is_none());
        assert_eq!(tool.trace_id, trace_id(&["copilot", "cp", "session"]));
        assert_eq!(tool.error.as_deref(), Some("failure"));
        assert_eq!(out.log.severity, SEVERITY_ERROR);
    }

    #[test]
    fn open_items_are_capped() {
        let mut st = State::default();
        for i in 0..(MAX_OPEN + 10) {
            apply(
                &mut st,
                &ev(
                    Agent::ClaudeCode,
                    json!({"hook_event_name": "PreToolUse", "session_id": "x", "tool_name": "Bash", "tool_use_id": format!("t{i}")}),
                ),
                1,
            );
        }
        assert_eq!(st.tools.len(), MAX_OPEN);
    }

    #[test]
    fn state_file_round_trip_and_lock() {
        let dir = std::env::temp_dir().join(format!("qulight-hook-state-{}", std::process::id()));
        let file = StateFile::open(&dir, Agent::ClaudeCode, "s").unwrap();
        let mut st = State::default();
        apply(
            &mut st,
            &ev(
                Agent::ClaudeCode,
                json!({"hook_event_name": "UserPromptSubmit", "session_id": "s", "prompt": "p"}),
            ),
            5,
        );
        file.save(&st).unwrap();
        assert_eq!(file.load(), st);
        // A second opener of the same session waits for the lock, then gives up.
        let started = Instant::now();
        assert!(StateFile::open(&dir, Agent::ClaudeCode, "s").is_none());
        assert!(started.elapsed() >= LOCK_WAIT);
        file.remove();
        drop(file);
        assert!(StateFile::open(&dir, Agent::ClaudeCode, "s").is_some());
        fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod reopen_tests {
    #![allow(clippy::unwrap_used, reason = "test code fails loudly")]

    use serde_json::{Value, json};

    use super::*;
    use crate::event::parse;

    fn claude(raw: Value) -> HookEvent {
        parse(Agent::ClaudeCode, None, raw)
    }

    fn turn_spans(out: &Output) -> Vec<&Span> {
        out.spans
            .iter()
            .filter(|s| s.name.starts_with("invoke_agent"))
            .collect()
    }

    #[test]
    fn events_after_the_end_of_a_turn_reopen_it() {
        let mut st = State::default();
        let p = |name: &str| json!({"hook_event_name": name, "session_id": "s", "prompt_id": "p1"});
        let mut prompt = p("UserPromptSubmit");
        prompt["prompt"] = json!("fix the test");
        apply(&mut st, &claude(prompt), 1_000);
        let first = apply(&mut st, &claude(p("Stop")), 2_000);
        let first = turn_spans(&first)[0].clone();
        // A Stop hook blocked: the agent goes on under the same prompt id.
        let mut tool = p("PreToolUse");
        tool["tool_name"] = json!("Bash");
        tool["tool_use_id"] = json!("toolu_2");
        let reopened = apply(&mut st, &claude(tool.clone()), 3_000);
        assert!(turn_spans(&reopened).is_empty());
        tool["hook_event_name"] = json!("PostToolUse");
        apply(&mut st, &claude(tool), 4_000);
        let mut stop = p("Stop");
        stop["stop_hook_active"] = json!(true);
        let second = apply(&mut st, &claude(stop), 5_000);
        let second = turn_spans(&second)[0].clone();
        assert_eq!(second.span_id, first.span_id);
        assert_eq!(second.start_ns, first.start_ns);
        assert_eq!(
            second.attrs.get("qulight.turn.index"),
            first.attrs.get("qulight.turn.index")
        );
        assert_eq!(
            second.attrs.get("gen_ai.input.messages"),
            first.attrs.get("gen_ai.input.messages")
        );
    }
}
