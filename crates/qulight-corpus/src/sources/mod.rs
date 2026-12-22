//! Source renderers: one logical session in, the exact payloads a source sends out.
//!
//! Each renderer models the source's attribute keys, span names and encoding.
//! The fixture notes identify assumptions about payloads that have not been verified.

#![allow(
    clippy::too_many_lines,
    clippy::too_many_arguments,
    clippy::many_single_char_names,
    clippy::format_push_string,
    reason = "each renderer builds one source's payloads in one readable pass"
)]

use base64::Engine as _;
use serde_json::{Map, Value as J, json};

use crate::emit::Bundle;
use crate::expected::{Caps, Expected};
use crate::model::{
    AgentRun, Guardrail, Handoff, LlmCall, Message, Msg, Op, Part, Role, Session, ToolDef, ToolExec,
};
use crate::otlp::build::{array, boolean, bytes, kv, kvlist, s};
use crate::otlp::{AnyValue, KeyValue, LogRecord, Span};
use crate::rng::fnv1a;

pub mod coding;
pub mod frameworks;
pub mod libraries;
pub mod otel;

/// Every source shape the corpus can render.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Source {
    /// OTel GenAI semconv genai v0.1.0: structured message attributes, `cache_write`, new metrics.
    OtelGenAi010,
    /// OTel GenAI core 1.37 to 1.41: JSON string messages, `cache_creation`, `gen_ai.client.token.usage`.
    OtelGenAi137,
    /// OTel GenAI core 1.28 to 1.36: per-message log events, `gen_ai.system`.
    OtelGenAi128,
    /// OTel GenAI core 1.26: `gen_ai.prompt` / `gen_ai.completion` span events, `prompt_tokens`.
    OtelGenAi126,
    /// genai v0.1.0 with `EVENT_ONLY`: content only on `gen_ai.client.inference.operation.details`.
    OtelGenAiEventOnly,
    /// OpenLLMetry 0.63 migrated package (OpenAI) with Traceloop workflow and task spans.
    OpenLlmetry,
    /// OpenLLMetry legacy package (Ollama, Cohere): flattened `gen_ai.prompt.{i}.*`.
    OpenLlmetryLegacy,
    /// OpenInference (Arize): flattened `llm.*` keys, `llm.cost.*`.
    OpenInference,
    /// OpenInference with `OPENINFERENCE_ENABLE_GENAI_SEMCONV=true`: both dialects on one span.
    OpenInferenceGenAi,
    /// Vercel AI SDK v7 `OpenTelemetry` integration (GenAI semconv spans plus one metric).
    VercelV7,
    /// Vercel AI SDK v5 `generateText` legacy `ai.*` spans (`promptTokens`).
    VercelV5,
    /// Vercel AI SDK v6 `streamText` legacy `ai.*` spans (`inputTokens`, `cacheWriteTokens`).
    VercelV6,
    /// Langfuse Python SDK v5.
    Langfuse,
    /// Logfire `instrument_anthropic` version 1 (`request_data` / `response_data`).
    LogfireV1,
    /// Logfire `instrument_anthropic` version 2 (GenAI attributes).
    LogfireV2,
    /// Pydantic AI 2.x (instrumentation version 5).
    PydanticAi,
    /// OpenAI Agents SDK native trace ingest JSON (not OTLP).
    OpenAiAgentsNative,
    /// OpenAI Agents SDK through the OpenInference processor.
    OpenAiAgentsOpenInference,
    /// LangGraph through the LangSmith SDK OTel exporter.
    LangSmith,
    /// CrewAI through OpenLLMetry.
    CrewAiOpenLlmetry,
    /// Google ADK telemetry schema v2 (default).
    AdkV2,
    /// Google ADK legacy schema v1.
    AdkV1,
    /// Microsoft Agent Framework (latest experimental semconv).
    AgentFramework,
    /// Strands Agents default (legacy span events).
    StrandsLegacy,
    /// Strands Agents with `gen_ai_latest_experimental` and span attributes.
    StrandsLatest,
    /// Mastra through `@mastra/otel-exporter`.
    Mastra,
    /// Claude Code logs and delta metrics with every content flag off.
    ClaudeCode,
    /// Claude Code with every content flag on and beta traces.
    ClaudeCodeFull,
    /// Claude Code hooks (stdin JSON) and the session transcript JSONL.
    ClaudeCodeHooks,
    /// Codex CLI logs, traces, metrics and a rollout file.
    Codex,
    /// Gemini CLI logs, traces and metrics (gRPC by default).
    GeminiCli,
    /// Cursor hooks.
    CursorHooks,
    /// Cursor Enterprise server-side OTLP push (protobuf logs and metrics).
    CursorEnterprise,
    /// GitHub Copilot Chat in VS Code.
    CopilotVsCode,
    /// GitHub Copilot CLI.
    CopilotCli,
    /// Cline OTel logs and metrics.
    ClineOtel,
    /// Cline and Roo Code task folder files.
    ClineTaskFiles,
    /// Aider history files and analytics JSONL.
    Aider,
    /// `OpenCode` v2 OTLP/HTTP JSON traces and logs.
    OpenCode,
}

impl Source {
    /// Every source.
    pub const ALL: [Self; 39] = [
        Self::OtelGenAi010,
        Self::OtelGenAi137,
        Self::OtelGenAi128,
        Self::OtelGenAi126,
        Self::OtelGenAiEventOnly,
        Self::OpenLlmetry,
        Self::OpenLlmetryLegacy,
        Self::OpenInference,
        Self::OpenInferenceGenAi,
        Self::VercelV7,
        Self::VercelV5,
        Self::VercelV6,
        Self::Langfuse,
        Self::LogfireV1,
        Self::LogfireV2,
        Self::PydanticAi,
        Self::OpenAiAgentsNative,
        Self::OpenAiAgentsOpenInference,
        Self::LangSmith,
        Self::CrewAiOpenLlmetry,
        Self::AdkV2,
        Self::AdkV1,
        Self::AgentFramework,
        Self::StrandsLegacy,
        Self::StrandsLatest,
        Self::Mastra,
        Self::ClaudeCode,
        Self::ClaudeCodeFull,
        Self::ClaudeCodeHooks,
        Self::Codex,
        Self::GeminiCli,
        Self::CursorHooks,
        Self::CursorEnterprise,
        Self::CopilotVsCode,
        Self::CopilotCli,
        Self::ClineOtel,
        Self::ClineTaskFiles,
        Self::Aider,
        Self::OpenCode,
    ];

    /// Stable id used in file names and manifests.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::OtelGenAi010 => "otel-genai-v0.1.0",
            Self::OtelGenAi137 => "otel-genai-1.37",
            Self::OtelGenAi128 => "otel-genai-1.28",
            Self::OtelGenAi126 => "otel-genai-1.26",
            Self::OtelGenAiEventOnly => "otel-genai-event-only",
            Self::OpenLlmetry => "openllmetry",
            Self::OpenLlmetryLegacy => "openllmetry-legacy",
            Self::OpenInference => "openinference",
            Self::OpenInferenceGenAi => "openinference-genai",
            Self::VercelV7 => "vercel-ai-v7",
            Self::VercelV5 => "vercel-ai-v5",
            Self::VercelV6 => "vercel-ai-v6",
            Self::Langfuse => "langfuse-py-v5",
            Self::LogfireV1 => "logfire-anthropic-v1",
            Self::LogfireV2 => "logfire-anthropic-v2",
            Self::PydanticAi => "pydantic-ai",
            Self::OpenAiAgentsNative => "openai-agents-native",
            Self::OpenAiAgentsOpenInference => "openai-agents-openinference",
            Self::LangSmith => "langsmith-langgraph",
            Self::CrewAiOpenLlmetry => "crewai-openllmetry",
            Self::AdkV2 => "google-adk-v2",
            Self::AdkV1 => "google-adk-v1",
            Self::AgentFramework => "ms-agent-framework",
            Self::StrandsLegacy => "strands-legacy",
            Self::StrandsLatest => "strands-latest",
            Self::Mastra => "mastra",
            Self::ClaudeCode => "claude-code",
            Self::ClaudeCodeFull => "claude-code-full",
            Self::ClaudeCodeHooks => "claude-code-hooks",
            Self::Codex => "codex-cli",
            Self::GeminiCli => "gemini-cli",
            Self::CursorHooks => "cursor-hooks",
            Self::CursorEnterprise => "cursor-enterprise",
            Self::CopilotVsCode => "copilot-vscode",
            Self::CopilotCli => "copilot-cli",
            Self::ClineOtel => "cline-otel",
            Self::ClineTaskFiles => "cline-task-files",
            Self::Aider => "aider",
            Self::OpenCode => "opencode",
        }
    }

    /// Look up by id.
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.id() == id)
    }

    /// Whether the source sends OTLP (as opposed to hooks, files or proprietary JSON).
    #[must_use]
    pub const fn is_otlp(self) -> bool {
        !matches!(
            self,
            Self::OpenAiAgentsNative
                | Self::ClaudeCodeHooks
                | Self::CursorHooks
                | Self::ClineTaskFiles
                | Self::Aider
        )
    }

    /// Whether the source is a coding agent (sessions use the coding workload).
    #[must_use]
    pub const fn is_coding_agent(self) -> bool {
        matches!(
            self,
            Self::ClaudeCode
                | Self::ClaudeCodeFull
                | Self::ClaudeCodeHooks
                | Self::Codex
                | Self::GeminiCli
                | Self::CursorHooks
                | Self::CursorEnterprise
                | Self::CopilotVsCode
                | Self::CopilotCli
                | Self::ClineOtel
                | Self::ClineTaskFiles
                | Self::Aider
                | Self::OpenCode
        )
    }

    /// Sources [`Self::render_small`] renders: OpenTelemetry GenAI 1.37 for applications,
    /// and Claude Code, Codex CLI and Gemini CLI for coding agents.
    pub const SMALL: [Self; 4] = [
        Self::OtelGenAi137,
        Self::ClaudeCode,
        Self::Codex,
        Self::GeminiCli,
    ];

    /// Render sessions into OTLP payloads for one of [`Self::SMALL`] (`None` for any other
    /// source), without expected values. A program that links only this, not
    /// [`Self::render`], leaves out the other sources' code: `qulight-demo` uses it to keep
    /// the binary small.
    #[must_use]
    pub fn render_small(self, sessions: &[Session], opts: &Opts) -> Option<Bundle> {
        match self {
            Self::OtelGenAi137 => Some(otel::render(self, sessions, opts).bundle),
            Self::ClaudeCode | Self::Codex | Self::GeminiCli => {
                coding::render_small(self, sessions, opts).map(|r| r.bundle)
            }
            _ => None,
        }
    }

    /// Render sessions into payloads plus the expected values.
    #[must_use]
    pub fn render(self, sessions: &[Session], opts: &Opts) -> (Bundle, Expected) {
        let r = match self {
            Self::OtelGenAi010
            | Self::OtelGenAi137
            | Self::OtelGenAi128
            | Self::OtelGenAi126
            | Self::OtelGenAiEventOnly => otel::render(self, sessions, opts),
            Self::OpenLlmetry
            | Self::OpenLlmetryLegacy
            | Self::OpenInference
            | Self::OpenInferenceGenAi
            | Self::VercelV7
            | Self::VercelV5
            | Self::VercelV6
            | Self::Langfuse
            | Self::LogfireV1
            | Self::LogfireV2
            | Self::PydanticAi => libraries::render(self, sessions, opts),
            Self::OpenAiAgentsNative
            | Self::OpenAiAgentsOpenInference
            | Self::LangSmith
            | Self::CrewAiOpenLlmetry
            | Self::AdkV2
            | Self::AdkV1
            | Self::AgentFramework
            | Self::StrandsLegacy
            | Self::StrandsLatest
            | Self::Mastra => frameworks::render(self, sessions, opts),
            _ => coding::render(self, sessions, opts),
        };
        let mut exp = Expected::new(self.id(), sessions, r.caps);
        exp.counts = r.bundle.counts();
        exp.notes = r.notes.iter().map(|n| (*n).to_owned()).collect();
        (r.bundle, exp)
    }
}

/// Rendering options.
#[derive(Debug, Clone, Copy)]
pub struct Opts {
    /// Capture message content (where the source allows turning it on).
    pub content: bool,
    /// Put the event name in an `event.name` attribute instead of the OTLP `eventName`
    /// field (older SDKs).
    pub event_name_attr: bool,
    /// Split OTLP output into one request per turn (as batch exporters do) instead of one
    /// request per signal.
    pub per_turn_batches: bool,
}

impl Default for Opts {
    fn default() -> Self {
        Self {
            content: true,
            event_name_attr: false,
            per_turn_batches: false,
        }
    }
}

/// What a renderer returns.
#[derive(Debug, Default)]
pub struct Rendered {
    /// Payloads.
    pub bundle: Bundle,
    /// What the source carries.
    pub caps: Caps,
    /// Notes for `expected.json`.
    pub notes: Vec<&'static str>,
}

impl Default for Caps {
    fn default() -> Self {
        Self::FULL
    }
}

// ------------------------------------------------------------------ tree walking

/// A node of the logical tree.
#[derive(Debug, Clone, Copy)]
pub enum Node<'a> {
    /// An agent run and its depth (0 = root).
    Agent(&'a AgentRun, usize),
    /// An LLM call.
    Llm(&'a LlmCall),
    /// A tool execution.
    Tool(&'a ToolExec),
    /// A handoff.
    Handoff(&'a Handoff),
    /// A guardrail.
    Guardrail(&'a Guardrail),
}

/// Visit a run depth first. `f` gets each node and the span id its span should hang under,
/// and returns the span id children should hang under (`None` = no span emitted, children
/// use the same parent).
pub fn walk(run: &AgentRun, parent: &[u8], f: &mut Visit<'_>) {
    walk_depth(run, parent, 0, f);
}

/// The callback of [`walk`]: node and parent span id in, span id for children out.
pub type Visit<'f> = dyn FnMut(Node<'_>, &[u8]) -> Option<Vec<u8>> + 'f;

fn walk_depth(run: &AgentRun, parent: &[u8], depth: usize, f: &mut Visit<'_>) {
    let me = f(Node::Agent(run, depth), parent).unwrap_or_else(|| parent.to_vec());
    for op in &run.ops {
        match op {
            Op::Llm(c) => {
                f(Node::Llm(c), &me);
            }
            Op::Tool(t) => {
                let tid = f(Node::Tool(t), &me).unwrap_or_else(|| me.clone());
                if let Some(sub) = &t.subagent {
                    walk_depth(sub, &tid, depth + 1, f);
                }
            }
            Op::Handoff(h) => {
                f(Node::Handoff(h), &me);
            }
            Op::Guardrail(g) => {
                f(Node::Guardrail(g), &me);
            }
            Op::Agent(a) => walk_depth(a, &me, depth + 1, f),
        }
    }
}

/// An 8-byte span id derived from another id and a label (for wrapper spans a source adds,
/// such as Vercel `step` spans).
#[must_use]
pub fn derived_id(base: &[u8], label: &str) -> Vec<u8> {
    let h = fnv1a(&format!("{}/{label}", crate::rng::hex(base)));
    let mut b = h.to_be_bytes().to_vec();
    if b.iter().all(|x| *x == 0) {
        b[7] = 1;
    }
    b
}

/// Order spans as a batch exporter sends them: by end time (children first).
pub fn sort_spans(spans: &mut [Span]) {
    spans.sort_by(|a, b| {
        a.end_time_unix_nano
            .cmp(&b.end_time_unix_nano)
            .then(a.start_time_unix_nano.cmp(&b.start_time_unix_nano))
    });
}

/// Order log records by time.
pub fn sort_logs(logs: &mut [LogRecord]) {
    logs.sort_by_key(|l| l.time_unix_nano);
}

// ------------------------------------------------------------------ message encodings

/// Text of a tool result value.
#[must_use]
pub fn result_text(v: &J) -> String {
    match v {
        J::String(s) => s.clone(),
        J::Null => String::new(),
        other => other.to_string(),
    }
}

/// OTel GenAI part as JSON (blob content base64, the JSON-string encoding).
#[must_use]
pub fn otel_part_json(p: &Part) -> J {
    match p {
        Part::Text(t) => json!({"type": "text", "content": t}),
        Part::Reasoning(t) => json!({"type": "reasoning", "content": t}),
        Part::ToolCall {
            id,
            name,
            arguments,
        } => json!({"type": "tool_call", "id": id, "name": name, "arguments": arguments}),
        Part::ToolResult { id, response, .. } => {
            json!({"type": "tool_call_response", "id": id, "response": response})
        }
        Part::Blob {
            modality,
            mime_type,
            data,
        } => json!({
            "type": "blob",
            "modality": modality,
            "mime_type": mime_type,
            "content": base64::engine::general_purpose::STANDARD.encode(data),
        }),
        Part::Uri {
            modality,
            mime_type,
            uri,
        } => json!({"type": "uri", "modality": modality, "mime_type": mime_type, "uri": uri}),
    }
}

/// OTel GenAI message as JSON.
#[must_use]
pub fn otel_msg_json(m: &Message, finish: Option<&str>) -> J {
    let mut o = Map::new();
    o.insert("role".into(), J::String(m.role.as_str().into()));
    o.insert(
        "parts".into(),
        J::Array(m.parts.iter().map(otel_part_json).collect()),
    );
    if let Some(f) = finish {
        o.insert("finish_reason".into(), J::String(f.into()));
    }
    J::Object(o)
}

/// OTel GenAI input messages as a JSON array.
#[must_use]
pub fn otel_msgs_json(msgs: &[Msg]) -> J {
    J::Array(msgs.iter().map(|m| otel_msg_json(m, None)).collect())
}

/// Input messages with the system prompt as a leading `system` message (OpenAI chat style).
#[must_use]
pub fn otel_msgs_with_system_json(c: &LlmCall) -> J {
    let mut v = Vec::new();
    if let Some(sys) = &c.system {
        v.push(json!({"role": "system", "parts": [{"type": "text", "content": sys.as_str()}]}));
    }
    v.extend(c.input.iter().map(|m| otel_msg_json(m, None)));
    J::Array(v)
}

/// `gen_ai.system_instructions` as JSON.
#[must_use]
pub fn otel_system_json(sys: &str) -> J {
    json!([{"type": "text", "content": sys}])
}

/// `gen_ai.tool.definitions` as JSON.
#[must_use]
pub fn otel_tool_defs_json(tools: &[ToolDef]) -> J {
    J::Array(
        tools
            .iter()
            .map(|t| {
                json!({"type": "function", "name": t.name, "description": t.description, "parameters": t.parameters})
            })
            .collect(),
    )
}

/// OTel GenAI part as a structured `AnyValue` (genai v0.1.0: blob content as bytes).
#[must_use]
pub fn otel_part_any(p: &Part) -> AnyValue {
    match p {
        Part::Blob {
            modality,
            mime_type,
            data,
        } => kvlist(vec![
            kv("type", s("blob")),
            kv("modality", s(modality.as_str())),
            kv("mime_type", s(mime_type.as_str())),
            kv("content", bytes(data.clone())),
        ]),
        other => crate::otlp::build::from_json(&otel_part_json(other)),
    }
}

/// OTel GenAI messages as a structured `AnyValue` array.
#[must_use]
pub fn otel_msgs_any(msgs: &[&Message], finish: Option<&str>) -> AnyValue {
    array(
        msgs.iter()
            .map(|m| {
                let mut kvs = vec![
                    kv("role", s(m.role.as_str())),
                    kv("parts", array(m.parts.iter().map(otel_part_any).collect())),
                ];
                if let Some(f) = finish {
                    kvs.push(kv("finish_reason", s(f)));
                }
                kvlist(kvs)
            })
            .collect(),
    )
}

/// `OpenAI` Chat Completions style message list (request body `messages`).
#[must_use]
pub fn openai_messages(c: &LlmCall, include_system: bool) -> J {
    let mut out = Vec::new();
    if include_system && let Some(sys) = &c.system {
        out.push(json!({"role": "system", "content": sys.as_str()}));
    }
    for m in &c.input {
        out.extend(openai_message(m));
    }
    J::Array(out)
}

/// One message in `OpenAI` Chat Completions shape (tool results become one message each).
#[must_use]
pub fn openai_message(m: &Message) -> Vec<J> {
    match m.role {
        Role::Tool => m
            .parts
            .iter()
            .filter_map(|p| match p {
                Part::ToolResult { id, response, .. } => Some(
                    json!({"role": "tool", "tool_call_id": id, "content": result_text(response)}),
                ),
                _ => None,
            })
            .collect(),
        Role::Assistant => {
            let text = m.joined_text();
            let calls: Vec<J> = m
                .tool_calls()
                .map(|(id, name, args)| {
                    json!({"id": id, "type": "function", "function": {"name": name, "arguments": args.to_string()}})
                })
                .collect();
            let mut o = Map::new();
            o.insert("role".into(), J::String("assistant".into()));
            o.insert(
                "content".into(),
                if text.is_empty() {
                    J::Null
                } else {
                    J::String(text)
                },
            );
            if !calls.is_empty() {
                o.insert("tool_calls".into(), J::Array(calls));
            }
            vec![J::Object(o)]
        }
        Role::User | Role::System => {
            let has_media = m
                .parts
                .iter()
                .any(|p| matches!(p, Part::Blob { .. } | Part::Uri { .. }));
            if has_media {
                let parts: Vec<J> = m
                    .parts
                    .iter()
                    .map(|p| match p {
                        Part::Blob { mime_type, data, .. } => json!({"type": "image_url", "image_url": {"url": format!("data:{mime_type};base64,{}", base64::engine::general_purpose::STANDARD.encode(data))}}),
                        Part::Uri { uri, .. } => json!({"type": "file", "file": {"file_url": uri}}),
                        other => json!({"type": "text", "text": match other { Part::Text(t) => t.clone(), _ => String::new() }}),
                    })
                    .collect();
                vec![json!({"role": m.role.as_str(), "content": parts})]
            } else {
                vec![json!({"role": m.role.as_str(), "content": m.joined_text()})]
            }
        }
    }
}

/// Anthropic Messages content blocks of one message.
#[must_use]
pub fn anthropic_blocks(m: &Message) -> Vec<J> {
    m.parts
        .iter()
        .map(|p| match p {
            Part::Text(t) => json!({"type": "text", "text": t}),
            Part::Reasoning(t) => json!({"type": "thinking", "thinking": t, "signature": "EqQBCgIYAhIM"}),
            Part::ToolCall { id, name, arguments } => {
                json!({"type": "tool_use", "id": id, "name": name, "input": arguments})
            }
            Part::ToolResult { id, response, .. } => {
                json!({"type": "tool_result", "tool_use_id": id, "content": result_text(response)})
            }
            Part::Blob { mime_type, data, .. } => json!({"type": "image", "source": {"type": "base64", "media_type": mime_type, "data": base64::engine::general_purpose::STANDARD.encode(data)}}),
            Part::Uri { uri, .. } => json!({"type": "document", "source": {"type": "url", "url": uri}}),
        })
        .collect()
}

/// Anthropic Messages request `messages`: tool results ride in `user` messages, and
/// consecutive tool results merge into one.
#[must_use]
pub fn anthropic_messages(msgs: &[Msg]) -> J {
    let mut out: Vec<J> = Vec::new();
    let mut pending_results: Vec<J> = Vec::new();
    for m in msgs {
        if m.role == Role::Tool {
            pending_results.extend(anthropic_blocks(m));
            continue;
        }
        if !pending_results.is_empty() {
            out.push(json!({"role": "user", "content": std::mem::take(&mut pending_results)}));
        }
        let role = if m.role == Role::Assistant {
            "assistant"
        } else {
            "user"
        };
        out.push(json!({"role": role, "content": anthropic_blocks(m)}));
    }
    if !pending_results.is_empty() {
        out.push(json!({"role": "user", "content": pending_results}));
    }
    J::Array(out)
}

/// Anthropic Messages request body.
#[must_use]
pub fn anthropic_request(c: &LlmCall) -> J {
    let mut o = Map::new();
    o.insert("model".into(), J::String(c.request_model.clone()));
    o.insert("max_tokens".into(), J::from(c.max_tokens));
    if let Some(sys) = &c.system {
        o.insert(
            "system".into(),
            json!([{"type": "text", "text": sys.as_str(), "cache_control": {"type": "ephemeral"}}]),
        );
    }
    if !c.tools.is_empty() {
        o.insert(
            "tools".into(),
            J::Array(
                c.tools
                    .iter()
                    .map(|t| json!({"name": t.name, "description": t.description, "input_schema": t.parameters}))
                    .collect(),
            ),
        );
    }
    o.insert("messages".into(), anthropic_messages(&c.input));
    o.insert("stream".into(), J::Bool(c.stream));
    J::Object(o)
}

/// Anthropic `usage` object (input excludes cache, as the API reports it).
#[must_use]
pub fn anthropic_usage(c: &LlmCall) -> J {
    let u = c.usage.unwrap_or_default();
    json!({
        "input_tokens": u.uncached_input(),
        "cache_creation_input_tokens": u.cache_write,
        "cache_read_input_tokens": u.cache_read,
        "output_tokens": u.output,
    })
}

/// Anthropic Messages response body.
#[must_use]
pub fn anthropic_response(c: &LlmCall) -> J {
    let content = c.output.as_ref().map_or_default(|m| anthropic_blocks(m));
    json!({
        "id": c.response_id,
        "type": "message",
        "role": "assistant",
        "model": c.response_model,
        "content": content,
        "stop_reason": c.finish.anthropic(),
        "stop_sequence": null,
        "usage": anthropic_usage(c),
    })
}

/// `OpenAI` Chat Completions response body.
#[must_use]
pub fn openai_response(c: &LlmCall) -> J {
    let u = c.usage.unwrap_or_default();
    let msg = c
        .output
        .as_ref()
        .and_then(|m| openai_message(m).into_iter().next())
        .unwrap_or(J::Null);
    json!({
        "id": c.response_id,
        "object": "chat.completion",
        "model": c.response_model,
        "choices": [{"index": 0, "message": msg, "finish_reason": c.finish.openai()}],
        "usage": {
            "prompt_tokens": u.input,
            "completion_tokens": u.output,
            "total_tokens": u.total(),
            "prompt_tokens_details": {"cached_tokens": u.cache_read},
            "completion_tokens_details": {"reasoning_tokens": u.reasoning},
        },
    })
}

/// Python `str(dict)` text of a flat map (single quotes), as LangSmith writes token details.
#[must_use]
pub fn python_dict(pairs: &[(&str, u64)]) -> String {
    let body: Vec<String> = pairs.iter().map(|(k, v)| format!("'{k}': {v}")).collect();
    format!("{{{}}}", body.join(", "))
}

/// The common `service.name` resource.
#[must_use]
pub fn service_resource(name: &str, extra: &[(&str, &str)]) -> Vec<KeyValue> {
    let mut v = vec![
        kv("service.name", s(name)),
        kv("telemetry.sdk.language", s("python")),
        kv("telemetry.sdk.name", s("opentelemetry")),
        kv("telemetry.sdk.version", s("1.42.1")),
    ];
    for (k, val) in extra {
        v.push(kv(*k, s(*val)));
    }
    v
}

/// Same as [`service_resource`] for a Node.js app.
#[must_use]
pub fn node_resource(name: &str, extra: &[(&str, &str)]) -> Vec<KeyValue> {
    let mut v = vec![
        kv("service.name", s(name)),
        kv("telemetry.sdk.language", s("nodejs")),
        kv("telemetry.sdk.name", s("opentelemetry")),
        kv("telemetry.sdk.version", s("2.2.0")),
    ];
    for (k, val) in extra {
        v.push(kv(*k, s(*val)));
    }
    v
}

/// Boolean `AnyValue` helper re-exported for renderers.
#[must_use]
pub fn b(v: bool) -> AnyValue {
    boolean(v)
}

/// Spans of one turn, each tagged with the index of its instrumentation scope.
pub type TurnSpans = Vec<(usize, Span)>;

/// Add trace requests to a bundle: one request for everything, or one per turn when
/// `opts.per_turn_batches` is set. Spans are sorted by end time within a request.
pub fn emit_traces(
    bundle: &mut Bundle,
    opts: &Opts,
    name: &str,
    resource: &[KeyValue],
    scopes: &[crate::otlp::InstrumentationScope],
    turns: Vec<TurnSpans>,
) {
    let make = |spans: Vec<(usize, Span)>| {
        let mut by_scope: Vec<Vec<Span>> = vec![Vec::new(); scopes.len()];
        for (i, sp) in spans {
            by_scope[i.min(scopes.len() - 1)].push(sp);
        }
        for v in &mut by_scope {
            sort_spans(v);
        }
        crate::otlp::build::traces_request(
            resource.to_vec(),
            scopes.iter().cloned().zip(by_scope).collect(),
        )
    };
    if opts.per_turn_batches {
        for (i, t) in turns.into_iter().enumerate() {
            if !t.is_empty() {
                bundle.push(
                    format!("{name}-{i:03}"),
                    crate::emit::Payload::Traces(make(t)),
                );
            }
        }
    } else {
        let all: Vec<(usize, Span)> = turns.into_iter().flatten().collect();
        if !all.is_empty() {
            bundle.push(name, crate::emit::Payload::Traces(make(all)));
        }
    }
}

/// Add log requests to a bundle, like [`emit_traces`].
pub fn emit_logs(
    bundle: &mut Bundle,
    opts: &Opts,
    name: &str,
    resource: &[KeyValue],
    scope: &crate::otlp::InstrumentationScope,
    turns: Vec<Vec<LogRecord>>,
) {
    let make = |mut recs: Vec<LogRecord>| {
        sort_logs(&mut recs);
        crate::otlp::build::logs_request(resource.to_vec(), scope.clone(), recs)
    };
    if opts.per_turn_batches {
        for (i, t) in turns.into_iter().enumerate() {
            if !t.is_empty() {
                bundle.push(
                    format!("{name}-{i:03}"),
                    crate::emit::Payload::Logs(make(t)),
                );
            }
        }
    } else {
        let all: Vec<LogRecord> = turns.into_iter().flatten().collect();
        if !all.is_empty() {
            bundle.push(name, crate::emit::Payload::Logs(make(all)));
        }
    }
}

/// Set the event name either in the OTLP `eventName` field or as an `event.name` attribute.
#[must_use]
pub fn named_event(
    log: crate::otlp::build::LogB,
    name: &str,
    attrs: Vec<KeyValue>,
    opts: &Opts,
) -> crate::otlp::build::LogB {
    if opts.event_name_attr {
        let mut a = vec![kv("event.name", s(name))];
        a.extend(attrs);
        log.attrs(a)
    } else {
        log.event_name(name).attrs(attrs)
    }
}

/// The run's own LLM calls, each with the tool executions that follow it (one agent step).
#[must_use]
pub fn steps(run: &AgentRun) -> Vec<(&LlmCall, Vec<&ToolExec>)> {
    let mut out: Vec<(&LlmCall, Vec<&ToolExec>)> = Vec::new();
    for op in &run.ops {
        match op {
            Op::Llm(c) => out.push((c, Vec::new())),
            Op::Tool(t) => {
                if let Some(last) = out.last_mut() {
                    last.1.push(t);
                }
            }
            _ => {}
        }
    }
    out
}

/// End time of a step.
#[must_use]
pub fn step_end(c: &LlmCall, tools: &[&ToolExec]) -> u64 {
    tools
        .iter()
        .map(|t| t.end_ns)
        .max()
        .unwrap_or(c.end_ns)
        .max(c.end_ns)
}

/// Every turn's root, for renderers that only need the run tree.
pub fn roots(sessions: &[Session]) -> impl Iterator<Item = (&Session, &crate::model::Turn)> {
    sessions
        .iter()
        .flat_map(|s| s.turns.iter().map(move |t| (s, t)))
}
