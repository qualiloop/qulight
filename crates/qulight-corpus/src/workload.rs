//! Workloads: seeded generators of logical sessions.
//!
//! Each workload represents a usage pattern, such as a single call, a chat with
//! growing history, a tool loop, an agent with sub-agents, a multi-agent flow with handoffs,
//! a coding-agent session, a call with large bodies, failures, and streaming.

use std::fmt::Write as _;
use std::sync::Arc;

use serde_json::{Value as J, json};

use crate::model::{
    AgentRun, ErrorInfo, Finish, Guardrail, Handoff, Ids, LlmCall, Message, Msg, Op, Part,
    Provider, Role, Session, ToolDef, ToolExec, Turn, Usage,
};
use crate::rng::Rng;
use crate::text;
use crate::time::NS_PER_MS;

/// Shape of a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Workload {
    /// One LLM call, no tools.
    Single,
    /// A chat of several turns, each call resending the full history.
    MultiTurn,
    /// A long chat (20 to 30 turns).
    LongChat,
    /// One agent run with tool calls.
    ToolLoop,
    /// An orchestrator agent that calls sub-agents through tools.
    SubAgents,
    /// Sequential agents with a guardrail and a handoff (crews, swarms, workflows).
    MultiAgent,
    /// A coding-agent session: big system prompt, many tool calls, caching, maybe a sub-agent.
    Coding,
    /// A tool result over 64 KB plus image (blob) and URI message parts.
    LargeBody,
    /// A rate-limited call that is retried, and a failing tool.
    Errors,
    /// A streamed call with time to first token, then a cancelled stream without usage.
    Streaming,
}

impl Workload {
    /// All workloads.
    pub const ALL: [Self; 10] = [
        Self::Single,
        Self::MultiTurn,
        Self::LongChat,
        Self::ToolLoop,
        Self::SubAgents,
        Self::MultiAgent,
        Self::Coding,
        Self::LargeBody,
        Self::Errors,
        Self::Streaming,
    ];

    /// Short name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Single => "single",
            Self::MultiTurn => "multi_turn",
            Self::LongChat => "long_chat",
            Self::ToolLoop => "tool_loop",
            Self::SubAgents => "sub_agents",
            Self::MultiAgent => "multi_agent",
            Self::Coding => "coding",
            Self::LargeBody => "large_body",
            Self::Errors => "errors",
            Self::Streaming => "streaming",
        }
    }
}

/// Settings for one generated session.
#[derive(Debug, Clone)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent switches, each read on its own"
)]
pub struct Params {
    /// Model provider.
    pub provider: Provider,
    /// Request model.
    pub model: String,
    /// App (service) name.
    pub app: String,
    /// Prompt caching in use.
    pub cache: bool,
    /// Reasoning model (adds reasoning tokens and parts).
    pub reasoning: bool,
    /// Session start time.
    pub start_ns: u64,
    /// Coding-agent tool set and prompts instead of the general assistant ones.
    pub coding: bool,
    /// Force a sub-agent in coding sessions.
    pub coding_subagent: bool,
    /// Number of turns for chats (`None` = workload default).
    pub turns: Option<u32>,
    /// Scale for text sizes in percent (100 = normal). Fixtures use smaller text.
    pub text_scale: u64,
}

impl Params {
    /// Defaults for a provider and app.
    #[must_use]
    pub fn new(provider: Provider, model: &str, app: &str, start_ns: u64) -> Self {
        Self {
            provider,
            model: model.to_owned(),
            app: app.to_owned(),
            cache: true,
            reasoning: false,
            start_ns,
            coding: false,
            coding_subagent: false,
            turns: None,
            text_scale: 100,
        }
    }
}

/// Rough token estimate: 4 characters per token.
#[must_use]
pub fn tokens_of(chars: usize) -> u64 {
    (chars as u64).div_ceil(4)
}

fn message_tokens(m: &Message) -> u64 {
    let mut t = 4;
    for p in &m.parts {
        t += match p {
            Part::Text(s) | Part::Reasoning(s) => tokens_of(s.len()),
            Part::ToolCall {
                name, arguments, ..
            } => tokens_of(name.len() + arguments.to_string().len()) + 6,
            Part::ToolResult { response, .. } => match response {
                J::String(s) => tokens_of(s.len()) + 6,
                other => tokens_of(other.to_string().len()) + 6,
            },
            Part::Blob { data, .. } => 850 + data.len() as u64 / 1000,
            Part::Uri { uri, .. } => 850 + tokens_of(uri.len()),
        };
    }
    t
}

/// Model the provider reports for a requested model.
#[must_use]
pub fn response_model(model: &str) -> String {
    match model {
        "gpt-4o" => "gpt-4o-2024-08-06".to_owned(),
        "gpt-4o-mini" => "gpt-4o-mini-2024-07-18".to_owned(),
        "claude-sonnet-4-5" => "claude-sonnet-4-5-20250929".to_owned(),
        "claude-haiku-4-5" => "claude-haiku-4-5-20251001".to_owned(),
        "claude-opus-4-5" => "claude-opus-4-5-20251101".to_owned(),
        other => other.to_owned(),
    }
}

/// A conversation thread as one agent sees it.
#[derive(Debug, Clone)]
struct Thread {
    system: Option<Arc<String>>,
    tools: Arc<Vec<ToolDef>>,
    history: Vec<Msg>,
    cached: u64,
    agent: Option<String>,
    model: String,
}

struct Gen<'a> {
    rng: Rng,
    p: &'a Params,
    now: u64,
    trace_id: Vec<u8>,
}

impl Gen<'_> {
    fn ids(&mut self, parent: &[u8]) -> Ids {
        Ids {
            trace_id: self.trace_id.clone(),
            span_id: self.rng.span_id(),
            parent: parent.to_vec(),
        }
    }

    fn advance_ms(&mut self, lo: u64, hi: u64) {
        self.now += self.rng.range(lo, hi) * NS_PER_MS;
    }

    fn scaled(&mut self, lo: u64, hi: u64) -> usize {
        let v = self.rng.log_range(lo, hi) * self.p.text_scale / 100;
        usize::try_from(v.max(8)).unwrap_or(usize::MAX)
    }

    fn tool_call_id(&mut self) -> String {
        match self.p.provider {
            Provider::Anthropic | Provider::Bedrock => format!("toolu_01{}", self.rng.alnum(22)),
            Provider::Gemini => format!("adk-{}", self.rng.uuid()),
            _ => format!("call_{}", self.rng.alnum(24)),
        }
    }

    fn response_id(&mut self) -> String {
        match self.p.provider {
            Provider::Anthropic => format!("msg_01{}", self.rng.alnum(22)),
            Provider::Bedrock => self.rng.uuid(),
            Provider::Gemini => self.rng.alnum(24),
            _ => format!("chatcmpl-{}", self.rng.alnum(29)),
        }
    }

    fn thread(&self, system: Option<String>, tools: Vec<ToolDef>, agent: Option<&str>) -> Thread {
        Thread {
            system: system.map(Arc::new),
            tools: Arc::new(tools),
            history: Vec::new(),
            cached: 0,
            agent: agent.map(str::to_owned),
            model: self.p.model.clone(),
        }
    }

    fn prompt_tokens(th: &Thread) -> u64 {
        let sys = th.system.as_ref().map_or(0, |s| tokens_of(s.len()) + 4);
        let tools: u64 = th
            .tools
            .iter()
            .map(|t| tokens_of(t.name.len() + t.description.len() + t.parameters.to_string().len()))
            .sum();
        sys + tools + th.history.iter().map(|m| message_tokens(m)).sum::<u64>()
    }

    fn usage_for(&mut self, th: &mut Thread, output: &Message) -> Usage {
        let input = Self::prompt_tokens(th).max(1);
        let reasoning = if self.p.reasoning {
            self.rng.log_range(64, 2048)
        } else {
            0
        };
        let out = (message_tokens(output) - 4).max(1) + reasoning;
        let (mut cache_read, mut cache_write) = (0, 0);
        if self.p.cache {
            if self.p.provider.reports_cache_write() {
                cache_read = th.cached.min(input);
                if input >= 1024 {
                    let tail = self.rng.range(3, 40).min(input - cache_read);
                    cache_write = input - cache_read - tail;
                }
                th.cached = cache_read + cache_write;
            } else {
                if th.cached >= 1024 {
                    cache_read = (th.cached.min(input) / 128) * 128;
                }
                th.cached = input;
            }
        }
        Usage {
            input,
            output: out,
            cache_read,
            cache_write,
            reasoning,
        }
    }

    /// One successful call. Appends `output` to the thread history.
    fn call(&mut self, th: &mut Thread, parent: &[u8], output: Message, finish: Finish) -> LlmCall {
        let mut output = output;
        let usage = self.usage_for(th, &output);
        if self.p.reasoning && usage.reasoning > 0 {
            let chars = usize::try_from(usage.reasoning.min(400) * 4).unwrap_or(1600);
            let r = text::prose(&mut self.rng, chars);
            output.parts.insert(0, Part::Reasoning(r));
        }
        let start = self.now;
        let ttft = self.rng.range(180, 900) * NS_PER_MS;
        let gen_ms = usage.output * self.rng.range(8, 22) + usage.input / 200;
        let end = start + ttft + gen_ms * NS_PER_MS;
        self.now = end;
        self.advance_ms(1, 25);
        let ids = self.ids(parent);
        let call = LlmCall {
            ids,
            start_ns: start,
            end_ns: end,
            ttft_ns: Some(ttft),
            stream: false,
            provider: self.p.provider,
            request_model: th.model.clone(),
            response_model: response_model(&th.model),
            response_id: self.response_id(),
            request_id: format!("req_{}", self.rng.alnum(24)),
            system: th.system.clone(),
            tools: Arc::clone(&th.tools),
            input: th.history.clone(),
            output: None,
            finish,
            usage: Some(usage),
            error: None,
            temperature: [0.0, 0.2, 0.7, 1.0][self.rng.index(4)],
            max_tokens: [1024, 4096, 8192, 32000][self.rng.index(4)],
            cost_usd: crate::price::cost(&th.model, &usage),
            agent: th.agent.clone(),
            attempt: 1,
        };
        let out = Arc::new(output);
        th.history.push(Arc::clone(&out));
        LlmCall {
            output: Some(out),
            ..call
        }
    }

    /// A failed call (no output, no usage). History is unchanged.
    fn failed_call(&mut self, th: &Thread, parent: &[u8], error: ErrorInfo) -> LlmCall {
        let start = self.now;
        let end = start + self.rng.range(80, 1500) * NS_PER_MS;
        self.now = end;
        let ids = self.ids(parent);
        LlmCall {
            ids,
            start_ns: start,
            end_ns: end,
            ttft_ns: None,
            stream: false,
            provider: self.p.provider,
            request_model: th.model.clone(),
            response_model: String::new(),
            response_id: String::new(),
            request_id: format!("req_{}", self.rng.alnum(24)),
            system: th.system.clone(),
            tools: Arc::clone(&th.tools),
            input: th.history.clone(),
            output: None,
            finish: Finish::Error,
            usage: None,
            error: Some(error),
            temperature: 0.2,
            max_tokens: 4096,
            cost_usd: 0.0,
            agent: th.agent.clone(),
            attempt: 1,
        }
    }

    #[allow(
        clippy::unused_self,
        reason = "a method like the other message builders on Gen"
    )]
    fn user(&mut self, th: &mut Thread, text: String) -> Msg {
        let m = Arc::new(Message::text(Role::User, text));
        th.history.push(Arc::clone(&m));
        m
    }

    fn answer_text(&mut self) -> String {
        let n = self.scaled(120, 2400);
        text::answer(&mut self.rng, n)
    }

    fn tool_round(
        &mut self,
        th: &mut Thread,
        parent: &[u8],
        calls: &[(String, J)],
    ) -> (LlmCall, Vec<(String, String, J)>) {
        let mut parts = Vec::new();
        if self.rng.percent(30) {
            parts.push(Part::Text(text::sentence(&mut self.rng)));
        }
        let mut issued = Vec::new();
        for (name, args) in calls {
            let id = self.tool_call_id();
            parts.push(Part::ToolCall {
                id: id.clone(),
                name: name.clone(),
                arguments: args.clone(),
            });
            issued.push((id, name.clone(), args.clone()));
        }
        let msg = Message {
            role: Role::Assistant,
            parts,
        };
        (self.call(th, parent, msg, Finish::ToolCalls), issued)
    }

    /// Run a tool and append its result to the thread.
    #[allow(
        clippy::too_many_arguments,
        reason = "internal helper; a struct would only move the same list"
    )]
    fn exec_tool(
        &mut self,
        th: &mut Thread,
        parent: &[u8],
        id: &str,
        name: &str,
        args: J,
        result: J,
        error: Option<ErrorInfo>,
    ) -> ToolExec {
        let start = self.now;
        let dur = match name {
            "Bash" | "run_shell_command" => self.rng.range(300, 30_000),
            "Read" | "Edit" | "Write" | "Glob" => self.rng.range(2, 60),
            _ => self.rng.range(20, 1800),
        };
        let end = start + dur * NS_PER_MS;
        self.now = end;
        self.advance_ms(1, 10);
        let description = tool_description(name);
        let ids = self.ids(parent);
        let shown = error.as_ref().map_or_else(
            || result.clone(),
            |e| J::String(format!("Error: {}", e.message)),
        );
        th.history.push(Arc::new(Message {
            role: Role::Tool,
            parts: vec![Part::ToolResult {
                id: id.to_owned(),
                name: name.to_owned(),
                response: shown,
            }],
        }));
        let lines_changed = match name {
            "Edit" => Some((self.rng.range(1, 40), self.rng.range(0, 25))),
            "Write" => Some((self.rng.range(10, 200), 0)),
            _ => None,
        };
        ToolExec {
            ids,
            start_ns: start,
            end_ns: end,
            call_id: id.to_owned(),
            name: name.to_owned(),
            description,
            arguments: args,
            result,
            error,
            agent: th.agent.clone(),
            subagent: None,
            lines_changed,
        }
    }

    fn agent_run(&mut self, parent: &[u8], name: &str) -> AgentRun {
        let ids = self.ids(parent);
        AgentRun {
            ids,
            start_ns: self.now,
            end_ns: self.now,
            name: name.to_owned(),
            id: format!("agent_{}", self.rng.hex(6)),
            description: format!("Handles {} requests", name.replace('_', " ")),
            model: self.p.model.clone(),
            ops: Vec::new(),
            is_agent: true,
            agent_key: None,
            parent_agent_key: None,
            agent_type: None,
        }
    }

    fn general_tool_call(&mut self) -> (String, J) {
        match self.rng.below(4) {
            0 => (
                "get_weather".to_owned(),
                json!({ "city": *self.rng.pick(&["Paris", "Berlin", "Lisbon", "Tokyo", "Austin"]) }),
            ),
            1 => (
                "lookup_order".to_owned(),
                json!({ "order_id": format!("A{}", self.rng.range(1000, 99_999)) }),
            ),
            2 => {
                let q = text::sentence(&mut self.rng);
                ("search_docs".to_owned(), json!({ "query": q, "top_k": 3 }))
            }
            _ => (
                "create_ticket".to_owned(),
                json!({ "title": text::sentence(&mut self.rng), "priority": *self.rng.pick(&["low", "normal", "high"]) }),
            ),
        }
    }

    fn general_tool_result(&mut self, name: &str, args: &J) -> J {
        match name {
            "get_weather" => json!({
                "city": args["city"],
                "temp_c": self.rng.range(0, 34),
                "condition": *self.rng.pick(&["sunny", "cloudy", "rain", "snow"]),
                "humidity": self.rng.range(20, 95),
            }),
            "lookup_order" => json!({
                "order_id": args["order_id"],
                "status": *self.rng.pick(&["shipped", "processing", "delivered", "returned"]),
                "items": self.rng.range(1, 6),
                "total_usd": self.rng.range(500, 90_000) / 100,
                "eta": "2026-12-09",
            }),
            "search_docs" => {
                let n = self.rng.range(2, 4);
                let docs: Vec<J> = (0..n)
                    .map(|i| {
                        let len = self.scaled(300, 3000);
                        json!({
                            "id": format!("doc-{}", self.rng.range(100, 9999)),
                            "score": f64::from(u32::try_from(90 - i * 7).unwrap_or(0)) / 100.0,
                            "text": text::prose(&mut self.rng, len),
                        })
                    })
                    .collect();
                J::Array(docs)
            }
            _ => {
                json!({ "ticket_id": format!("T-{}", self.rng.range(10_000, 99_999)), "created": true })
            }
        }
    }

    fn coding_tool_call(&mut self) -> (String, J) {
        match self.rng.weighted(&[30, 15, 20, 15, 10, 10]) {
            0 => (
                "Read".to_owned(),
                json!({ "file_path": text::file_path(&mut self.rng) }),
            ),
            1 => {
                let old = text::code(&mut self.rng, 120);
                let new = text::code(&mut self.rng, 160);
                (
                    "Edit".to_owned(),
                    json!({ "file_path": text::file_path(&mut self.rng), "old_string": old, "new_string": new }),
                )
            }
            2 => {
                let cmd = text::shell_command(&mut self.rng);
                (
                    "Bash".to_owned(),
                    json!({ "command": cmd, "description": "Run the command" }),
                )
            }
            3 => (
                "Grep".to_owned(),
                json!({ "pattern": *self.rng.pick(&["TODO", "fn parse", "unwrap()", "retry"]), "path": "src" }),
            ),
            4 => (
                "Glob".to_owned(),
                json!({ "pattern": *self.rng.pick(&["**/*.rs", "src/**/*.ts", "tests/*.py"]) }),
            ),
            _ => {
                let len = self.scaled(400, 6000);
                let content = text::code(&mut self.rng, len);
                (
                    "Write".to_owned(),
                    json!({ "file_path": text::file_path(&mut self.rng), "content": content }),
                )
            }
        }
    }

    fn coding_tool_result(&mut self, name: &str, args: &J) -> J {
        match name {
            "Read" => {
                let len = self.scaled(800, 30_000);
                let code = text::code(&mut self.rng, len);
                let mut numbered = String::with_capacity(code.len() + code.len() / 4);
                for (i, l) in code.lines().enumerate() {
                    let _ = writeln!(numbered, "{:>6}\t{l}", i + 1);
                }
                J::String(numbered)
            }
            "Edit" => J::String(format!(
                "The file {} has been updated.",
                args["file_path"].as_str().unwrap_or("file")
            )),
            "Write" => J::String(format!(
                "File created successfully at: {}",
                args["file_path"].as_str().unwrap_or("file")
            )),
            "Bash" => {
                let len = self.scaled(100, 8000);
                J::String(text::shell_output(&mut self.rng, len))
            }
            "Grep" => {
                let n = self.rng.range(1, 25);
                let lines: Vec<String> = (0..n)
                    .map(|_| {
                        format!(
                            "{}:{}:{}",
                            text::file_path(&mut self.rng),
                            self.rng.range(1, 800),
                            text::sentence(&mut self.rng)
                        )
                    })
                    .collect();
                J::String(lines.join("\n"))
            }
            _ => {
                let n = self.rng.range(1, 30);
                let files: Vec<String> = (0..n).map(|_| text::file_path(&mut self.rng)).collect();
                J::String(files.join("\n"))
            }
        }
    }
}

/// Description of a tool by name.
#[must_use]
pub fn tool_description(name: &str) -> String {
    match name {
        "get_weather" => "Get the current weather for a city.",
        "lookup_order" => "Look up an order by id.",
        "search_docs" => "Search the knowledge base.",
        "create_ticket" => "Create a support ticket.",
        "Read" => "Reads a file from the local filesystem.",
        "Edit" => "Performs exact string replacements in files.",
        "Write" => "Writes a file to the local filesystem.",
        "Bash" => "Executes a given bash command.",
        "Grep" => "Searches file contents with a regular expression.",
        "Glob" => "Finds files by glob pattern.",
        "Task" => "Launch a sub-agent to handle a task.",
        "research_agent" => "Delegate research to the research agent.",
        "writer_agent" => "Delegate writing to the writer agent.",
        _ => "A tool.",
    }
    .to_owned()
}

fn general_tools() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "get_weather".into(),
            description: tool_description("get_weather"),
            parameters: json!({"type":"object","properties":{"city":{"type":"string","description":"City name"}},"required":["city"]}),
        },
        ToolDef {
            name: "lookup_order".into(),
            description: tool_description("lookup_order"),
            parameters: json!({"type":"object","properties":{"order_id":{"type":"string"}},"required":["order_id"]}),
        },
        ToolDef {
            name: "search_docs".into(),
            description: tool_description("search_docs"),
            parameters: json!({"type":"object","properties":{"query":{"type":"string"},"top_k":{"type":"integer","default":3}},"required":["query"]}),
        },
        ToolDef {
            name: "create_ticket".into(),
            description: tool_description("create_ticket"),
            parameters: json!({"type":"object","properties":{"title":{"type":"string"},"priority":{"type":"string","enum":["low","normal","high"]}},"required":["title"]}),
        },
    ]
}

/// The coding-agent tool set (names follow Claude Code's built-in tools).
#[must_use]
pub fn coding_tools() -> Vec<ToolDef> {
    let mut v: Vec<ToolDef> = ["Read", "Edit", "Write", "Bash", "Grep", "Glob", "Task"]
        .iter()
        .map(|n| ToolDef {
            name: (*n).to_owned(),
            description: format!(
                "{} {}",
                tool_description(n),
                text::system_prompt(&format!("tool {n}"), 0, 600)
            ),
            parameters: match *n {
                "Read" => json!({"type":"object","properties":{"file_path":{"type":"string"},"offset":{"type":"integer"},"limit":{"type":"integer"}},"required":["file_path"]}),
                "Edit" => json!({"type":"object","properties":{"file_path":{"type":"string"},"old_string":{"type":"string"},"new_string":{"type":"string"},"replace_all":{"type":"boolean","default":false}},"required":["file_path","old_string","new_string"]}),
                "Write" => json!({"type":"object","properties":{"file_path":{"type":"string"},"content":{"type":"string"}},"required":["file_path","content"]}),
                "Bash" => json!({"type":"object","properties":{"command":{"type":"string"},"description":{"type":"string"},"timeout":{"type":"number"}},"required":["command"]}),
                "Grep" => json!({"type":"object","properties":{"pattern":{"type":"string"},"path":{"type":"string"},"glob":{"type":"string"}},"required":["pattern"]}),
                "Glob" => json!({"type":"object","properties":{"pattern":{"type":"string"},"path":{"type":"string"}},"required":["pattern"]}),
                _ => json!({"type":"object","properties":{"description":{"type":"string"},"prompt":{"type":"string"},"subagent_type":{"type":"string"}},"required":["description","prompt"]}),
            },
        })
        .collect();
    v.shrink_to_fit();
    v
}

fn sub_agent_tools() -> Vec<ToolDef> {
    ["research_agent", "writer_agent"]
        .iter()
        .map(|n| ToolDef {
            name: (*n).to_owned(),
            description: tool_description(n),
            parameters: json!({"type":"object","properties":{"task":{"type":"string"}},"required":["task"]}),
        })
        .collect()
}

/// Generate one session.
#[must_use]
pub fn generate(kind: Workload, seed: u64, p: &Params) -> Session {
    let mut rng = Rng::new(seed);
    let conversation_id = rng.uuid();
    let user_id = format!("user_{}", rng.alnum(8));
    let mut g = Gen {
        rng,
        p,
        now: p.start_ns,
        trace_id: Vec::new(),
    };
    let turns = match kind {
        Workload::Single => vec![single(&mut g)],
        Workload::MultiTurn => {
            let n = p
                .turns
                .unwrap_or_else(|| u32::try_from(g.rng.range(2, 8)).unwrap_or(3));
            chat(&mut g, n)
        }
        Workload::LongChat => {
            let n = p
                .turns
                .unwrap_or_else(|| u32::try_from(g.rng.range(20, 30)).unwrap_or(24));
            chat(&mut g, n)
        }
        Workload::ToolLoop => vec![tool_loop(&mut g, false)],
        Workload::SubAgents => vec![sub_agents(&mut g)],
        Workload::MultiAgent => vec![multi_agent(&mut g)],
        Workload::Coding => coding(&mut g),
        Workload::LargeBody => vec![tool_loop(&mut g, true)],
        Workload::Errors => vec![errors(&mut g)],
        Workload::Streaming => streaming(&mut g),
    };
    let end = turns
        .iter()
        .map(|t| t.root.end_ns)
        .max()
        .unwrap_or(p.start_ns);
    Session {
        workload: kind.name(),
        app: p.app.clone(),
        conversation_id,
        user_id,
        cwd: "/work/app".to_owned(),
        start_ns: p.start_ns,
        end_ns: end,
        turns,
    }
}

fn new_turn(g: &mut Gen<'_>) {
    g.trace_id = g.rng.trace_id();
}

fn finish_root(g: &Gen<'_>, mut root: AgentRun, ops: Vec<Op>) -> AgentRun {
    root.ops = ops;
    root.end_ns = g.now;
    root
}

fn turn(g: &mut Gen<'_>, user: Msg, root: AgentRun) -> Turn {
    Turn {
        prompt_id: g.rng.uuid(),
        user_message: user,
        root,
    }
}

fn plain_root(g: &mut Gen<'_>) -> AgentRun {
    let mut r = g.agent_run(&[], &g.p.app.clone());
    r.is_agent = false;
    r
}

fn single(g: &mut Gen<'_>) -> Turn {
    new_turn(g);
    let sys_len = g.scaled(200, 4000);
    let variant = g.rng.below(3);
    let mut th = g.thread(
        Some(text::system_prompt(&g.p.app, variant, sys_len)),
        Vec::new(),
        None,
    );
    let root = plain_root(g);
    let prompt = text::user_prompt(&mut g.rng);
    let user = g.user(&mut th, prompt);
    let out = Message::text(Role::Assistant, g.answer_text());
    let call = g.call(&mut th, &root.ids.span_id, out, Finish::Stop);
    let root = finish_root(g, root, vec![Op::Llm(call)]);
    turn(g, user, root)
}

fn chat(g: &mut Gen<'_>, turns: u32) -> Vec<Turn> {
    let sys_len = g.scaled(200, 3000);
    let variant = g.rng.below(3);
    let mut th = g.thread(
        Some(text::system_prompt(&g.p.app, variant, sys_len)),
        Vec::new(),
        None,
    );
    let mut out = Vec::new();
    for i in 0..turns {
        new_turn(g);
        let root = plain_root(g);
        let prompt = if i == 0 {
            text::user_prompt(&mut g.rng)
        } else {
            text::follow_up(&mut g.rng)
        };
        let user = g.user(&mut th, prompt);
        let len = g.scaled(80, 1500);
        let ans = Message::text(Role::Assistant, text::answer(&mut g.rng, len));
        let call = g.call(&mut th, &root.ids.span_id, ans, Finish::Stop);
        let root = finish_root(g, root, vec![Op::Llm(call)]);
        out.push(turn(g, user, root));
        // The user reads and types.
        g.advance_ms(4_000, 90_000);
    }
    out
}

fn tool_loop(g: &mut Gen<'_>, large: bool) -> Turn {
    new_turn(g);
    let agent_name = "support_agent";
    let sys_len = g.scaled(300, 3000);
    let variant = g.rng.below(3);
    let mut th = g.thread(
        Some(text::system_prompt(&g.p.app, variant, sys_len)),
        general_tools(),
        Some(agent_name),
    );
    let root = g.agent_run(&[], agent_name);
    let prompt = text::user_prompt(&mut g.rng);
    let user = if large {
        // An image inline and a document by URI.
        let png_len = usize::try_from(g.rng.range(20_000, 60_000)).unwrap_or(30_000);
        let mut data = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        data.extend(g.rng.bytes(png_len));
        let m = Arc::new(Message {
            role: Role::User,
            parts: vec![
                Part::Text(prompt),
                Part::Blob {
                    modality: "image".into(),
                    mime_type: "image/png".into(),
                    data,
                },
                Part::Uri {
                    modality: "document".into(),
                    mime_type: "application/pdf".into(),
                    uri: format!("https://files.example.com/{}/manual.pdf", g.rng.hex(8)),
                },
            ],
        });
        th.history.push(Arc::clone(&m));
        m
    } else {
        g.user(&mut th, prompt)
    };
    let mut ops = Vec::new();
    let rounds = if large {
        1
    } else {
        1 + u64::from(g.rng.percent(30))
    };
    for _ in 0..rounds {
        let n = if g.rng.percent(25) { 2 } else { 1 };
        let calls: Vec<(String, J)> = (0..n)
            .map(|_| {
                if large {
                    (
                        "search_docs".to_owned(),
                        json!({"query": "full manual", "top_k": 1}),
                    )
                } else {
                    g.general_tool_call()
                }
            })
            .collect();
        let (call, issued) = g.tool_round(&mut th, &root.ids.span_id, &calls);
        ops.push(Op::Llm(call));
        for (id, name, args) in issued {
            let result = if large {
                let len = usize::try_from(g.rng.range(70_000, 160_000)).unwrap_or(80_000);
                J::String(text::prose(&mut g.rng, len))
            } else {
                g.general_tool_result(&name, &args)
            };
            let t = g.exec_tool(&mut th, &root.ids.span_id, &id, &name, args, result, None);
            ops.push(Op::Tool(t));
        }
    }
    let ans = Message::text(Role::Assistant, g.answer_text());
    let call = g.call(&mut th, &root.ids.span_id, ans, Finish::Stop);
    ops.push(Op::Llm(call));
    let root = finish_root(g, root, ops);
    turn(g, user, root)
}

/// A small agent loop under `parent` (used for sub-agents).
fn inner_agent(g: &mut Gen<'_>, parent: &[u8], name: &str, task: &str) -> AgentRun {
    let saved_model = g.p.model.clone();
    let mut th = g.thread(
        Some(text::system_prompt(
            name,
            0,
            1200 * usize::try_from(g.p.text_scale).unwrap_or(100) / 100,
        )),
        general_tools(),
        Some(name),
    );
    th.model = saved_model;
    let mut run = g.agent_run(parent, name);
    run.start_ns = g.now;
    g.user(&mut th, task.to_owned());
    let mut ops = Vec::new();
    let call = g.general_tool_call();
    let (c, issued) = g.tool_round(&mut th, &run.ids.span_id, &[call]);
    ops.push(Op::Llm(c));
    for (id, tname, args) in issued {
        let result = g.general_tool_result(&tname, &args);
        let t = g.exec_tool(&mut th, &run.ids.span_id, &id, &tname, args, result, None);
        ops.push(Op::Tool(t));
    }
    let ans = Message::text(Role::Assistant, g.answer_text());
    let c = g.call(&mut th, &run.ids.span_id, ans, Finish::Stop);
    ops.push(Op::Llm(c));
    finish_root(g, run, ops)
}

fn sub_agents(g: &mut Gen<'_>) -> Turn {
    new_turn(g);
    let sys_len = g.scaled(300, 2000);
    let mut th = g.thread(
        Some(text::system_prompt("orchestrator", 0, sys_len)),
        sub_agent_tools(),
        Some("orchestrator"),
    );
    let root = g.agent_run(&[], "orchestrator");
    let prompt = text::user_prompt(&mut g.rng);
    let user = g.user(&mut th, prompt);
    let mut ops = Vec::new();
    let delegates: &[&str] = if g.rng.percent(50) {
        &["research_agent", "writer_agent"]
    } else {
        &["research_agent"]
    };
    for tool in delegates {
        let task = text::sentence(&mut g.rng);
        let (c, issued) = g.tool_round(
            &mut th,
            &root.ids.span_id,
            &[((*tool).to_owned(), json!({ "task": task }))],
        );
        ops.push(Op::Llm(c));
        for (id, name, args) in issued {
            // The tool span exists before the sub-agent starts; give it its ids first.
            let tool_ids = g.ids(&root.ids.span_id);
            let tool_start = g.now;
            g.advance_ms(1, 5);
            let sub_name = name.trim_end_matches("_agent").to_owned() + "er";
            let sub = inner_agent(g, &tool_ids.span_id, &sub_name, &task);
            let summary = sub
                .llm_calls()
                .last()
                .and_then(|c| c.output.as_ref().map(|m| m.joined_text()))
                .unwrap_or_default();
            let mut t = g.exec_tool(
                &mut th,
                &root.ids.span_id,
                &id,
                &name,
                args,
                J::String(summary),
                None,
            );
            t.ids = tool_ids;
            t.start_ns = tool_start;
            t.subagent = Some(Box::new(sub));
            ops.push(Op::Tool(t));
        }
    }
    let ans = Message::text(Role::Assistant, g.answer_text());
    let c = g.call(&mut th, &root.ids.span_id, ans, Finish::Stop);
    ops.push(Op::Llm(c));
    let root = finish_root(g, root, ops);
    turn(g, user, root)
}

fn multi_agent(g: &mut Gen<'_>) -> Turn {
    new_turn(g);
    let root = g.agent_run(&[], "triage_workflow");
    let prompt = text::user_prompt(&mut g.rng);
    let user = Arc::new(Message::text(Role::User, prompt.clone()));
    let mut ops = Vec::new();
    // Input guardrail.
    let gr_start = g.now;
    g.advance_ms(40, 400);
    let gr_ids = g.ids(&root.ids.span_id);
    ops.push(Op::Guardrail(Guardrail {
        ids: gr_ids,
        start_ns: gr_start,
        end_ns: g.now,
        name: "relevance_check".into(),
        triggered: false,
    }));
    // First agent: triage, decides to hand off.
    let mut th = g.thread(
        Some(text::system_prompt("triage", 0, 800)),
        Vec::new(),
        Some("triage"),
    );
    let mut a = g.agent_run(&root.ids.span_id, "triage");
    g.user(&mut th, prompt.clone());
    let out = Message {
        role: Role::Assistant,
        parts: vec![Part::ToolCall {
            id: g.tool_call_id(),
            name: "transfer_to_researcher".into(),
            arguments: json!({}),
        }],
    };
    let c = g.call(&mut th, &a.ids.span_id, out, Finish::ToolCalls);
    a.ops.push(Op::Llm(c));
    let h_ids = g.ids(&a.ids.span_id);
    a.ops.push(Op::Handoff(Handoff {
        ids: h_ids,
        at_ns: g.now,
        from: "triage".into(),
        to: "researcher".into(),
    }));
    a.end_ns = g.now;
    ops.push(Op::Agent(a));
    // Second agent: does the work with a tool.
    let b = inner_agent(g, &root.ids.span_id, "researcher", &prompt);
    ops.push(Op::Agent(b));
    let root = finish_root(g, root, ops);
    turn(g, user, root)
}

fn coding(g: &mut Gen<'_>) -> Vec<Turn> {
    let sys_len = g.scaled(8_000, 24_000);
    let mut th = g.thread(
        Some(text::system_prompt(&g.p.app, 0, sys_len)),
        coding_tools(),
        Some("main"),
    );
    let turns =
        g.p.turns
            .unwrap_or_else(|| u32::try_from(g.rng.range(2, 5)).unwrap_or(3));
    let mut out = Vec::new();
    let mut subagent_done = false;
    for ti in 0..turns {
        new_turn(g);
        let mut root = g.agent_run(&[], "main");
        root.agent_key = None;
        let prompt = if ti == 0 {
            text::user_prompt(&mut g.rng)
        } else {
            text::follow_up(&mut g.rng)
        };
        let user = g.user(&mut th, prompt);
        let mut ops = Vec::new();
        let iterations = g.rng.range(2, 8);
        for it in 0..iterations {
            let want_sub = !subagent_done && (g.p.coding_subagent || g.rng.percent(15)) && it == 0;
            if want_sub {
                subagent_done = true;
                let task_prompt =
                    format!("Find where the {} is handled", text::sentence(&mut g.rng));
                let args = json!({"description": "Explore the code", "prompt": task_prompt, "subagent_type": "Explore"});
                let (c, issued) =
                    g.tool_round(&mut th, &root.ids.span_id, &[("Task".to_owned(), args)]);
                ops.push(Op::Llm(c));
                for (id, name, args) in issued {
                    let tool_ids = g.ids(&root.ids.span_id);
                    let tool_start = g.now;
                    let sub = coding_subagent(g, &tool_ids.span_id, &task_prompt);
                    let summary = sub
                        .llm_calls()
                        .last()
                        .and_then(|c| c.output.as_ref().map(|m| m.joined_text()))
                        .unwrap_or_default();
                    let mut t = g.exec_tool(
                        &mut th,
                        &root.ids.span_id,
                        &id,
                        &name,
                        args,
                        J::String(summary),
                        None,
                    );
                    t.ids = tool_ids;
                    t.start_ns = tool_start;
                    t.subagent = Some(Box::new(sub));
                    ops.push(Op::Tool(t));
                }
                continue;
            }
            let n = if g.rng.percent(20) { 2 } else { 1 };
            let calls: Vec<(String, J)> = (0..n).map(|_| g.coding_tool_call()).collect();
            let (c, issued) = g.tool_round(&mut th, &root.ids.span_id, &calls);
            ops.push(Op::Llm(c));
            for (id, name, args) in issued {
                let result = g.coding_tool_result(&name, &args);
                let t = g.exec_tool(&mut th, &root.ids.span_id, &id, &name, args, result, None);
                ops.push(Op::Tool(t));
            }
        }
        let len = g.scaled(200, 1800);
        let ans = Message::text(Role::Assistant, text::answer(&mut g.rng, len));
        let c = g.call(&mut th, &root.ids.span_id, ans, Finish::Stop);
        ops.push(Op::Llm(c));
        let root = finish_root(g, root, ops);
        out.push(turn(g, user, root));
        g.advance_ms(10_000, 240_000);
    }
    out
}

fn coding_subagent(g: &mut Gen<'_>, parent: &[u8], task: &str) -> AgentRun {
    let key = format!("a{}", g.rng.hex(8));
    let mut th = g.thread(
        Some(text::system_prompt(
            "Explore",
            0,
            3000 * usize::try_from(g.p.text_scale).unwrap_or(100) / 100,
        )),
        coding_tools()
            .into_iter()
            .filter(|t| t.name != "Task")
            .collect(),
        Some("Explore"),
    );
    let mut run = g.agent_run(parent, "Explore");
    run.agent_key = Some(key);
    run.parent_agent_key = None;
    run.agent_type = Some("Explore".into());
    g.user(&mut th, task.to_owned());
    let mut ops = Vec::new();
    for _ in 0..g.rng.range(2, 4) {
        let call = if g.rng.percent(50) {
            (
                "Grep".to_owned(),
                json!({"pattern": "fn handle", "path": "src"}),
            )
        } else {
            (
                "Read".to_owned(),
                json!({"file_path": text::file_path(&mut g.rng)}),
            )
        };
        let (c, issued) = g.tool_round(&mut th, &run.ids.span_id, &[call]);
        ops.push(Op::Llm(c));
        for (id, name, args) in issued {
            let result = g.coding_tool_result(&name, &args);
            let t = g.exec_tool(&mut th, &run.ids.span_id, &id, &name, args, result, None);
            ops.push(Op::Tool(t));
        }
    }
    let ans = Message::text(Role::Assistant, text::answer(&mut g.rng, 600));
    let c = g.call(&mut th, &run.ids.span_id, ans, Finish::Stop);
    ops.push(Op::Llm(c));
    finish_root(g, run, ops)
}

fn errors(g: &mut Gen<'_>) -> Turn {
    new_turn(g);
    let agent_name = "support_agent";
    let mut th = g.thread(
        Some(text::system_prompt(&g.p.app, 1, 1500)),
        general_tools(),
        Some(agent_name),
    );
    let root = g.agent_run(&[], agent_name);
    let prompt = text::user_prompt(&mut g.rng);
    let user = g.user(&mut th, prompt);
    let mut ops = Vec::new();
    // Rate limited, then retried.
    let err = match g.p.provider {
        Provider::Anthropic | Provider::Bedrock => ErrorInfo {
            kind: "rate_limit_error".into(),
            message: "This request would exceed the rate limit for your organization. Please try again later.".into(),
            http_status: Some(429),
        },
        _ => ErrorInfo {
            kind: "RateLimitError".into(),
            message: "Rate limit reached for requests. Please try again in 2s.".into(),
            http_status: Some(429),
        },
    };
    let failed = g.failed_call(&th, &root.ids.span_id, err);
    ops.push(Op::Llm(failed));
    g.advance_ms(1_000, 2_500);
    let (mut c, issued) = g.tool_round(
        &mut th,
        &root.ids.span_id,
        &[("lookup_order".to_owned(), json!({"order_id": "A0000"}))],
    );
    c.attempt = 2;
    ops.push(Op::Llm(c));
    for (id, name, args) in issued {
        let error = ErrorInfo {
            kind: "ToolError".into(),
            message: "order A0000 not found".into(),
            http_status: Some(404),
        };
        let t = g.exec_tool(
            &mut th,
            &root.ids.span_id,
            &id,
            &name,
            args,
            J::Null,
            Some(error),
        );
        ops.push(Op::Tool(t));
    }
    let ans = Message::text(
        Role::Assistant,
        "I could not find order A0000. Please check the number.",
    );
    let c = g.call(&mut th, &root.ids.span_id, ans, Finish::Stop);
    ops.push(Op::Llm(c));
    let root = finish_root(g, root, ops);
    turn(g, user, root)
}

fn streaming(g: &mut Gen<'_>) -> Vec<Turn> {
    let mut th = g.thread(
        Some(text::system_prompt(&g.p.app, 2, 900)),
        Vec::new(),
        None,
    );
    let mut out = Vec::new();
    // A full stream.
    new_turn(g);
    let root = plain_root(g);
    let prompt = text::user_prompt(&mut g.rng);
    let user = g.user(&mut th, prompt);
    let ans = Message::text(Role::Assistant, g.answer_text());
    let mut c = g.call(&mut th, &root.ids.span_id, ans, Finish::Stop);
    c.stream = true;
    let root = finish_root(g, root, vec![Op::Llm(c)]);
    out.push(turn(g, user, root));
    g.advance_ms(3_000, 20_000);
    // A stream the user cancelled: partial text, no usage.
    new_turn(g);
    let root = plain_root(g);
    let prompt = text::follow_up(&mut g.rng);
    let user = g.user(&mut th, prompt);
    let partial = Message::text(Role::Assistant, text::sentence(&mut g.rng));
    let mut c = g.call(&mut th, &root.ids.span_id, partial, Finish::Interrupted);
    c.stream = true;
    c.usage = None;
    c.cost_usd = 0.0;
    let root = finish_root(g, root, vec![Op::Llm(c)]);
    out.push(turn(g, user, root));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::BASE_NS;

    fn params() -> Params {
        Params::new(
            Provider::Anthropic,
            "claude-sonnet-4-5",
            "test-app",
            BASE_NS,
        )
    }

    #[test]
    fn every_workload_generates() {
        for w in Workload::ALL {
            let s = generate(w, 11, &params());
            assert!(!s.turns.is_empty(), "{}", w.name());
            assert!(!s.llm_calls().is_empty(), "{}", w.name());
            assert!(s.end_ns >= s.start_ns);
        }
    }

    #[test]
    fn deterministic() {
        let a = generate(Workload::Coding, 5, &params());
        let b = generate(Workload::Coding, 5, &params());
        assert_eq!(a.conversation_id, b.conversation_id);
        assert_eq!(a.usage(), b.usage());
        assert_eq!(a.llm_calls().len(), b.llm_calls().len());
    }

    #[test]
    fn history_grows_in_chats() {
        let mut p = params();
        p.turns = Some(5);
        let s = generate(Workload::MultiTurn, 3, &p);
        let calls = s.llm_calls();
        assert_eq!(calls.len(), 5);
        for w in calls.windows(2) {
            assert_eq!(w[1].input.len(), w[0].input.len() + 2);
        }
    }

    #[test]
    fn cache_tokens_are_subsets_of_input() {
        let s = generate(Workload::Coding, 9, &params());
        let mut saw_read = false;
        for c in s.llm_calls() {
            let u = c.usage.expect("usage");
            assert!(u.cache_read + u.cache_write <= u.input);
            saw_read |= u.cache_read > 0;
        }
        assert!(saw_read);
    }

    #[test]
    fn large_body_is_over_64k() {
        let s = generate(Workload::LargeBody, 2, &params());
        let big = s
            .tools()
            .iter()
            .any(|t| t.result.as_str().is_some_and(|r| r.len() > 64 * 1024));
        assert!(big);
    }

    #[test]
    fn errors_have_failed_call_and_tool() {
        let s = generate(Workload::Errors, 2, &params());
        assert!(s.llm_calls().iter().any(|c| c.error.is_some()));
        assert!(s.tools().iter().any(|t| t.error.is_some()));
    }

    #[test]
    fn sub_agents_nest_under_tool_spans() {
        let s = generate(Workload::SubAgents, 4, &params());
        let t = s
            .tools()
            .into_iter()
            .find(|t| t.subagent.is_some())
            .expect("sub-agent tool");
        let sub = t.subagent.as_ref().expect("sub");
        assert_eq!(sub.ids.parent, t.ids.span_id);
    }
}
