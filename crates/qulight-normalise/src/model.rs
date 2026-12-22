//! The normalised model: what every source is mapped to.
//!
//! Conventions, fixed for all sources:
//! - `Usage::input_tokens` is the whole input, cache reads and cache writes included (the
//!   OTel GenAI rule). Sources that report uncached input are converted, and the original
//!   convention is kept in `Usage::input_convention`.
//! - `Usage::output_tokens` includes reasoning tokens.
//! - Costs are USD.

use std::sync::Arc;

use serde_json::Value as Json;

use crate::input::{RawEvent, RawLink, SpanKind, StatusCode};
use crate::value::Attributes;

/// Which instrumentation or tool produced a record. Informational: the mapping reads every
/// known key regardless, but a few rules (cache convention, which spans repeat usage) depend
/// on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Source {
    /// OTel GenAI semantic conventions, generation as detected.
    OtelGenAi(SemconvGeneration),
    /// OpenLLMetry / Traceloop.
    OpenLlmetry,
    /// OpenInference (Arize).
    OpenInference,
    /// Vercel AI SDK v4 to v6, or v7 `LegacyOpenTelemetry` (`ai.*` keys).
    VercelAiLegacy,
    /// Vercel AI SDK v7 `OpenTelemetry` (GenAI semconv shape, scope `ai`).
    VercelAi,
    /// Langfuse SDK (Python v3+, JS v4+).
    Langfuse,
    /// Pydantic Logfire LLM integrations.
    Logfire,
    /// Pydantic AI.
    PydanticAi,
    /// LangSmith OTel export (LangChain / LangGraph).
    LangSmith,
    /// Google ADK.
    GoogleAdk,
    /// Strands Agents.
    Strands,
    /// Mastra.
    Mastra,
    /// CrewAI native tracing.
    CrewAi,
    /// Microsoft Agent Framework.
    MsAgentFramework,
    /// AutoGen.
    AutoGen,
    /// OpenAI Agents SDK native trace export.
    OpenAiAgents,
    /// Claude Code.
    ClaudeCode,
    /// OpenAI Codex CLI.
    CodexCli,
    /// Gemini CLI.
    GeminiCli,
    /// GitHub Copilot (VS Code or CLI).
    Copilot,
    /// Cursor.
    Cursor,
    /// Cline.
    Cline,
    /// OpenCode.
    OpenCode,
    /// Nothing recognised.
    Unknown,
}

impl Source {
    /// A stable lowercase name for storage and display.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::OtelGenAi(g) => g.as_str(),
            Self::OpenLlmetry => "openllmetry",
            Self::OpenInference => "openinference",
            Self::VercelAiLegacy => "vercel-ai-legacy",
            Self::VercelAi => "vercel-ai",
            Self::Langfuse => "langfuse",
            Self::Logfire => "logfire",
            Self::PydanticAi => "pydantic-ai",
            Self::LangSmith => "langsmith",
            Self::GoogleAdk => "google-adk",
            Self::Strands => "strands",
            Self::Mastra => "mastra",
            Self::CrewAi => "crewai",
            Self::MsAgentFramework => "ms-agent-framework",
            Self::AutoGen => "autogen",
            Self::OpenAiAgents => "openai-agents",
            Self::ClaudeCode => "claude-code",
            Self::CodexCli => "codex-cli",
            Self::GeminiCli => "gemini-cli",
            Self::Copilot => "copilot",
            Self::Cursor => "cursor",
            Self::Cline => "cline",
            Self::OpenCode => "opencode",
            Self::Unknown => "unknown",
        }
    }
}

/// Generation of the OTel GenAI conventions a record follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SemconvGeneration {
    /// Core v1.26/v1.27: `gen_ai.prompt` / `gen_ai.completion`, `prompt_tokens`.
    V1_26,
    /// Core v1.28 to v1.36: per-message log events, `gen_ai.system`.
    V1_28,
    /// Core v1.37 to v1.41: `gen_ai.input.messages` (often JSON strings),
    /// `cache_creation.input_tokens`.
    V1_37,
    /// `semantic-conventions-genai` v0.1.0: structured messages, `cache_write.input_tokens`.
    Genai0_1,
    /// GenAI keys present, generation not decidable.
    Unknown,
}

impl SemconvGeneration {
    /// A stable lowercase name.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::V1_26 => "otel-genai-1.26",
            Self::V1_28 => "otel-genai-1.28",
            Self::V1_37 => "otel-genai-1.37",
            Self::Genai0_1 => "otel-genai-0.1",
            Self::Unknown => "otel-genai",
        }
    }
}

/// What a span stands for, across all dialects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ObservationKind {
    /// A model call (chat, completion, generate content).
    Llm,
    /// An embeddings call.
    Embedding,
    /// An agent run (in process or remote).
    Agent,
    /// A workflow, crew or graph run.
    Workflow,
    /// A chain, task, step or graph node.
    Chain,
    /// A tool run.
    Tool,
    /// A retrieval.
    Retrieval,
    /// A rerank.
    Reranker,
    /// A guardrail check.
    Guardrail,
    /// An evaluation.
    Evaluator,
    /// A hand-off between agents.
    Handoff,
    /// A point-in-time event (coding-agent log events, prompts, decisions).
    Event,
    /// Anything else.
    Span,
}

impl ObservationKind {
    /// A stable lowercase name.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Llm => "llm",
            Self::Embedding => "embedding",
            Self::Agent => "agent",
            Self::Workflow => "workflow",
            Self::Chain => "chain",
            Self::Tool => "tool",
            Self::Retrieval => "retrieval",
            Self::Reranker => "reranker",
            Self::Guardrail => "guardrail",
            Self::Evaluator => "evaluator",
            Self::Handoff => "handoff",
            Self::Event => "event",
            Self::Span => "span",
        }
    }

    /// True for spans that stand for a model call billed by tokens.
    #[must_use]
    pub fn is_model_call(&self) -> bool {
        matches!(self, Self::Llm | Self::Embedding)
    }
}

/// Where a normalised span came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// An OTLP span.
    Span,
    /// An OTLP log record (event), with its full event name.
    LogRecord(String),
    /// A non-OTLP payload (for example the OpenAI Agents SDK trace export).
    Native,
}

/// How a span's usage and cost should be counted in totals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UsageRole {
    /// Count it. The span is the closest record of a billed call.
    #[default]
    Billable,
    /// Do not count it: it repeats usage of spans below it (agent, workflow and root
    /// spans, or an LLM span that wraps another LLM span).
    Aggregate,
    /// Do not count it: another record of the same request is billable (same request id,
    /// or a content event that accompanies an operation event).
    Duplicate,
}

/// Span status.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Status {
    /// Code.
    pub code: StatusCode,
    /// Message, when given.
    pub message: Option<String>,
}

/// A message role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Role {
    /// System or developer instructions.
    System,
    /// End user.
    User,
    /// Model.
    Assistant,
    /// Tool result.
    Tool,
    /// Anything else, as sent.
    Other(String),
}

impl Role {
    /// Maps role names from every dialect (`human`, `ai`, `model`, `developer`, ...).
    #[must_use]
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "system" | "developer" | "systemmessage" => Self::System,
            "user" | "human" | "humanmessage" | "input" => Self::User,
            "assistant" | "ai" | "model" | "aimessage" | "bot" | "output" => Self::Assistant,
            "tool" | "function" | "toolmessage" | "ipython" => Self::Tool,
            other => Self::Other(other.to_owned()),
        }
    }

    /// The role name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::System => "system",
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
            Self::Other(s) => s,
        }
    }
}

/// One part of a message.
#[derive(Debug, Clone, PartialEq)]
pub enum Part {
    /// Text.
    Text(String),
    /// Model reasoning or thinking text.
    Reasoning(String),
    /// A tool call requested by the model.
    ToolCall {
        /// Call id, when given.
        id: Option<String>,
        /// Tool name.
        name: String,
        /// Arguments (an object when they parse as JSON, else the raw string).
        arguments: Json,
    },
    /// A tool result sent back to the model.
    ToolResult {
        /// Call id, when given.
        id: Option<String>,
        /// Result.
        response: Json,
        /// True when the tool reported an error.
        is_error: bool,
    },
    /// Inline binary or base64 data (image, audio, document).
    Blob {
        /// `image`, `audio`, `video`, `document` or as sent.
        modality: Option<String>,
        /// MIME type.
        mime_type: Option<String>,
        /// The data as sent (usually base64 text).
        content: Json,
    },
    /// Data by URI.
    Uri {
        /// Modality.
        modality: Option<String>,
        /// MIME type.
        mime_type: Option<String>,
        /// The URI.
        uri: String,
    },
    /// Data by provider file id.
    File {
        /// Modality.
        modality: Option<String>,
        /// MIME type.
        mime_type: Option<String>,
        /// File id.
        file_id: String,
    },
    /// Any part type not listed above, kept whole.
    Other {
        /// The part's type name.
        kind: String,
        /// The part as JSON.
        value: Json,
    },
}

/// One message.
#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    /// Role.
    pub role: Role,
    /// Parts in order.
    pub parts: Vec<Part>,
    /// Participant name, when given.
    pub name: Option<String>,
    /// Finish reason (output messages).
    pub finish_reason: Option<String>,
}

impl Message {
    /// A single-text message.
    #[must_use]
    pub fn text(role: Role, text: impl Into<String>) -> Self {
        Self {
            role,
            parts: vec![Part::Text(text.into())],
            name: None,
            finish_reason: None,
        }
    }

    /// All text parts joined with newlines.
    #[must_use]
    pub fn text_content(&self) -> String {
        self.parts
            .iter()
            .filter_map(|p| match p {
                Part::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// A tool the model was offered.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolDefinition {
    /// Tool name.
    pub name: String,
    /// Description.
    pub description: Option<String>,
    /// Parameter JSON Schema.
    pub parameters: Option<Json>,
    /// Tool type (`function`, provider-specific types).
    pub kind: Option<String>,
}

/// The tool run a tool span stands for.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ToolCall {
    /// Tool name.
    pub name: Option<String>,
    /// Call id (matches the `ToolCall` part id in the model output).
    pub id: Option<String>,
    /// Arguments.
    pub arguments: Option<Json>,
    /// Result.
    pub result: Option<Json>,
    /// Success flag, when the source reports one.
    pub success: Option<bool>,
}

/// Agent identity on a span.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Agent {
    /// Agent name.
    pub name: Option<String>,
    /// Agent id.
    pub id: Option<String>,
    /// Parent agent id (sub-agents).
    pub parent_id: Option<String>,
}

/// Ids that join records of one request or turn across signals.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Correlation {
    /// Prompt or turn-start id (Claude Code `prompt.id`, Gemini CLI `prompt_id`).
    pub prompt_id: Option<String>,
    /// Provider request id (Claude Code `request_id`, also on beta trace spans).
    pub request_id: Option<String>,
    /// Turn id (Codex `turn.id`).
    pub turn_id: Option<String>,
}

/// Whether a source's input count includes cached tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CacheConvention {
    /// Input already includes cache reads and writes (OTel, OpenAI, OpenInference).
    #[default]
    Included,
    /// Input excludes cache tokens (Anthropic raw usage, Claude Code, Langfuse).
    Separate,
}

/// Token usage.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Usage {
    /// Whole input, including cache reads and writes.
    pub input_tokens: Option<u64>,
    /// Output, including reasoning.
    pub output_tokens: Option<u64>,
    /// Input read from cache.
    pub cache_read_tokens: Option<u64>,
    /// Input written to cache, all TTLs.
    pub cache_write_tokens: Option<u64>,
    /// Part of `cache_write_tokens` written with the longer TTL (Anthropic 1 hour).
    pub cache_write_long_tokens: Option<u64>,
    /// Reasoning tokens (part of `output_tokens`).
    pub reasoning_tokens: Option<u64>,
    /// Total as reported by the source, if any.
    pub total_tokens: Option<u64>,
    /// How the source counted input; the fields above are already converted.
    pub input_convention: CacheConvention,
}

impl Usage {
    /// Input not served from or written to cache.
    #[must_use]
    pub fn uncached_input_tokens(&self) -> Option<u64> {
        self.input_tokens.map(|i| {
            i.saturating_sub(self.cache_read_tokens.unwrap_or(0))
                .saturating_sub(self.cache_write_tokens.unwrap_or(0))
        })
    }

    /// True when no count is set.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.input_tokens.is_none()
            && self.output_tokens.is_none()
            && self.cache_read_tokens.is_none()
            && self.cache_write_tokens.is_none()
            && self.reasoning_tokens.is_none()
            && self.total_tokens.is_none()
    }
}

/// Where a cost figure came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CostSource {
    /// Sent by the source under this attribute key.
    Reported(String),
    /// Computed from usage and the price table entry with this id.
    Computed(String),
}

/// Cost in USD.
#[derive(Debug, Clone, PartialEq)]
pub struct Cost {
    /// Snapshot of the actual tier in USD per million tokens at ingestion.
    pub rates: Option<Box<Rates>>,
    /// Total.
    pub total_usd: f64,
    /// Uncached input part, when known.
    pub input_usd: Option<f64>,
    /// Output part, when known.
    pub output_usd: Option<f64>,
    /// Cache read part, when known.
    pub cache_read_usd: Option<f64>,
    /// Cache write part, when known.
    pub cache_write_usd: Option<f64>,
    /// Where it came from.
    pub source: CostSource,
}

/// Rate details kept with estimated costs even when the price table later changes.
#[derive(Debug, Clone, PartialEq)]
pub struct Rates {
    /// Whether the entry shipped in this binary.
    pub bundled: bool,
    /// Provider the rate belongs to.
    pub provider: String,
    /// Date checked, if supplied.
    pub checked: String,
    /// Uncached input and output.
    pub input: f64,
    /// Output including reasoning.
    pub output: f64,
    /// Cache prices, recorded only for the cache types used.
    pub read: Option<f64>,
    /// Short cache writes.
    pub write: Option<f64>,
    /// Long cache writes.
    pub long: Option<f64>,
}

/// A normalised span. Log events and native records become spans too (see `origin`).
#[derive(Debug, Clone, PartialEq)]
pub struct Span {
    /// Trace id (hex). Synthesised for records that have none, see `ids_synthesized`.
    pub trace_id: String,
    /// Span id (hex).
    pub span_id: String,
    /// Parent span id.
    pub parent_span_id: Option<String>,
    /// Span name as sent.
    pub name: String,
    /// OTel span kind.
    pub span_kind: SpanKind,
    /// Start time.
    pub start_unix_nano: u64,
    /// End time. A span sent without one gets its start time here (see `end_missing`).
    pub end_unix_nano: u64,
    /// True for a span sent without an end time.
    pub end_missing: bool,
    /// Status.
    pub status: Status,
    /// `error.type` or equivalent.
    pub error_type: Option<String>,
    /// Where the record came from.
    pub origin: Origin,
    /// True when trace and span ids were derived, not received.
    pub ids_synthesized: bool,
    /// True for a record that adds details (content, events) to the span with the same
    /// ids, for example a `gen_ai.client.inference.operation.details` log record. Merge it
    /// with [`crate::merge_fragments`] or by id in storage.
    pub fragment: bool,
    /// Producing source.
    pub source: Source,
    /// What the span stands for.
    pub kind: ObservationKind,
    /// Operation name as sent (`gen_ai.operation.name`, `openinference.span.kind`, ...).
    pub operation_name: Option<String>,
    /// `service.name` from the resource.
    pub service_name: Option<String>,
    /// Model provider, normalised to OTel `gen_ai.provider.name` values.
    pub provider: Option<String>,
    /// API host the call went to (`server.address`, or the host of the base URL), as sent.
    /// Used with the provider to pick a host-specific price.
    pub server_address: Option<String>,
    /// Requested model.
    pub request_model: Option<String>,
    /// Model that answered.
    pub response_model: Option<String>,
    /// Session or conversation id.
    pub session_id: Option<String>,
    /// The attribute key the session id came from.
    pub session_key: Option<String>,
    /// End user id.
    pub user_id: Option<String>,
    /// Agent identity.
    pub agent: Option<Agent>,
    /// Cross-signal correlation ids.
    pub correlation: Correlation,
    /// System instructions.
    pub system: Vec<Part>,
    /// Input messages.
    pub input: Vec<Message>,
    /// Output messages.
    pub output: Vec<Message>,
    /// Tools offered to the model.
    pub tool_definitions: Vec<ToolDefinition>,
    /// The tool run, for tool spans.
    pub tool: Option<ToolCall>,
    /// Free-form input of non-LLM spans (chains, tasks, workflows).
    pub input_value: Option<Json>,
    /// Free-form output of non-LLM spans.
    pub output_value: Option<Json>,
    /// Finish reasons.
    pub finish_reasons: Vec<String>,
    /// Time to first token or chunk, milliseconds.
    pub time_to_first_token_ms: Option<f64>,
    /// Token usage.
    pub usage: Option<Usage>,
    /// Whether usage and cost count in totals.
    pub usage_role: UsageRole,
    /// Cost, reported or computed.
    pub cost: Option<Cost>,
    /// All attributes as received (nothing is dropped).
    pub attributes: Attributes,
    /// Span events as received.
    pub events: Vec<RawEvent>,
    /// Span links as received.
    pub links: Vec<RawLink>,
    /// Resource attributes, shared by the spans of one resource.
    pub resource: Arc<Attributes>,
    /// Instrumentation scope name.
    pub scope_name: String,
}

/// What a metric point measures.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PointKind {
    /// Tokens of one type.
    Tokens(TokenType),
    /// Cost in USD.
    CostUsd,
    /// Sessions started.
    Sessions,
    /// Lines of code (added or removed, see attributes).
    LinesOfCode,
    /// Active time in seconds.
    ActiveSeconds,
    /// Commits.
    Commits,
    /// Pull requests.
    PullRequests,
    /// Tool calls.
    ToolCalls,
}

/// Token type of a token metric point.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenType {
    /// Input. Whether it includes cache depends on the source, see `UsagePoint`.
    Input,
    /// Output.
    Output,
    /// Cache read.
    CacheRead,
    /// Cache write.
    CacheWrite,
    /// Reasoning or thoughts.
    Reasoning,
    /// Tool-use tokens (Gemini CLI, Codex).
    Tool,
    /// Anything else, as sent.
    Other(String),
}

/// One point of a known GenAI or coding-agent metric series.
#[derive(Debug, Clone, PartialEq)]
pub struct UsagePoint {
    /// Metric name as sent.
    pub metric: String,
    /// What it measures.
    pub kind: PointKind,
    /// Value (for histograms, the sum).
    pub value: f64,
    /// Interval start.
    pub start_unix_nano: u64,
    /// Interval end.
    pub time_unix_nano: u64,
    /// Temporality.
    pub temporality: crate::input::Temporality,
    /// For input token points: whether the source's input count includes cache tokens.
    pub input_includes_cache: Option<bool>,
    /// Model.
    pub model: Option<String>,
    /// Session id.
    pub session_id: Option<String>,
    /// User id.
    pub user_id: Option<String>,
    /// Producing source.
    pub source: Source,
    /// Point attributes as received.
    pub attributes: Attributes,
    /// `service.name`.
    pub service_name: Option<String>,
}

/// Result of normalising a metrics batch.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MetricsOutput {
    /// Points of known series.
    pub points: Vec<UsagePoint>,
    /// Names of metrics that are not a known series (skipped).
    pub skipped: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default)]
/// Small identity used to disambiguate reused response IDs in one project.
pub struct CallScope {
    trace: u64,
    context: u64,
    reporter: u64,
    start: u64,
    end: u64,
}

impl CallScope {
    /// Capture only hashes and timestamps. No prompts or IDs are retained.
    #[must_use]
    pub fn of(s: &Span) -> Self {
        use std::hash::{DefaultHasher, Hash, Hasher};
        fn hash(v: impl Hash) -> u64 {
            let mut h = DefaultHasher::new();
            v.hash(&mut h);
            h.finish()
        }
        Self {
            trace: hash(&s.trace_id),
            context: hash((&s.service_name, &s.provider, &s.session_id)),
            reporter: if s.scope_name.is_empty() {
                0
            } else {
                hash(&s.scope_name)
            },
            start: s.start_unix_nano,
            end: s.end_unix_nano,
        }
    }

    /// Within the same service/provider/session a second reporter can wrap
    /// one call in an independent trace. Require actual time overlap there.
    #[must_use]
    pub fn matches(self, other: Self) -> bool {
        self.context == other.context
            && (self.trace == other.trace
                || (self.reporter != 0
                    && other.reporter != 0
                    && self.reporter != other.reporter
                    && self.start > 0
                    && other.start > 0
                    && self.start.max(other.start) < self.end.min(other.end)))
    }
}
