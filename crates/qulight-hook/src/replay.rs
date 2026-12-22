//! Replaying saved hook payloads after the fact (`qulight import hook`).
//!
//! The same parsing and span building as a live hook run, but in one process, with the
//! event time taken from the saved record instead of the clock, and the per-session state
//! kept in memory instead of state files. Nothing is sent here: the caller gets the spans
//! and the log record of each payload.

use std::collections::HashMap;

use serde_json::Value;

use crate::content;
use crate::event::{self, Agent, Kind};
use crate::otlp::{LogRecord, Span};
use crate::tracker::{self, State};

/// What one replayed payload produced.
#[derive(Debug)]
pub struct Replayed {
    /// Spans the payload closed (turn, tool call, sub-agent, model request).
    pub spans: Vec<Span>,
    /// The log record for the payload itself, linked to its span.
    pub log: LogRecord,
    /// Session id the payload named, if any.
    pub session_id: Option<String>,
    /// Agent version the payload named, if any.
    pub agent_version: Option<String>,
}

/// Replays payloads in order, keeping each session's open turns and calls in memory.
#[derive(Debug, Default)]
pub struct Replay {
    states: HashMap<(Agent, String), State>,
    capture_content: bool,
    max_content_bytes: usize,
}

impl Replay {
    /// A replay with the content settings of `qulight hook` (see [`crate::Config`]).
    #[must_use]
    pub fn new(capture_content: bool, max_content_bytes: usize) -> Self {
        Self {
            states: HashMap::new(),
            capture_content,
            max_content_bytes,
        }
    }

    /// Applies one payload, as if the agent had run `qulight hook <agent> [--event NAME]`
    /// at `time_ns`.
    pub fn apply(
        &mut self,
        agent: Agent,
        event_name: Option<&str>,
        raw: Value,
        time_ns: u64,
    ) -> Replayed {
        let mut ev = event::parse(agent, event_name, raw);
        let prepared = content::prepare(&mut ev, self.capture_content, self.max_content_bytes);
        let session = ev
            .session_id
            .clone()
            .unwrap_or_else(|| "unknown".to_owned());
        let key = (agent, session);
        let state = self.states.entry(key.clone()).or_default();
        let mut output = tracker::apply(state, &ev, time_ns);
        if output.session_over || ev.kind == Kind::SessionEnd {
            self.states.remove(&key);
        }
        if prepared.truncated {
            output.log.attrs.bool("qulight.hook.truncated", true);
        }
        if prepared.redacted {
            output.log.attrs.bool("qulight.hook.content_redacted", true);
        }
        Replayed {
            spans: output.spans,
            log: output.log,
            session_id: ev.session_id,
            agent_version: ev.agent_version,
        }
    }
}

/// Gemini CLI hook event names that no other agent uses.
const GEMINI_EVENTS: &[&str] = &[
    "BeforeTool",
    "AfterTool",
    "BeforeAgent",
    "AfterAgent",
    "BeforeModel",
    "AfterModel",
    "BeforeToolSelection",
    "PreCompress",
];

/// Guesses which agent wrote a hook payload, from keys only that agent sends. Returns
/// `None` when nothing points away from the Claude Code shape (which Codex shares).
#[must_use]
pub fn detect_agent(raw: &Value) -> Option<Agent> {
    let has = |k: &str| raw.get(k).is_some_and(|v| !v.is_null());
    let text = |k: &str| raw.get(k).and_then(Value::as_str).unwrap_or_default();
    if has("clineVersion") || has("hookName") {
        return Some(Agent::Cline);
    }
    if has("cursor_version") || (has("conversation_id") && has("generation_id")) {
        return Some(Agent::Cursor);
    }
    if has("sessionId") {
        return Some(Agent::Copilot);
    }
    let path = text("transcript_path").replace('\\', "/");
    if GEMINI_EVENTS.contains(&text("hook_event_name")) || path.contains("/.gemini/") {
        return Some(Agent::Gemini);
    }
    if path.contains("/.codex/") || has("turn_id") {
        return Some(Agent::Codex);
    }
    if !has("hook_event_name") && has("event") && has("session_id") {
        return Some(Agent::OpenCode);
    }
    if has("hook_event_name") {
        return Some(Agent::ClaudeCode);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn detects_agents_from_their_keys() {
        let cases = [
            (
                json!({"clineVersion": "4", "hookName": "tool_call"}),
                Agent::Cline,
            ),
            (
                json!({"cursor_version": "3", "hook_event_name": "stop"}),
                Agent::Cursor,
            ),
            (
                json!({"sessionId": "a", "toolName": "bash"}),
                Agent::Copilot,
            ),
            (
                json!({"session_id": "s", "hook_event_name": "AfterTool"}),
                Agent::Gemini,
            ),
            (
                json!({"session_id": "s", "hook_event_name": "Stop", "turn_id": "1"}),
                Agent::Codex,
            ),
            (
                json!({"event": "session.created", "session_id": "s"}),
                Agent::OpenCode,
            ),
            (
                json!({"session_id": "s", "hook_event_name": "Stop"}),
                Agent::ClaudeCode,
            ),
        ];
        for (raw, agent) in cases {
            assert_eq!(detect_agent(&raw), Some(agent), "{raw}");
        }
        assert_eq!(detect_agent(&json!({"x": 1})), None);
    }

    #[test]
    fn replay_closes_spans_at_the_given_times() {
        let mut replay = Replay::new(true, 1024);
        let ms = 1_000_000;
        let base = 1_764_849_600_000 * ms;
        let lines = [
            json!({"session_id": "s1", "hook_event_name": "UserPromptSubmit", "prompt": "hi"}),
            json!({"session_id": "s1", "hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_use_id": "t1"}),
            json!({"session_id": "s1", "hook_event_name": "PostToolUse", "tool_name": "Bash", "tool_use_id": "t1"}),
            json!({"session_id": "s1", "hook_event_name": "Stop"}),
        ];
        let mut spans = Vec::new();
        for (i, raw) in lines.into_iter().enumerate() {
            let out = replay.apply(Agent::ClaudeCode, None, raw, base + i as u64 * 100 * ms);
            assert_eq!(out.log.time_ns, base + i as u64 * 100 * ms);
            spans.extend(out.spans);
        }
        let tool = spans.iter().find(|s| s.name == "execute_tool Bash");
        let turn = spans.iter().find(|s| s.name.starts_with("invoke_agent"));
        let (Some(tool), Some(turn)) = (tool, turn) else {
            unreachable!("spans: {spans:?}");
        };
        assert_eq!(
            (tool.start_ns, tool.end_ns),
            (base + 100 * ms, base + 200 * ms)
        );
        assert_eq!((turn.start_ns, turn.end_ns), (base, base + 300 * ms));
        assert_eq!(tool.parent_span_id.as_ref(), Some(&turn.span_id));
    }
}
