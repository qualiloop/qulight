//! What an importer produces, and the helpers every importer builds spans with.
//!
//! Spans follow the OpenTelemetry `gen_ai` conventions in the same shape as `qulight hook`:
//!
//! ```text
//! invoke_agent <agent>          one trace per turn (gen_ai.conversation.id = session)
//! ├── chat <model>              one model request, with usage and the new messages
//! ├── execute_tool <tool>
//! └── invoke_agent <sub-agent>  where the files link one
//! ```
//!
//! Ids are derived from the session and the record ids in the file, so importing the same
//! file twice gives the same ids.

use qulight_hook::otlp::{
    Attrs, LogRecord, SPAN_KIND_CLIENT, SPAN_KIND_INTERNAL, Span, span_id, trace_id,
};
use serde_json::{Value, json};

/// One piece of an import that is sent and recorded as a whole: usually one span.
#[derive(Debug, Default)]
pub(crate) struct Unit {
    /// Stable across runs and unique within the source: the ledger records it once sent.
    pub(crate) key: String,
    pub(crate) spans: Vec<Span>,
    pub(crate) logs: Vec<LogRecord>,
}

/// Everything read from one session (or one file, where files have no sessions).
#[derive(Debug, Default)]
pub(crate) struct Batch {
    /// Resource attributes for every span and record in the batch.
    pub(crate) resource: Attrs,
    pub(crate) units: Vec<Unit>,
    /// Lines or records that could not be read or have an unknown shape.
    pub(crate) unknown: usize,
    /// Items left out because they look unfinished (the agent may still be writing).
    pub(crate) open: usize,
}

/// Settings every importer follows.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Ctx {
    /// Send prompts, responses and tool input and output.
    pub(crate) capture_content: bool,
    /// Longest string kept in content, in bytes.
    pub(crate) max_content_bytes: usize,
    /// Treat unfinished turns and calls at the end of a file as finished (the file is
    /// old enough, or the user asked with `--all`).
    pub(crate) settled: bool,
}

impl Ctx {
    /// Content as it may be sent: `None` with capture off, strings cut to the limit.
    pub(crate) fn content(&self, mut v: Value) -> Option<Value> {
        if !self.capture_content || v.is_null() {
            return None;
        }
        qulight_hook::limit_strings(&mut v, self.max_content_bytes);
        Some(v)
    }
}

/// Resource attributes for an imported batch.
pub(crate) fn resource(service: &str, source: &str, best_effort: bool) -> Attrs {
    let mut a = Attrs::new();
    a.str("service.name", Some(service))
        .str("telemetry.sdk.name", Some("qulight-import"))
        .str("telemetry.sdk.version", Some(crate::VERSION))
        .str("telemetry.sdk.language", Some("rust"))
        .str("qulight.source", Some("import"))
        .str("qulight.import.format", Some(source));
    if best_effort {
        a.bool("qulight.import.best_effort", true);
    }
    a
}

/// Token counts as the source reports them. Each importer sends them in the convention
/// the normaliser expects for its `service.name`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Tokens {
    pub(crate) input: Option<u64>,
    pub(crate) output: Option<u64>,
    pub(crate) cache_read: Option<u64>,
    pub(crate) cache_write: Option<u64>,
    pub(crate) reasoning: Option<u64>,
}

impl Tokens {
    pub(crate) fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    pub(crate) fn write(&self, a: &mut Attrs) {
        a.int("gen_ai.usage.input_tokens", self.input)
            .int("gen_ai.usage.output_tokens", self.output)
            .int("gen_ai.usage.cache_read.input_tokens", self.cache_read)
            .int("gen_ai.usage.cache_write.input_tokens", self.cache_write)
            .int("gen_ai.usage.reasoning.output_tokens", self.reasoning);
    }
}

/// Reads a non-negative integer from JSON (numbers or numeric strings).
pub(crate) fn uint(v: Option<&Value>) -> Option<u64> {
    match v? {
        Value::Number(n) => n.as_u64().or_else(|| {
            n.as_f64()
                .filter(|f| f.is_finite() && *f >= 0.0)
                .map(float_to_u64)
        }),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "token counts are small non-negative numbers"
)]
fn float_to_u64(f: f64) -> u64 {
    f.round() as u64
}

/// Reads a number from JSON (numbers or numeric strings).
pub(crate) fn float(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
    .filter(|f| f.is_finite())
}

/// A string from JSON, when present and not empty.
pub(crate) fn text(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

// ---------------------------------------------------------------------------------------
// Messages, in the structured `gen_ai.input.messages` / `gen_ai.output.messages` shape.

pub(crate) fn text_part(content: &str) -> Value {
    json!({ "type": "text", "content": content })
}

pub(crate) fn reasoning_part(content: &str) -> Value {
    json!({ "type": "reasoning", "content": content })
}

pub(crate) fn tool_call_part(id: Option<&str>, name: &str, arguments: &Value) -> Value {
    json!({ "type": "tool_call", "id": id, "name": name, "arguments": arguments })
}

pub(crate) fn tool_response_part(id: Option<&str>, response: &Value) -> Value {
    json!({ "type": "tool_call_response", "id": id, "response": response })
}

pub(crate) fn message(role: &str, parts: Vec<Value>) -> Value {
    json!({ "role": role, "parts": Value::Array(parts) })
}

// ---------------------------------------------------------------------------------------
// Spans.

/// The ids of a session, derived from the source and session id.
#[derive(Debug, Clone)]
pub(crate) struct Ids {
    source: &'static str,
    session: String,
    /// Item ids are unique across sessions (API message ids, tool call ids), so ledger keys
    /// leave the session out: history copied into another session file is not sent twice.
    global_items: bool,
}

impl Ids {
    pub(crate) fn new(source: &'static str, session: &str) -> Self {
        Self {
            source,
            session: session.to_owned(),
            global_items: false,
        }
    }

    /// Ids whose ledger keys do not depend on the session (see `global_items`).
    pub(crate) fn with_global_items(mut self) -> Self {
        self.global_items = true;
        self
    }

    pub(crate) fn session(&self) -> &str {
        &self.session
    }

    /// A ledger key for an item of this session.
    pub(crate) fn key(&self, item: &str) -> String {
        if self.global_items {
            format!("{}|{item}", self.source)
        } else {
            format!("{}|{}|{item}", self.source, self.session)
        }
    }

    /// A trace id for a scope of this session (a turn, a sub-agent run).
    pub(crate) fn trace(&self, scope: &str) -> String {
        trace_id(&["qulight-import", self.source, &self.session, scope])
    }

    /// A span id for an item in a trace.
    pub(crate) fn span(trace: &str, item: &str) -> String {
        span_id(&[trace, item])
    }
}

/// A span under construction, with the attributes every imported span carries.
pub(crate) struct SpanBuilder {
    span: Span,
}

impl SpanBuilder {
    fn new(operation: &str, name: String, kind: u8, session: &str) -> Self {
        let mut attrs = Attrs::new();
        attrs
            .str("gen_ai.operation.name", Some(operation))
            .str("gen_ai.conversation.id", Some(session));
        Self {
            span: Span {
                trace_id: String::new(),
                span_id: String::new(),
                parent_span_id: None,
                name,
                kind,
                start_ns: 0,
                end_ns: 0,
                attrs,
                error: None,
            },
        }
    }

    /// An `invoke_agent` span: a turn or a sub-agent run.
    pub(crate) fn agent(agent_name: &str, session: &str) -> Self {
        let mut b = Self::new(
            "invoke_agent",
            format!("invoke_agent {agent_name}"),
            SPAN_KIND_INTERNAL,
            session,
        );
        b.span.attrs.str("gen_ai.agent.name", Some(agent_name));
        b
    }

    /// A `chat` span: one model request.
    pub(crate) fn chat(model: Option<&str>, session: &str) -> Self {
        let name = model.map_or_else(|| "chat".to_owned(), |m| format!("chat {m}"));
        let mut b = Self::new("chat", name, SPAN_KIND_CLIENT, session);
        b.span.attrs.str("gen_ai.request.model", model);
        b
    }

    /// An `execute_tool` span.
    pub(crate) fn tool(name: &str, call_id: Option<&str>, session: &str) -> Self {
        let mut b = Self::new(
            "execute_tool",
            format!("execute_tool {name}"),
            SPAN_KIND_INTERNAL,
            session,
        );
        let kind = if name.starts_with("mcp__") || name.starts_with("mcp_") {
            "extension"
        } else {
            "function"
        };
        b.span
            .attrs
            .str("gen_ai.tool.name", Some(name))
            .str("gen_ai.tool.call.id", call_id)
            .str("gen_ai.tool.type", Some(kind));
        b
    }

    pub(crate) fn ids(mut self, trace: &str, span: String, parent: Option<String>) -> Self {
        trace.clone_into(&mut self.span.trace_id);
        self.span.span_id = span;
        self.span.parent_span_id = parent;
        self
    }

    pub(crate) fn time(mut self, start_ns: u64, end_ns: u64) -> Self {
        self.span.start_ns = start_ns;
        self.span.end_ns = end_ns.max(start_ns);
        self
    }

    pub(crate) fn error(mut self, message: Option<String>) -> Self {
        if let Some(m) = message {
            self.span.attrs.str("error.type", Some("error"));
            self.span.error = Some(m);
        }
        self
    }

    pub(crate) fn attrs(&mut self) -> &mut Attrs {
        &mut self.span.attrs
    }

    pub(crate) fn done(self) -> Span {
        self.span
    }
}

/// A unit holding one span.
pub(crate) fn unit(key: String, span: Span) -> Unit {
    Unit {
        key,
        spans: vec![span],
        logs: Vec::new(),
    }
}

/// A tool call read from a file.
#[derive(Debug, Clone)]
pub(crate) struct ToolCall {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) input: Value,
    pub(crate) start: u64,
    /// When the result was recorded; `None` while the call has no result.
    pub(crate) end: Option<u64>,
    pub(crate) result: Value,
    pub(crate) error: Option<String>,
}

impl ToolCall {
    pub(crate) fn new(id: String, name: String, input: Value, start: u64) -> Self {
        Self {
            id,
            name,
            input,
            start,
            end: None,
            result: Value::Null,
            error: None,
        }
    }
}

/// Where a span sits: its trace and parent span.
#[derive(Debug, Clone)]
pub(crate) struct Place {
    pub(crate) trace: String,
    pub(crate) parent: Option<String>,
}

/// The unit for a tool call. A call with no result gets `fallback_end` and is marked
/// incomplete.
pub(crate) fn tool_unit(
    ids: &Ids,
    place: &Place,
    tool: &ToolCall,
    fallback_end: u64,
    ctx: &Ctx,
) -> Unit {
    let span = Ids::span(&place.trace, &format!("tool:{}", tool.id));
    let mut b = SpanBuilder::tool(&tool.name, Some(&tool.id), ids.session())
        .ids(&place.trace, span, place.parent.clone())
        .time(tool.start, tool.end.unwrap_or(fallback_end))
        .error(tool.error.clone());
    let a = b.attrs();
    a.value(
        "gen_ai.tool.call.arguments",
        ctx.content(tool.input.clone()),
    )
    .value("gen_ai.tool.call.result", ctx.content(tool.result.clone()));
    if tool.end.is_none() {
        a.bool("qulight.tool.incomplete", true);
    }
    unit(ids.key(&format!("tool:{}", tool.id)), b.done())
}

/// A short error message from a tool result.
pub(crate) fn error_text(v: &Value) -> String {
    let s = match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    };
    let s: String = s.chars().take(500).collect();
    if s.trim().is_empty() {
        "error".to_owned()
    } else {
        s
    }
}
