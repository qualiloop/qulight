//! Content limits applied before anything leaves the machine or reaches the state file:
//! long strings are cut, and with content capture off only structural fields are kept.

use serde_json::Value;

use crate::event::{Agent, HookEvent, Kind};

/// Cuts `s` to at most `max` bytes on a character boundary. Returns true when it cut.
fn cut_str(s: &mut String, max: usize) -> bool {
    if s.len() <= max {
        return false;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
    true
}

/// Cuts every string inside `v`. Returns true when anything was cut.
pub(crate) fn cut_value(v: &mut Value, max: usize) -> bool {
    match v {
        Value::String(s) => cut_str(s, max),
        Value::Array(items) => items
            .iter_mut()
            .fold(false, |acc, item| cut_value(item, max) | acc),
        Value::Object(map) => map
            .values_mut()
            .fold(false, |acc, item| cut_value(item, max) | acc),
        _ => false,
    }
}

/// Keys kept in the log body when content capture is off: event names, ids, names, model,
/// versions, status flags, timings, counts and token usage. Everything else is removed:
/// prompts, responses, tool input and output, error text, folders and file paths, e-mail
/// addresses, and any field an agent adds later. An allowlist, so a new field is never sent
/// by accident. Objects under a kept key are filtered the same way; lists are dropped.
const STRUCTURAL_KEYS: &[&str] = &[
    // Event names.
    "hook_event_name",
    "hookName",
    "event",
    // Ids.
    "id",
    "session_id",
    "sessionId",
    "rootSessionId",
    "conversation_id",
    "parent_conversation_id",
    "generation_id",
    "prompt_id",
    "turn_id",
    "turn",
    "agent_id",
    "subagent_id",
    "parent_agent_id",
    "tool_use_id",
    "tool_call_id",
    "call_id",
    "taskId",
    "userId",
    "user_id",
    // Names, types and models.
    "agent",
    "agent_type",
    "subagent_type",
    "tool_name",
    "toolName",
    "tool",
    "name",
    "type",
    "resultType",
    "model",
    "model_id",
    "subagent_model",
    // Versions.
    "version",
    "cursor_version",
    "clineVersion",
    // Status and flags.
    "status",
    "final_status",
    "success",
    "stopReason",
    "finishReason",
    "stop_hook_active",
    "source",
    "permission_mode",
    "composer_mode",
    "is_background_agent",
    "is_interrupt",
    "is_parallel_worker",
    // Timings and counts.
    "timestamp",
    "duration",
    "duration_ms",
    "time_ms",
    "executionTimeMs",
    "iteration",
    "loop_count",
    "message_count",
    "tool_call_count",
    // Token usage.
    "usage",
    "token_usage",
    "usageMetadata",
    "input_tokens",
    "output_tokens",
    "total_tokens",
    "cached_input_tokens",
    "cache_read_input_tokens",
    "cache_creation_input_tokens",
    "cache_write_input_tokens",
    "reasoning_output_tokens",
    "promptTokenCount",
    "candidatesTokenCount",
    "cachedContentTokenCount",
    "thoughtsTokenCount",
    "totalTokenCount",
    // Containers whose structural children are kept.
    "preToolUse",
    "postToolUse",
    "tool_call",
    "taskStart",
    "taskComplete",
    "taskMetadata",
    "sessionContext",
    "llm_response",
];

/// Keeps only structural keys, at any depth. Lists are dropped: in hook payloads they hold
/// messages, attachments, file lists or folders.
fn keep_structure(v: &mut Value) {
    match v {
        Value::Object(map) => {
            map.retain(|k, v| STRUCTURAL_KEYS.contains(&k.as_str()) && !v.is_array());
            map.values_mut().for_each(keep_structure);
        }
        Value::Array(_) => *v = Value::Null,
        _ => {}
    }
}

/// Error text stands in for this when content capture is off: the failure is still
/// reported, its text (which can quote commands, output or file contents) is not.
pub(crate) const ERROR_REDACTED: &str = "error (text not sent: content capture is off)";

/// What `prepare` changed, reported on the log record.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Prepared {
    pub(crate) truncated: bool,
    pub(crate) redacted: bool,
}

/// Applies the content settings to an event in place.
pub(crate) fn prepare(ev: &mut HookEvent, capture_content: bool, max_bytes: usize) -> Prepared {
    // Gemini model hooks carry the whole request history on every call; the chat span
    // keeps the model and usage, the log body does not need the history again.
    if ev.agent == Agent::Gemini
        && matches!(ev.kind, Kind::ModelStart | Kind::ModelEnd)
        && let Some(map) = ev.raw.as_object_mut()
    {
        map.remove("llm_request");
    }

    if !capture_content {
        keep_structure(&mut ev.raw);
        ev.prompt = None;
        ev.response = None;
        ev.tool_input = None;
        ev.tool_output = None;
        ev.user_email = None;
        ev.cwd = None;
        ev.transcript_path = None;
        if ev.error.is_some() {
            ev.error = Some(ERROR_REDACTED.to_owned());
        }
        return Prepared {
            truncated: false,
            redacted: true,
        };
    }

    let mut truncated = cut_value(&mut ev.raw, max_bytes);
    for text in [&mut ev.prompt, &mut ev.response].into_iter().flatten() {
        truncated |= cut_str(text, max_bytes);
    }
    for value in [&mut ev.tool_input, &mut ev.tool_output]
        .into_iter()
        .flatten()
    {
        truncated |= cut_value(value, max_bytes);
    }
    Prepared {
        truncated,
        redacted: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::parse;
    use serde_json::json;

    #[test]
    fn cuts_on_char_boundary() {
        let mut s = "aé".repeat(10);
        assert!(cut_str(&mut s, 4));
        assert_eq!(s, "aéa");
    }

    #[test]
    fn redacts_content_when_off() {
        let mut ev = parse(
            Agent::ClaudeCode,
            None,
            json!({"hook_event_name": "PostToolUse", "session_id": "s", "tool_name": "Bash",
                   "tool_input": {"command": "cat .env"}, "tool_response": {"stdout": "SECRET"},
                   "nested": {"prompt": "x", "keep": 1}}),
        );
        let p = prepare(&mut ev, false, 1024);
        assert!(p.redacted);
        assert!(ev.tool_input.is_none() && ev.tool_output.is_none());
        let body = ev.raw.to_string();
        assert!(!body.contains("SECRET") && !body.contains(".env"));
        assert!(ev.raw.get("nested").is_none());
        assert_eq!(ev.raw["tool_name"], "Bash");
    }

    #[test]
    fn capture_off_keeps_only_structural_fields() {
        let mut ev = parse(
            Agent::ClaudeCode,
            None,
            json!({"hook_event_name": "PostToolUseFailure", "session_id": "s", "tool_name": "Bash",
                   "tool_use_id": "t1", "cwd": "/home/alice/secret-project",
                   "transcript_path": "/home/alice/.claude/x.jsonl",
                   "error": "cat: /etc/shadow: Permission denied",
                   "workspace_roots": ["/home/alice"],
                   "some_future_field": "anything",
                   "token_usage": {"input_tokens": 5, "note": "x"},
                   "postToolUse": {"toolName": "edit", "result": "diff", "success": false}}),
        );
        assert!(ev.error.is_some() && ev.cwd.is_some());
        prepare(&mut ev, false, 1024);
        assert_eq!(
            ev.raw,
            json!({"hook_event_name": "PostToolUseFailure", "session_id": "s",
                   "tool_name": "Bash", "tool_use_id": "t1",
                   "token_usage": {"input_tokens": 5},
                   "postToolUse": {"toolName": "edit", "success": false}})
        );
        assert_eq!(ev.error.as_deref(), Some(ERROR_REDACTED));
        assert!(ev.cwd.is_none() && ev.transcript_path.is_none() && ev.user_email.is_none());
    }

    #[test]
    fn truncates_long_content() {
        let long = "x".repeat(5000);
        let mut ev = parse(
            Agent::ClaudeCode,
            None,
            json!({"hook_event_name": "UserPromptSubmit", "session_id": "s", "prompt": long}),
        );
        let p = prepare(&mut ev, true, 1000);
        assert!(p.truncated);
        assert_eq!(ev.prompt.as_ref().unwrap().len(), 1000);
        assert_eq!(ev.raw["prompt"].as_str().unwrap().len(), 1000);
    }

    #[test]
    fn gemini_model_history_is_dropped_from_the_body() {
        let mut ev = parse(
            Agent::Gemini,
            None,
            json!({"hook_event_name": "BeforeModel", "session_id": "g",
                   "llm_request": {"model": "gemini-2.5-pro", "messages": [{"role": "user"}]}}),
        );
        prepare(&mut ev, true, 1000);
        assert_eq!(ev.model.as_deref(), Some("gemini-2.5-pro"));
        assert!(ev.raw.get("llm_request").is_none());
    }
}
