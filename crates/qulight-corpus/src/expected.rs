//! What a correct normaliser must extract from a rendered bundle.
//!
//! Values follow the OTel GenAI convention whatever the source's own convention is: input
//! tokens include cache read and cache write, output tokens include reasoning. A field is
//! `null` when the source does not carry that information at all (for example Gemini CLI has
//! no cache-write count), so a normaliser must not invent it.

use std::collections::BTreeSet;

use serde_json::{Value as J, json};

use crate::emit::Counts;
use crate::model::{Part, Session};

/// What a source carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "a plain capability table reads best as flags"
)]
pub struct Caps {
    /// Message content is present.
    pub content: bool,
    /// Cache read tokens are reported.
    pub cache_read: bool,
    /// Cache write tokens are reported.
    pub cache_write: bool,
    /// Reasoning tokens are reported separately.
    pub reasoning: bool,
    /// Cost is reported.
    pub cost: bool,
    /// The conversation or session id is on the wire.
    pub conversation_id: bool,
    /// Tool executions are reported.
    pub tools: bool,
    /// Failed LLM calls are reported.
    pub failed_calls: bool,
    /// Per-call token counts are reported (false for aggregate-only sources).
    pub tokens: bool,
}

impl Caps {
    /// Everything on.
    pub const FULL: Self = Self {
        content: true,
        cache_read: true,
        cache_write: true,
        reasoning: true,
        cost: false,
        conversation_id: true,
        tools: true,
        failed_calls: true,
        tokens: true,
    };
}

/// Expected values for one fixture.
#[derive(Debug, Clone)]
pub struct Expected {
    /// Source id.
    pub source: String,
    /// Capabilities used to compute the values.
    pub caps: Caps,
    /// Sessions in the fixture.
    pub sessions: Vec<SessionExpect>,
    /// Record counts per signal.
    pub counts: Counts,
    /// Free-form notes for test authors.
    pub notes: Vec<String>,
}

/// Expected values for one session.
#[derive(Debug, Clone)]
pub struct SessionExpect {
    /// Conversation id, if the source carries one.
    pub conversation_id: Option<String>,
    /// Number of traces (turns).
    pub traces: u64,
    /// Successful LLM calls.
    pub llm_calls: u64,
    /// Failed LLM calls (if reported).
    pub failed_llm_calls: Option<u64>,
    /// Tool executions (if reported).
    pub tool_calls: Option<u64>,
    /// Failed tool executions (if reported).
    pub failed_tool_calls: Option<u64>,
    /// Agent runs.
    pub agent_runs: u64,
    /// Input tokens incl. cache.
    pub input_tokens: Option<u64>,
    /// Output tokens incl. reasoning.
    pub output_tokens: Option<u64>,
    /// Cache read tokens.
    pub cache_read_tokens: Option<u64>,
    /// Cache write tokens.
    pub cache_write_tokens: Option<u64>,
    /// Reasoning tokens.
    pub reasoning_tokens: Option<u64>,
    /// Cost in USD (illustrative prices).
    pub cost_usd: Option<f64>,
    /// Models used.
    pub models: Vec<String>,
    /// Distinct messages (content-deduplicated), when content is captured.
    pub unique_messages: Option<u64>,
    /// Messages sent in total across all calls (history resends counted each time).
    pub message_sends: Option<u64>,
}

fn part_key(p: &Part) -> String {
    match p {
        Part::Text(t) => format!("t:{t}"),
        Part::Reasoning(t) => format!("r:{t}"),
        Part::ToolCall {
            id,
            name,
            arguments,
        } => format!("c:{id}:{name}:{arguments}"),
        Part::ToolResult { id, response, .. } => format!("res:{id}:{response}"),
        Part::Blob {
            mime_type, data, ..
        } => format!(
            "b:{mime_type}:{}",
            crate::rng::fnv1a(&String::from_utf8_lossy(data))
        ),
        Part::Uri { uri, .. } => format!("u:{uri}"),
    }
}

impl SessionExpect {
    /// Expected values of a session under the given capabilities.
    #[must_use]
    pub fn of(s: &Session, caps: Caps) -> Self {
        let calls = s.llm_calls();
        let ok: Vec<_> = calls.iter().filter(|c| c.error.is_none()).collect();
        let failed = calls.len() as u64 - ok.len() as u64;
        let tools = s.tools();
        let u = s.usage();
        let mut models = BTreeSet::new();
        let mut uniq = BTreeSet::new();
        let mut sends = 0u64;
        for c in &calls {
            models.insert(c.request_model.clone());
            if let Some(sys) = &c.system {
                uniq.insert(format!("s:{sys}"));
            }
            for m in &c.input {
                sends += 1;
                uniq.insert(format!(
                    "{}|{}",
                    m.role.as_str(),
                    m.parts.iter().map(part_key).collect::<Vec<_>>().join("|")
                ));
            }
            if let Some(m) = &c.output {
                sends += 1;
                uniq.insert(format!(
                    "{}|{}",
                    m.role.as_str(),
                    m.parts.iter().map(part_key).collect::<Vec<_>>().join("|")
                ));
            }
        }
        let agent_runs = s.turns.iter().map(|t| t.root.agent_count()).sum();
        let tok = |v: u64, on: bool| (caps.tokens && on).then_some(v);
        Self {
            conversation_id: caps.conversation_id.then(|| s.conversation_id.clone()),
            traces: s.turns.len() as u64,
            llm_calls: ok.len() as u64,
            failed_llm_calls: caps.failed_calls.then_some(failed),
            tool_calls: caps.tools.then_some(tools.len() as u64),
            failed_tool_calls: caps
                .tools
                .then(|| tools.iter().filter(|t| t.error.is_some()).count() as u64),
            agent_runs,
            input_tokens: tok(u.input, true),
            output_tokens: tok(u.output, true),
            cache_read_tokens: tok(u.cache_read, caps.cache_read),
            cache_write_tokens: tok(u.cache_write, caps.cache_write),
            reasoning_tokens: tok(u.reasoning, caps.reasoning),
            cost_usd: caps.cost.then(|| round8(s.cost_usd())),
            models: models.into_iter().collect(),
            unique_messages: caps.content.then_some(uniq.len() as u64),
            message_sends: caps.content.then_some(sends),
        }
    }

    /// JSON form.
    #[must_use]
    pub fn to_json(&self) -> J {
        json!({
            "conversation_id": self.conversation_id,
            "traces": self.traces,
            "llm_calls": self.llm_calls,
            "failed_llm_calls": self.failed_llm_calls,
            "tool_calls": self.tool_calls,
            "failed_tool_calls": self.failed_tool_calls,
            "agent_runs": self.agent_runs,
            "tokens": {
                "input": self.input_tokens,
                "output": self.output_tokens,
                "cache_read": self.cache_read_tokens,
                "cache_write": self.cache_write_tokens,
                "reasoning": self.reasoning_tokens,
            },
            "cost_usd": self.cost_usd,
            "models": self.models,
            "unique_messages": self.unique_messages,
            "message_sends": self.message_sends,
        })
    }
}

/// Round to 8 decimals (the precision of the illustrative prices).
#[must_use]
pub fn round8(v: f64) -> f64 {
    (v * 1e8).round() / 1e8
}

impl Expected {
    /// Expected values for sessions rendered by `source` with `caps`.
    #[must_use]
    pub fn new(source: &str, sessions: &[Session], caps: Caps) -> Self {
        Self {
            source: source.to_owned(),
            caps,
            sessions: sessions
                .iter()
                .map(|s| SessionExpect::of(s, caps))
                .collect(),
            counts: Counts::default(),
            notes: Vec::new(),
        }
    }

    /// Add a note.
    #[must_use]
    pub fn note(mut self, n: &str) -> Self {
        self.notes.push(n.to_owned());
        self
    }

    /// JSON form.
    #[must_use]
    pub fn to_json(&self) -> J {
        json!({
            "source": self.source,
            "token_convention": "input includes cache read and cache write; output includes reasoning (OTel GenAI)",
            "carries": {
                "content": self.caps.content,
                "cache_read": self.caps.cache_read,
                "cache_write": self.caps.cache_write,
                "reasoning": self.caps.reasoning,
                "cost": self.caps.cost,
                "conversation_id": self.caps.conversation_id,
                "tools": self.caps.tools,
                "failed_calls": self.caps.failed_calls,
                "tokens": self.caps.tokens,
            },
            "records": {
                "spans": self.counts.spans,
                "log_records": self.counts.log_records,
                "metric_points": self.counts.metric_points,
                "other": self.counts.other_records,
            },
            "sessions": self.sessions.iter().map(SessionExpect::to_json).collect::<Vec<_>>(),
            "notes": self.notes,
        })
    }
}
