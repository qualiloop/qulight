//! Hook payloads from each coding agent, read into one common event shape.
//!
//! Keys come from each agent's hook docs, as collected in the AI telemetry sources survey
//! (part 04, "coding agents"). Parsing is lenient: a missing or oddly typed key never fails,
//! it only leaves a field empty, and the raw payload is always kept.

use std::fmt;

use serde_json::Value;

/// A coding agent that `qulight hook` understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Agent {
    /// Anthropic Claude Code.
    ClaudeCode,
    /// Codex CLI.
    Codex,
    /// Google Gemini CLI.
    Gemini,
    /// Cursor (docs now also branded "Grok Build").
    Cursor,
    /// GitHub Copilot (CLI, cloud agent, VS Code agent hooks).
    Copilot,
    /// Cline.
    Cline,
    /// `OpenCode`, through the small plugin that `qulight hook install opencode` writes.
    OpenCode,
}

impl Agent {
    /// Every supported agent, in the order help text lists them.
    pub const ALL: [Self; 7] = [
        Self::ClaudeCode,
        Self::Codex,
        Self::Gemini,
        Self::Cursor,
        Self::Copilot,
        Self::Cline,
        Self::OpenCode,
    ];

    /// Reads an agent name as typed on the command line.
    #[must_use]
    pub fn from_arg(name: &str) -> Option<Self> {
        Some(match name.to_ascii_lowercase().as_str() {
            "claude-code" | "claude" | "claudecode" => Self::ClaudeCode,
            "codex" | "codex-cli" => Self::Codex,
            "gemini" | "gemini-cli" => Self::Gemini,
            "cursor" => Self::Cursor,
            "copilot" | "github-copilot" => Self::Copilot,
            "cline" => Self::Cline,
            "opencode" => Self::OpenCode,
            _ => return None,
        })
    }

    /// The canonical command-line name, used in the hook commands that `install` writes.
    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::Gemini => "gemini",
            Self::Cursor => "cursor",
            Self::Copilot => "copilot",
            Self::Cline => "cline",
            Self::OpenCode => "opencode",
        }
    }

    /// `service.name` and `gen_ai.agent.name` for the agent, matching what the agent uses
    /// in its own OpenTelemetry export where it has one.
    #[must_use]
    pub fn service_name(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::Gemini => "gemini-cli",
            Self::Cursor => "cursor",
            Self::Copilot => "github-copilot",
            Self::Cline => "cline",
            Self::OpenCode => "opencode",
        }
    }
}

impl fmt::Display for Agent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

/// What a hook event means for the trace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    SessionStart,
    SessionEnd,
    /// The user sent a prompt: a turn starts.
    Prompt,
    /// The agent's answer text, before the turn ends (Cursor `afterAgentResponse`).
    Response,
    /// The turn ended (Claude `Stop`, Gemini `AfterAgent`, Cursor `stop`, ...).
    TurnEnd,
    ToolStart,
    ToolEnd,
    /// A sub-agent started.
    AgentStart,
    /// A sub-agent finished.
    AgentEnd,
    /// A model request started.
    ModelStart,
    /// A model request finished.
    ModelEnd,
    /// Anything else: kept as a log record only.
    Other,
}

impl Kind {
    /// The short name used in the `qulight.hook.*` event names.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::SessionStart => "session_start",
            Self::SessionEnd => "session_end",
            Self::Prompt => "user_prompt",
            Self::Response => "assistant_response",
            Self::TurnEnd => "turn_end",
            Self::ToolStart => "tool_start",
            Self::ToolEnd => "tool_end",
            Self::AgentStart => "subagent_start",
            Self::AgentEnd => "subagent_end",
            Self::ModelStart => "model_request_start",
            Self::ModelEnd => "model_request_end",
            Self::Other => "other",
        }
    }
}

/// Token counts, where a hook reports them (few do).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Usage {
    pub(crate) input: Option<u64>,
    pub(crate) output: Option<u64>,
    pub(crate) cache_read: Option<u64>,
    pub(crate) cache_write: Option<u64>,
    pub(crate) reasoning: Option<u64>,
    pub(crate) total: Option<u64>,
}

/// One hook event in the common shape.
#[derive(Debug, Clone)]
pub(crate) struct HookEvent {
    pub(crate) agent: Agent,
    /// The agent's own event name, for example `PostToolUse` or `afterAgentResponse`.
    pub(crate) native: String,
    pub(crate) kind: Kind,
    pub(crate) session_id: Option<String>,
    /// The agent's own turn id, where it has one (Codex `turn_id`, Claude `prompt_id`,
    /// Cursor `generation_id`).
    pub(crate) turn_key: Option<String>,
    /// The sub-agent this event belongs to (or that starts or stops).
    pub(crate) agent_id: Option<String>,
    pub(crate) agent_type: Option<String>,
    pub(crate) parent_agent_id: Option<String>,
    /// For a sub-agent start: the tool call that spawned it.
    pub(crate) parent_tool_call_id: Option<String>,
    pub(crate) tool_name: Option<String>,
    pub(crate) tool_call_id: Option<String>,
    pub(crate) tool_input: Option<Value>,
    pub(crate) tool_output: Option<Value>,
    /// Set when the event reports a failure.
    pub(crate) error: Option<String>,
    pub(crate) duration_ms: Option<u64>,
    pub(crate) prompt: Option<String>,
    pub(crate) response: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) usage: Usage,
    pub(crate) user_id: Option<String>,
    pub(crate) user_email: Option<String>,
    pub(crate) agent_version: Option<String>,
    pub(crate) cwd: Option<String>,
    pub(crate) transcript_path: Option<String>,
    pub(crate) raw: Value,
}

impl HookEvent {
    fn new(agent: Agent, native: &str, kind: Kind, raw: Value) -> Self {
        Self {
            agent,
            native: native.to_owned(),
            kind,
            session_id: None,
            turn_key: None,
            agent_id: None,
            agent_type: None,
            parent_agent_id: None,
            parent_tool_call_id: None,
            tool_name: None,
            tool_call_id: None,
            tool_input: None,
            tool_output: None,
            error: None,
            duration_ms: None,
            prompt: None,
            response: None,
            model: None,
            usage: Usage::default(),
            user_id: None,
            user_email: None,
            agent_version: None,
            cwd: None,
            transcript_path: None,
            raw,
        }
    }
}

// ---------------------------------------------------------------------------------------
// Lenient JSON accessors.

/// The value at a dotted path, for example `postToolUse.result`.
fn at<'a>(v: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(v, |cur, key| cur.get(key))
}

/// The first path that holds a non-empty string (numbers are turned into strings).
fn text(v: &Value, paths: &[&str]) -> Option<String> {
    paths.iter().find_map(|p| match at(v, p)? {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    })
}

/// The first path that holds a non-negative number (or a numeric string).
fn number(v: &Value, paths: &[&str]) -> Option<u64> {
    paths.iter().find_map(|p| match at(v, p)? {
        Value::Number(n) => n
            .as_u64()
            .or_else(|| n.as_f64().filter(|f| *f >= 0.0).map(float_to_u64)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    })
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "callers pass non-negative values; `as` saturates"
)]
fn float_to_u64(f: f64) -> u64 {
    f as u64
}

/// The first path that holds a value other than null.
fn value(v: &Value, paths: &[&str]) -> Option<Value> {
    paths
        .iter()
        .find_map(|p| at(v, p).filter(|x| !x.is_null()).cloned())
}

/// A tool argument or result that may arrive as a JSON string: parsed when it is JSON.
fn maybe_json(v: Value) -> Value {
    match &v {
        Value::String(s) if s.trim_start().starts_with(['{', '[']) => {
            serde_json::from_str(s).unwrap_or(v)
        }
        _ => v,
    }
}

/// An error that may be a string or an object with a `message`.
fn error_text(v: &Value, paths: &[&str]) -> Option<String> {
    paths.iter().find_map(|p| match at(v, p)? {
        Value::Null | Value::Bool(false) => None,
        Value::String(s) if s.is_empty() => None,
        Value::String(s) => Some(s.clone()),
        Value::Object(o) => o
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| Some(Value::Object(o.clone()).to_string())),
        other => Some(other.to_string()),
    })
}

/// Joins the text parts of a list of strings or `{text}` objects.
fn join_texts(v: &Value) -> Option<String> {
    let items = v.as_array()?;
    let parts: Vec<&str> = items
        .iter()
        .filter_map(|item| item.as_str().or_else(|| item.get("text")?.as_str()))
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n"))
}

/// Usage keys from Codex `token_usage` and other Chat Completions or Messages API style objects.
fn usage_from(v: &Value) -> Usage {
    Usage {
        input: number(v, &["input_tokens", "input", "prompt_tokens"]),
        output: number(v, &["output_tokens", "output", "completion_tokens"]),
        cache_read: number(
            v,
            &[
                "cached_input_tokens",
                "cache_read_input_tokens",
                "cache_read_tokens",
            ],
        ),
        cache_write: number(
            v,
            &[
                "cache_write_input_tokens",
                "cache_creation_input_tokens",
                "cache_write_tokens",
            ],
        ),
        reasoning: number(v, &["reasoning_output_tokens", "reasoning_tokens"]),
        total: number(v, &["total_tokens", "total"]),
    }
}

// ---------------------------------------------------------------------------------------
// Parsers.

/// Reads one hook payload. `event` overrides the event name (for agents whose payload does
/// not name its event, such as Copilot's default camelCase format).
pub(crate) fn parse(agent: Agent, event: Option<&str>, raw: Value) -> HookEvent {
    match agent {
        Agent::ClaudeCode | Agent::Codex => parse_claude_like(agent, event, raw),
        Agent::Gemini => parse_gemini(event, raw),
        Agent::Cursor => parse_cursor(event, raw),
        Agent::Copilot => {
            if raw.get("hook_event_name").is_some() {
                // VS Code compatible (PascalCase) format: same keys as Claude Code.
                parse_claude_like(agent, event, raw)
            } else {
                parse_copilot(event, raw)
            }
        }
        Agent::Cline => parse_cline(event, raw),
        Agent::OpenCode => parse_opencode(event, raw),
    }
}

/// Claude Code, Codex CLI and Copilot's VS Code format share most keys.
fn parse_claude_like(agent: Agent, event: Option<&str>, raw: Value) -> HookEvent {
    // Codex `notify` program: one JSON argument, only for finished turns.
    if raw.get("type").and_then(Value::as_str) == Some("agent-turn-complete") {
        let mut ev = HookEvent::new(agent, "agent-turn-complete", Kind::TurnEnd, Value::Null);
        ev.session_id = text(&raw, &["thread-id"]);
        ev.turn_key = text(&raw, &["turn-id"]);
        ev.prompt = raw.get("input-messages").and_then(join_texts);
        ev.response = text(&raw, &["last-assistant-message"]);
        ev.cwd = text(&raw, &["cwd"]);
        ev.raw = raw;
        return ev;
    }

    let native = event
        .map(str::to_owned)
        .or_else(|| text(&raw, &["hook_event_name"]))
        .unwrap_or_default();
    let kind = match native.as_str() {
        "SessionStart" => Kind::SessionStart,
        "SessionEnd" => Kind::SessionEnd,
        "UserPromptSubmit" => Kind::Prompt,
        "PreToolUse" => Kind::ToolStart,
        "PostToolUse" | "PostToolUseFailure" => Kind::ToolEnd,
        "SubagentStart" => Kind::AgentStart,
        "SubagentStop" => Kind::AgentEnd,
        "Stop" | "StopFailure" => Kind::TurnEnd,
        "PreModelRequest" => Kind::ModelStart,
        "PostModelRequest" => Kind::ModelEnd,
        _ => Kind::Other,
    };
    let mut ev = HookEvent::new(agent, &native, kind, Value::Null);
    ev.session_id = text(&raw, &["session_id", "sessionId"]);
    ev.turn_key = text(&raw, &["turn_id", "prompt_id"]);
    ev.agent_id = text(&raw, &["agent_id"]);
    ev.agent_type = text(&raw, &["agent_type"]);
    ev.parent_agent_id = text(&raw, &["parent_agent_id"]);
    ev.tool_name = text(&raw, &["tool_name"]);
    ev.tool_call_id = text(&raw, &["tool_use_id", "tool_call_id"]);
    ev.tool_input = value(&raw, &["tool_input"]).map(maybe_json);
    ev.tool_output = value(&raw, &["tool_response", "tool_result"]).map(maybe_json);
    ev.duration_ms = number(&raw, &["duration_ms"]);
    ev.prompt = text(&raw, &["prompt"]);
    ev.response = text(&raw, &["last_assistant_message"]);
    ev.model = text(&raw, &["model", "model.id", "model.display_name"]);
    ev.cwd = text(&raw, &["cwd"]);
    ev.transcript_path = text(&raw, &["transcript_path", "agent_transcript_path"]);
    ev.error = error_text(&raw, &["error"]);
    if native == "PostToolUseFailure" || native == "StopFailure" {
        ev.error.get_or_insert_with(|| "failed".to_owned());
    }
    if native == "PostModelRequest" {
        if let Some(status) = text(&raw, &["status"]).filter(|s| s != "completed") {
            ev.error.get_or_insert(status);
        }
        if let Some(usage) = raw.get("token_usage") {
            ev.usage = usage_from(usage);
        }
    }
    ev.raw = raw;
    ev
}

fn parse_gemini(event: Option<&str>, raw: Value) -> HookEvent {
    let native = event
        .map(str::to_owned)
        .or_else(|| text(&raw, &["hook_event_name"]))
        .unwrap_or_default();
    let kind = match native.as_str() {
        "SessionStart" => Kind::SessionStart,
        "SessionEnd" => Kind::SessionEnd,
        "BeforeAgent" => Kind::Prompt,
        "AfterAgent" => Kind::TurnEnd,
        "BeforeTool" => Kind::ToolStart,
        "AfterTool" => Kind::ToolEnd,
        "BeforeModel" => Kind::ModelStart,
        "AfterModel" => Kind::ModelEnd,
        _ => Kind::Other,
    };
    let mut ev = HookEvent::new(Agent::Gemini, &native, kind, Value::Null);
    ev.session_id = text(&raw, &["session_id"]);
    ev.cwd = text(&raw, &["cwd"]);
    ev.transcript_path = text(&raw, &["transcript_path"]);
    ev.prompt = text(&raw, &["prompt"]);
    ev.response = text(&raw, &["prompt_response"]);
    ev.tool_name = text(&raw, &["tool_name"]);
    ev.tool_input = value(&raw, &["tool_input"]);
    ev.tool_output = value(&raw, &["tool_response"]);
    ev.error = error_text(&raw, &["tool_response.error", "error"]);
    ev.model = text(&raw, &["llm_request.model", "model"]);
    if kind == Kind::ModelEnd {
        let usage = at(&raw, "llm_response.usageMetadata");
        if let Some(u) = usage {
            ev.usage = Usage {
                input: number(u, &["promptTokenCount"]),
                output: number(u, &["candidatesTokenCount"]),
                cache_read: number(u, &["cachedContentTokenCount"]),
                cache_write: None,
                reasoning: number(u, &["thoughtsTokenCount"]),
                total: number(u, &["totalTokenCount"]),
            };
        }
        ev.response = text(&raw, &["llm_response.text"]).or_else(|| {
            at(&raw, "llm_response.candidates")
                .and_then(Value::as_array)
                .and_then(|c| c.first())
                .and_then(|c| at(c, "content.parts"))
                .and_then(join_texts)
        });
    }
    ev.raw = raw;
    ev
}

fn parse_cursor(event: Option<&str>, raw: Value) -> HookEvent {
    let native = event
        .map(str::to_owned)
        .or_else(|| text(&raw, &["hook_event_name"]))
        .unwrap_or_default();
    let kind = match native.as_str() {
        "sessionStart" => Kind::SessionStart,
        "sessionEnd" => Kind::SessionEnd,
        "beforeSubmitPrompt" => Kind::Prompt,
        "afterAgentResponse" => Kind::Response,
        "stop" => Kind::TurnEnd,
        "preToolUse" => Kind::ToolStart,
        "postToolUse" | "postToolUseFailure" => Kind::ToolEnd,
        "subagentStart" => Kind::AgentStart,
        "subagentStop" => Kind::AgentEnd,
        _ => Kind::Other,
    };
    let mut ev = HookEvent::new(Agent::Cursor, &native, kind, Value::Null);
    ev.session_id = text(&raw, &["conversation_id", "session_id"]);
    ev.turn_key = text(&raw, &["generation_id"]);
    ev.model = text(&raw, &["model_id", "model"]);
    ev.user_email = text(&raw, &["user_email"]);
    ev.agent_version = text(&raw, &["cursor_version"]);
    ev.cwd = text(&raw, &["cwd"]).or_else(|| {
        raw.get("workspace_roots")
            .and_then(Value::as_array)
            .and_then(|r| r.first())
            .and_then(Value::as_str)
            .map(str::to_owned)
    });
    ev.transcript_path = text(&raw, &["transcript_path", "agent_transcript_path"]);
    ev.prompt = text(&raw, &["prompt"]);
    ev.tool_name = text(&raw, &["tool_name"]);
    ev.tool_call_id = text(&raw, &["tool_use_id"]);
    ev.tool_input = value(&raw, &["tool_input"]).map(maybe_json);
    ev.tool_output = value(&raw, &["tool_output"]).map(maybe_json);
    ev.duration_ms = number(&raw, &["duration", "duration_ms"]);
    ev.error = error_text(&raw, &["error_message"]);
    match native.as_str() {
        "postToolUseFailure" => {
            ev.error.get_or_insert_with(|| {
                text(&raw, &["failure_type"]).unwrap_or_else(|| "failed".to_owned())
            });
        }
        "afterAgentResponse" => ev.response = text(&raw, &["text"]),
        "subagentStart" | "subagentStop" => {
            ev.agent_id = text(&raw, &["subagent_id"]);
            ev.agent_type = text(&raw, &["subagent_type"]);
            ev.parent_tool_call_id = text(&raw, &["tool_call_id"]);
            ev.response = text(&raw, &["summary"]);
            if let Some(m) = text(&raw, &["subagent_model"]) {
                ev.model = Some(m);
            }
            if text(&raw, &["status"]).as_deref() == Some("error") {
                ev.error.get_or_insert_with(|| "error".to_owned());
            }
        }
        "stop" | "sessionEnd" => {
            let status = text(&raw, &["status", "final_status"]);
            if status.as_deref() == Some("error") {
                ev.error.get_or_insert_with(|| "error".to_owned());
            }
        }
        _ => {}
    }
    ev.raw = raw;
    ev
}

/// Copilot's default camelCase payload has no event name; the installed hook passes
/// `--event`, and this guesses from the keys when it is missing.
fn copilot_event_name(raw: &Value) -> &'static str {
    let has = |k: &str| raw.get(k).is_some_and(|v| !v.is_null());
    if has("toolResult") {
        "postToolUse"
    } else if has("toolName") && has("error") {
        "postToolUseFailure"
    } else if has("toolName") {
        "preToolUse"
    } else if has("prompt") {
        "userPromptSubmitted"
    } else if has("stopReason") && (has("agentId") || has("agentName")) {
        "subagentStop"
    } else if has("stopReason") {
        "agentStop"
    } else if has("agentName") {
        "subagentStart"
    } else if has("error") {
        "errorOccurred"
    } else if has("reason") {
        "sessionEnd"
    } else if has("source") {
        "sessionStart"
    } else {
        "unknown"
    }
}

fn parse_copilot(event: Option<&str>, raw: Value) -> HookEvent {
    let native = event.unwrap_or_else(|| copilot_event_name(&raw)).to_owned();
    let kind = match native.as_str() {
        "sessionStart" => Kind::SessionStart,
        "sessionEnd" => Kind::SessionEnd,
        "userPromptSubmitted" => Kind::Prompt,
        "agentStop" => Kind::TurnEnd,
        "preToolUse" => Kind::ToolStart,
        "postToolUse" | "postToolUseFailure" => Kind::ToolEnd,
        "subagentStart" => Kind::AgentStart,
        "subagentStop" => Kind::AgentEnd,
        _ => Kind::Other,
    };
    let mut ev = HookEvent::new(Agent::Copilot, &native, kind, Value::Null);
    ev.session_id = text(&raw, &["sessionId", "session_id"]);
    ev.cwd = text(&raw, &["cwd"]);
    ev.transcript_path = text(&raw, &["transcriptPath"]);
    ev.prompt = text(&raw, &["prompt"]);
    ev.tool_name = text(&raw, &["toolName"]);
    ev.tool_call_id = text(&raw, &["toolCallId", "toolUseId"]);
    ev.tool_input = value(&raw, &["toolArgs"]).map(maybe_json);
    ev.tool_output = value(&raw, &["toolResult"]).map(maybe_json);
    ev.agent_id = text(&raw, &["agentId"]);
    ev.agent_type = text(&raw, &["agentType", "agentName"]);
    ev.parent_agent_id = text(&raw, &["parentAgentId"]);
    ev.response = text(&raw, &["response"]);
    ev.error = error_text(&raw, &["error"]);
    if native == "subagentStart" && ev.agent_id.is_none() {
        ev.agent_id = text(&raw, &["agentName"]);
    }
    if native == "postToolUse" {
        let result = text(&raw, &["toolResult.resultType"]);
        if matches!(result.as_deref(), Some("failure" | "error" | "denied")) {
            ev.error.get_or_insert_with(|| result.unwrap_or_default());
        }
    }
    if native == "postToolUseFailure" {
        ev.error.get_or_insert_with(|| "failed".to_owned());
    }
    ev.raw = raw;
    ev
}

/// Cline hook file names (as installed) to the internal names in the payload's `hookName`.
fn cline_internal_name(name: &str) -> &str {
    match name {
        "TaskStart" => "agent_start",
        "TaskResume" => "agent_resume",
        "TaskCancel" => "agent_abort",
        "TaskComplete" => "agent_end",
        "TaskError" => "agent_error",
        "PreToolUse" => "tool_call",
        "PostToolUse" => "tool_result",
        "UserPromptSubmit" => "prompt_submit",
        "PreCompact" => "pre_compact",
        "SessionShutdown" => "session_shutdown",
        other => other,
    }
}

fn parse_cline(event: Option<&str>, raw: Value) -> HookEvent {
    let native = text(&raw, &["hookName"])
        .or_else(|| event.map(|e| cline_internal_name(e).to_owned()))
        .unwrap_or_default();
    let kind = match native.as_str() {
        "agent_start" | "agent_resume" => Kind::SessionStart,
        "session_shutdown" => Kind::SessionEnd,
        "prompt_submit" => Kind::Prompt,
        "agent_end" | "agent_error" | "agent_abort" => Kind::TurnEnd,
        "tool_call" => Kind::ToolStart,
        "tool_result" => Kind::ToolEnd,
        _ => Kind::Other,
    };
    let mut ev = HookEvent::new(Agent::Cline, &native, kind, Value::Null);
    ev.session_id = text(&raw, &["sessionContext.rootSessionId", "taskId"]);
    // Cline puts `agent_id` on every event, the main agent's too; only an agent with a
    // parent is a sub-agent.
    ev.parent_agent_id = text(&raw, &["parent_agent_id"]);
    if ev.parent_agent_id.is_some() {
        ev.agent_id = text(&raw, &["agent_id"]);
    }
    ev.user_id = text(&raw, &["userId"]);
    ev.agent_version = text(&raw, &["clineVersion"]);
    ev.cwd = raw
        .get("workspaceRoots")
        .and_then(Value::as_array)
        .and_then(|r| r.first())
        .and_then(Value::as_str)
        .map(str::to_owned);
    ev.model = text(&raw, &["taskStart.taskMetadata.model", "model"]);
    ev.prompt = text(&raw, &["userPromptSubmit.prompt"]);
    ev.tool_name = text(
        &raw,
        &[
            "tool_call.name",
            "postToolUse.toolName",
            "preToolUse.toolName",
            "tool_result.name",
        ],
    );
    ev.tool_call_id = text(
        &raw,
        &["tool_call.id", "tool_result.id", "tool_result.tool_call_id"],
    );
    ev.tool_input = value(
        &raw,
        &[
            "tool_call.input",
            "preToolUse.parameters",
            "postToolUse.parameters",
        ],
    );
    ev.tool_output = value(&raw, &["postToolUse.result", "tool_result.output"]);
    ev.duration_ms = number(&raw, &["postToolUse.executionTimeMs"]);
    ev.error = error_text(&raw, &["error"]);
    if native == "tool_result"
        && at(&raw, "postToolUse.success").and_then(Value::as_bool) == Some(false)
    {
        ev.error.get_or_insert_with(|| "failed".to_owned());
    }
    if native == "pre_compact" {
        ev.usage = Usage {
            input: number(&raw, &["preCompact.tokensIn"]),
            output: number(&raw, &["preCompact.tokensOut"]),
            cache_read: number(&raw, &["preCompact.tokensInCache"]),
            cache_write: number(&raw, &["preCompact.tokensOutCache"]),
            reasoning: None,
            total: None,
        };
    }
    ev.raw = raw;
    ev
}

/// The payload the `OpenCode` plugin (written by `install`) sends. Its shape is ours.
fn parse_opencode(event: Option<&str>, raw: Value) -> HookEvent {
    let native = event
        .map(str::to_owned)
        .or_else(|| text(&raw, &["event"]))
        .unwrap_or_default();
    let kind = match native.as_str() {
        "session.created" => Kind::SessionStart,
        "session.deleted" => Kind::SessionEnd,
        "prompt" | "chat.message" => Kind::Prompt,
        "session.idle" | "session.error" => Kind::TurnEnd,
        "tool.execute.before" => Kind::ToolStart,
        "tool.execute.after" => Kind::ToolEnd,
        _ => Kind::Other,
    };
    let mut ev = HookEvent::new(Agent::OpenCode, &native, kind, Value::Null);
    ev.session_id = text(&raw, &["session_id"]);
    ev.tool_name = text(&raw, &["tool"]);
    ev.tool_call_id = text(&raw, &["call_id"]);
    ev.tool_input = value(&raw, &["args"]);
    ev.tool_output = value(&raw, &["output"]);
    ev.prompt = text(&raw, &["prompt"]);
    ev.response = text(&raw, &["response"]);
    ev.model = text(&raw, &["model"]);
    ev.agent_type = text(&raw, &["agent"]);
    ev.cwd = text(&raw, &["cwd"]);
    ev.error = error_text(&raw, &["error"]);
    if native == "session.error" {
        ev.error.get_or_insert_with(|| "error".to_owned());
    }
    ev.raw = raw;
    ev
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn agent_names_round_trip() {
        for agent in Agent::ALL {
            assert_eq!(Agent::from_arg(agent.id()), Some(agent));
        }
        assert_eq!(Agent::from_arg("Claude"), Some(Agent::ClaudeCode));
        assert_eq!(Agent::from_arg("gemini-cli"), Some(Agent::Gemini));
        assert_eq!(Agent::from_arg("vim"), None);
    }

    #[test]
    fn lenient_accessors() {
        let v = json!({"a": {"b": "7"}, "n": 3.0, "s": "", "e": {"message": "bad"}});
        assert_eq!(number(&v, &["a.b"]), Some(7));
        assert_eq!(number(&v, &["n"]), Some(3));
        assert_eq!(text(&v, &["s", "a.b"]), Some("7".to_owned()));
        assert_eq!(error_text(&v, &["e"]), Some("bad".to_owned()));
        assert_eq!(maybe_json(json!("{\"x\":1}")), json!({"x": 1}));
        assert_eq!(maybe_json(json!("{not json")), json!("{not json"));
    }

    #[test]
    fn copilot_event_guessing() {
        assert_eq!(
            copilot_event_name(&json!({"toolName": "bash", "toolArgs": "{}"})),
            "preToolUse"
        );
        assert_eq!(
            copilot_event_name(&json!({"toolName": "bash", "toolResult": {}})),
            "postToolUse"
        );
        assert_eq!(
            copilot_event_name(&json!({"prompt": "hi"})),
            "userPromptSubmitted"
        );
        assert_eq!(
            copilot_event_name(&json!({"stopReason": "end_turn"})),
            "agentStop"
        );
        assert_eq!(copilot_event_name(&json!({})), "unknown");
    }
}
