//! The logical model: what happened in a session, independent of how any source reports it.
//!
//! Workloads build [`Session`]s; source renderers turn one session into the exact payloads a
//! given SDK, framework or coding agent would send. Ids, times and token counts are decided
//! here once, so every rendering of a session describes the same calls.
//!
//! Token convention (the one the OTel GenAI semconv uses): `Usage::input` includes cache read
//! and cache write tokens, `Usage::output` includes reasoning tokens.

use std::sync::Arc;

use serde_json::Value as J;

/// Model provider of an LLM call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Provider {
    /// `OpenAI`.
    OpenAi,
    /// Anthropic.
    Anthropic,
    /// Google Gemini API.
    Gemini,
    /// AWS Bedrock.
    Bedrock,
    /// Cohere.
    Cohere,
    /// Ollama (local).
    Ollama,
    /// Mistral.
    Mistral,
}

impl Provider {
    /// `gen_ai.provider.name` value (genai v0.1.0 well-known values).
    #[must_use]
    pub const fn otel_name(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gcp.gemini",
            Self::Bedrock => "aws.bedrock",
            Self::Cohere => "cohere",
            Self::Ollama => "ollama",
            Self::Mistral => "mistral",
        }
    }

    /// Old `gen_ai.system` value (core semconv 1.36 and earlier).
    #[must_use]
    pub const fn legacy_system(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
            Self::Bedrock => "aws.bedrock",
            Self::Cohere => "cohere",
            Self::Ollama => "ollama",
            Self::Mistral => "mistral_ai",
        }
    }

    /// Host name of the provider API.
    #[must_use]
    pub const fn server_address(self) -> &'static str {
        match self {
            Self::OpenAi => "api.openai.com",
            Self::Anthropic => "api.anthropic.com",
            Self::Gemini => "generativelanguage.googleapis.com",
            Self::Bedrock => "bedrock-runtime.us-east-1.amazonaws.com",
            Self::Cohere => "api.cohere.com",
            Self::Ollama => "localhost",
            Self::Mistral => "api.mistral.ai",
        }
    }

    /// Whether the provider reports cache writes separately (Anthropic and Bedrock style).
    #[must_use]
    pub const fn reports_cache_write(self) -> bool {
        matches!(self, Self::Anthropic | Self::Bedrock)
    }
}

/// Message role.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    /// System or developer instructions.
    System,
    /// End user.
    User,
    /// Model.
    Assistant,
    /// Tool result.
    Tool,
}

impl Role {
    /// Lowercase role name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
        }
    }
}

/// One part of a message.
#[derive(Debug, Clone, PartialEq)]
pub enum Part {
    /// Plain text.
    Text(String),
    /// Model reasoning text.
    Reasoning(String),
    /// A tool call requested by the model.
    ToolCall {
        /// Provider tool call id.
        id: String,
        /// Tool name.
        name: String,
        /// Arguments object.
        arguments: J,
    },
    /// The result of a tool call, sent back to the model.
    ToolResult {
        /// Matching tool call id.
        id: String,
        /// Tool name.
        name: String,
        /// Result (often a long string).
        response: J,
    },
    /// Inline binary content (for example an image).
    Blob {
        /// `image`, `audio`, `video` or `document`.
        modality: String,
        /// MIME type.
        mime_type: String,
        /// Raw bytes.
        data: Vec<u8>,
    },
    /// Content referenced by URI.
    Uri {
        /// `image`, `audio`, `video` or `document`.
        modality: String,
        /// MIME type.
        mime_type: String,
        /// The URI.
        uri: String,
    },
}

/// One chat message.
#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    /// Role.
    pub role: Role,
    /// Parts in order.
    pub parts: Vec<Part>,
}

impl Message {
    /// A single-text message.
    #[must_use]
    pub fn text(role: Role, text: impl Into<String>) -> Self {
        Self {
            role,
            parts: vec![Part::Text(text.into())],
        }
    }

    /// All text parts joined (empty if none).
    #[must_use]
    pub fn joined_text(&self) -> String {
        let mut out = String::new();
        for p in &self.parts {
            if let Part::Text(t) = p {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(t);
            }
        }
        out
    }

    /// Tool calls in this message.
    pub fn tool_calls(&self) -> impl Iterator<Item = (&str, &str, &J)> {
        self.parts.iter().filter_map(|p| match p {
            Part::ToolCall {
                id,
                name,
                arguments,
            } => Some((id.as_str(), name.as_str(), arguments)),
            _ => None,
        })
    }
}

/// Shared message (histories repeat the same messages across calls).
pub type Msg = Arc<Message>;

/// A tool definition offered to the model.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolDef {
    /// Name.
    pub name: String,
    /// Description.
    pub description: String,
    /// JSON Schema of the parameters.
    pub parameters: J,
}

/// Token usage of one call.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    /// Input tokens including cache read and cache write.
    pub input: u64,
    /// Output tokens including reasoning.
    pub output: u64,
    /// Input tokens read from the prompt cache.
    pub cache_read: u64,
    /// Input tokens written to the prompt cache.
    pub cache_write: u64,
    /// Reasoning (thinking) tokens.
    pub reasoning: u64,
}

impl Usage {
    /// Input tokens that were neither read from nor written to the cache.
    #[must_use]
    pub const fn uncached_input(&self) -> u64 {
        self.input
            .saturating_sub(self.cache_read)
            .saturating_sub(self.cache_write)
    }

    /// Input plus output.
    #[must_use]
    pub const fn total(&self) -> u64 {
        self.input + self.output
    }

    /// Field-wise sum.
    pub fn add(&mut self, o: &Self) {
        self.input += o.input;
        self.output += o.output;
        self.cache_read += o.cache_read;
        self.cache_write += o.cache_write;
        self.reasoning += o.reasoning;
    }
}

/// Why a call failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorInfo {
    /// Short machine type, used as `error.type` (for example `rate_limit_error` or `500`).
    pub kind: String,
    /// Human message.
    pub message: String,
    /// HTTP status, when the error came from an API.
    pub http_status: Option<u16>,
}

/// Why the model stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Finish {
    /// Natural end.
    Stop,
    /// The model asked for tools.
    ToolCalls,
    /// Hit the token limit.
    Length,
    /// The caller cancelled a stream.
    Interrupted,
    /// The call failed.
    Error,
}

impl Finish {
    /// OpenAI-style finish reason.
    #[must_use]
    pub const fn openai(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::ToolCalls => "tool_calls",
            Self::Length => "length",
            Self::Interrupted => "interrupted",
            Self::Error => "error",
        }
    }

    /// Anthropic-style stop reason.
    #[must_use]
    pub const fn anthropic(self) -> &'static str {
        match self {
            Self::Stop => "end_turn",
            Self::ToolCalls => "tool_use",
            Self::Length => "max_tokens",
            Self::Interrupted => "interrupted",
            Self::Error => "error",
        }
    }

    /// OTel genai v0.1.0 finish reason (`tool_call`, singular).
    #[must_use]
    pub const fn otel(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::ToolCalls => "tool_call",
            Self::Length => "length",
            Self::Interrupted => "interrupted",
            Self::Error => "error",
        }
    }

    /// Finish reason the given provider reports natively.
    #[must_use]
    pub const fn native(self, p: Provider) -> &'static str {
        match p {
            Provider::Anthropic | Provider::Bedrock => self.anthropic(),
            Provider::Gemini => match self {
                Self::Stop | Self::ToolCalls => "STOP",
                Self::Length => "MAX_TOKENS",
                Self::Interrupted | Self::Error => "OTHER",
            },
            _ => self.openai(),
        }
    }
}

/// Ids of one span in the logical trace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ids {
    /// 16-byte trace id.
    pub trace_id: Vec<u8>,
    /// 8-byte span id.
    pub span_id: Vec<u8>,
    /// Parent span id, empty for a root.
    pub parent: Vec<u8>,
}

/// One LLM call.
#[derive(Debug, Clone)]
pub struct LlmCall {
    /// Span ids.
    pub ids: Ids,
    /// Start time.
    pub start_ns: u64,
    /// End time.
    pub end_ns: u64,
    /// Time to first token, for streamed calls.
    pub ttft_ns: Option<u64>,
    /// Streamed call.
    pub stream: bool,
    /// Provider.
    pub provider: Provider,
    /// Model asked for.
    pub request_model: String,
    /// Model that answered.
    pub response_model: String,
    /// Provider response id.
    pub response_id: String,
    /// Provider request id (HTTP header).
    pub request_id: String,
    /// System instructions.
    pub system: Option<Arc<String>>,
    /// Tool definitions offered.
    pub tools: Arc<Vec<ToolDef>>,
    /// Full input history sent with this call.
    pub input: Vec<Msg>,
    /// Model output; `None` when the call failed.
    pub output: Option<Msg>,
    /// Finish reason.
    pub finish: Finish,
    /// Token usage; `None` when the provider gave none (error, cancelled stream).
    pub usage: Option<Usage>,
    /// Failure, if any.
    pub error: Option<ErrorInfo>,
    /// Sampling temperature.
    pub temperature: f64,
    /// Max output tokens.
    pub max_tokens: u64,
    /// Cost in USD from the illustrative price table in [`crate::price`].
    pub cost_usd: f64,
    /// Name of the agent that made the call.
    pub agent: Option<String>,
    /// Retry attempt number, from 1.
    pub attempt: u32,
}

/// One tool execution.
#[derive(Debug, Clone)]
pub struct ToolExec {
    /// Span ids.
    pub ids: Ids,
    /// Start time.
    pub start_ns: u64,
    /// End time.
    pub end_ns: u64,
    /// Tool call id from the model.
    pub call_id: String,
    /// Tool name.
    pub name: String,
    /// Tool description.
    pub description: String,
    /// Arguments.
    pub arguments: J,
    /// Result (string or object).
    pub result: J,
    /// Failure, if any.
    pub error: Option<ErrorInfo>,
    /// Agent that called the tool.
    pub agent: Option<String>,
    /// A sub-agent run inside this tool (agent-as-tool, Task tool, handoff).
    pub subagent: Option<Box<AgentRun>>,
    /// Lines added and removed, for edit tools.
    pub lines_changed: Option<(u64, u64)>,
}

/// A handoff of control from one agent to another.
#[derive(Debug, Clone)]
pub struct Handoff {
    /// Span ids.
    pub ids: Ids,
    /// Time.
    pub at_ns: u64,
    /// From agent.
    pub from: String,
    /// To agent.
    pub to: String,
}

/// A guardrail check.
#[derive(Debug, Clone)]
pub struct Guardrail {
    /// Span ids.
    pub ids: Ids,
    /// Start time.
    pub start_ns: u64,
    /// End time.
    pub end_ns: u64,
    /// Name.
    pub name: String,
    /// Whether it fired.
    pub triggered: bool,
}

/// One step inside an agent run.
#[derive(Debug, Clone)]
pub enum Op {
    /// LLM call.
    Llm(LlmCall),
    /// Tool execution.
    Tool(ToolExec),
    /// Handoff.
    Handoff(Handoff),
    /// Guardrail.
    Guardrail(Guardrail),
    /// Nested agent run that is not inside a tool (sequential multi-agent flows).
    Agent(AgentRun),
}

/// One agent run (or the implicit app code around plain LLM calls).
#[derive(Debug, Clone)]
pub struct AgentRun {
    /// Span ids.
    pub ids: Ids,
    /// Start time.
    pub start_ns: u64,
    /// End time.
    pub end_ns: u64,
    /// Agent name.
    pub name: String,
    /// Stable agent id.
    pub id: String,
    /// Description.
    pub description: String,
    /// Model the agent uses.
    pub model: String,
    /// Steps in order.
    pub ops: Vec<Op>,
    /// Whether this is a real agent framework run. `false` for plain SDK calls, where
    /// renderers emit no agent span.
    pub is_agent: bool,
    /// Agent id used by coding agents for sub-agents (`agent_id`).
    pub agent_key: Option<String>,
    /// Parent agent key.
    pub parent_agent_key: Option<String>,
    /// Sub-agent type (`general-purpose`, `Explore`...).
    pub agent_type: Option<String>,
}

impl AgentRun {
    /// All LLM calls in this run and nested runs, depth first.
    #[must_use]
    pub fn llm_calls(&self) -> Vec<&LlmCall> {
        let mut out = Vec::new();
        self.walk(&mut |op| {
            if let Op::Llm(c) = op {
                out.push(c);
            }
        });
        out
    }

    /// All tool executions in this run and nested runs, depth first.
    #[must_use]
    pub fn tools(&self) -> Vec<&ToolExec> {
        let mut out = Vec::new();
        self.walk(&mut |op| {
            if let Op::Tool(t) = op {
                out.push(t);
            }
        });
        out
    }

    /// Visit every op, depth first, entering sub-agents.
    pub fn walk<'a>(&'a self, f: &mut dyn FnMut(&'a Op)) {
        for op in &self.ops {
            f(op);
            match op {
                Op::Tool(t) => {
                    if let Some(sub) = &t.subagent {
                        sub.walk(f);
                    }
                }
                Op::Agent(a) => a.walk(f),
                _ => {}
            }
        }
    }

    /// Number of agent runs (this one if it is an agent, plus nested).
    #[must_use]
    pub fn agent_count(&self) -> u64 {
        let mut n = u64::from(self.is_agent);
        self.walk(&mut |op| match op {
            Op::Agent(a) if a.is_agent => n += 1,
            Op::Tool(t) if t.subagent.as_ref().is_some_and(|s| s.is_agent) => {
                n += 1;
            }
            _ => {}
        });
        n
    }

    /// LLM calls made by this run itself (not by nested runs).
    #[must_use]
    pub fn llm_calls_direct(&self) -> Vec<&LlmCall> {
        self.ops
            .iter()
            .filter_map(|o| match o {
                Op::Llm(c) => Some(c),
                _ => None,
            })
            .collect()
    }

    /// Summed usage of this run's own LLM calls.
    #[must_use]
    pub fn usage_direct(&self) -> Usage {
        let mut u = Usage::default();
        for c in self.llm_calls_direct() {
            if let Some(x) = &c.usage {
                u.add(x);
            }
        }
        u
    }

    /// Summed usage of all LLM calls.
    #[must_use]
    pub fn usage(&self) -> Usage {
        let mut u = Usage::default();
        for c in self.llm_calls() {
            if let Some(x) = &c.usage {
                u.add(x);
            }
        }
        u
    }
}

/// One user turn: one trace.
#[derive(Debug, Clone)]
pub struct Turn {
    /// Prompt id (coding agents).
    pub prompt_id: String,
    /// The user message that started the turn.
    pub user_message: Msg,
    /// The root run.
    pub root: AgentRun,
}

/// One session (conversation, chat thread, coding-agent session).
#[derive(Debug, Clone)]
pub struct Session {
    /// Workload that produced it.
    pub workload: &'static str,
    /// App or service name.
    pub app: String,
    /// Conversation or session id.
    pub conversation_id: String,
    /// End user id.
    pub user_id: String,
    /// Working directory (coding agents).
    pub cwd: String,
    /// Start time.
    pub start_ns: u64,
    /// End time.
    pub end_ns: u64,
    /// Turns in order.
    pub turns: Vec<Turn>,
}

impl Session {
    /// All LLM calls in time order.
    #[must_use]
    pub fn llm_calls(&self) -> Vec<&LlmCall> {
        self.turns.iter().flat_map(|t| t.root.llm_calls()).collect()
    }

    /// All tool executions.
    #[must_use]
    pub fn tools(&self) -> Vec<&ToolExec> {
        self.turns.iter().flat_map(|t| t.root.tools()).collect()
    }

    /// Summed usage.
    #[must_use]
    pub fn usage(&self) -> Usage {
        let mut u = Usage::default();
        for t in &self.turns {
            u.add(&t.root.usage());
        }
        u
    }

    /// Summed cost of all calls.
    #[must_use]
    pub fn cost_usd(&self) -> f64 {
        self.llm_calls().iter().map(|c| c.cost_usd).sum()
    }
}
