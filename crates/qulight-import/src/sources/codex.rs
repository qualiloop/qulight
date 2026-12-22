//! Codex CLI rollout files: `~/.codex/sessions/YYYY/MM/DD/rollout-<time>-<id>.jsonl`.
//!
//! Best effort: the format is defined only by the Codex source (`RolloutLine`), not by
//! documentation. Each line is `{timestamp, type, payload}` with `type` one of
//! `session_meta`, `turn_context`, `response_item`, `event_msg`, `compacted`, ... A model
//! request ends at each `event_msg` `token_count`, whose `info.last_token_usage` holds its
//! tokens (`input_tokens` includes `cached_input_tokens`, `OpenAI`'s rule). Turns end at
//! `task_complete` or `turn_aborted`. Old files without `payload` wrappers are read where
//! their shape is clear.

use serde_json::{Value, json};

use crate::build::{
    self, Batch, Ctx, Ids, Place, SpanBuilder, Tokens, ToolCall, message, reasoning_part, text,
    text_part, tool_call_part, tool_response_part, tool_unit, uint, unit,
};
use crate::sources::{Lines, file_stem};

const SOURCE: &str = "codex";
const SERVICE: &str = "codex";

/// User-role messages Codex adds itself (environment and instructions), not prompts.
fn is_context(text: &str) -> bool {
    let t = text.trim_start();
    t.starts_with("<environment_context>")
        || t.starts_with("<user_instructions>")
        || t.starts_with("<user_shell_command>")
        || t.starts_with("# AGENTS.md")
        || t.contains("<INSTRUCTIONS>")
}

#[derive(Debug)]
struct Chat {
    start: u64,
    end: u64,
    parts: Vec<Value>,
    usage: Tokens,
    input: Vec<Value>,
}

#[derive(Debug)]
struct Turn {
    key: String,
    start: u64,
    end: u64,
    prompt: Option<String>,
    model: Option<String>,
    chats: Vec<Chat>,
    tools: Vec<ToolCall>,
    response: Option<String>,
    error: Option<String>,
    closed: bool,
}

impl Turn {
    fn new(key: String, start: u64, model: Option<String>) -> Self {
        Self {
            key,
            start,
            end: start,
            prompt: None,
            model,
            chats: Vec::new(),
            tools: Vec::new(),
            response: None,
            error: None,
            closed: false,
        }
    }
}

#[derive(Default)]
struct Reader {
    session: Option<String>,
    version: Option<String>,
    provider: Option<String>,
    parent: Option<String>,
    role: Option<String>,
    model: Option<String>,
    turns: Vec<Turn>,
    /// Output of the model request in progress.
    parts: Vec<Value>,
    chat_start: Option<u64>,
    /// Messages since the last request: the prompt and tool output.
    pending: Vec<Value>,
    last_time: u64,
    last_total: Option<Tokens>,
}

fn tokens(v: Option<&Value>) -> Option<Tokens> {
    let v = v?;
    let get = |k: &str| uint(v.get(k));
    let t = Tokens {
        input: get("input_tokens"),
        output: get("output_tokens"),
        cache_read: get("cached_input_tokens"),
        cache_write: get("cache_write_input_tokens"),
        reasoning: get("reasoning_output_tokens"),
    };
    (!t.is_empty()).then_some(t)
}

fn minus(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    a.map(|a| a.saturating_sub(b.unwrap_or(0)))
}

/// Tool arguments are a JSON string; keep them structured when they parse.
fn structured(v: Option<&Value>) -> Value {
    match v {
        Some(Value::String(s)) => {
            serde_json::from_str(s).unwrap_or_else(|_| Value::String(s.clone()))
        }
        Some(v) => v.clone(),
        None => Value::Null,
    }
}

impl Reader {
    fn open_turn(&mut self, time: u64, key: Option<String>) -> &mut Turn {
        let open = self.turns.last().is_some_and(|t| !t.closed);
        if !open {
            let key = key.unwrap_or_else(|| format!("turn{}", self.turns.len() + 1));
            self.turns.push(Turn::new(key, time, self.model.clone()));
        }
        let n = self.turns.len() - 1;
        &mut self.turns[n]
    }

    /// A user prompt: the first one of a fresh turn joins it (Codex writes the prompt both
    /// as a response item and as an event), any other starts a new turn.
    fn prompt(&mut self, time: u64, prompt: &str) {
        let fresh = self
            .turns
            .last()
            .is_some_and(|t| !t.closed && t.chats.is_empty() && self.parts.is_empty());
        if fresh {
            let turn = self.open_turn(time, None);
            if turn.prompt.as_deref() == Some(prompt) {
                return;
            }
            if turn.prompt.is_none() {
                turn.prompt = Some(prompt.to_owned());
                self.pending = vec![message("user", vec![text_part(prompt)])];
                return;
            }
        }
        self.close_turn(time, None);
        let turn = self.open_turn(time, None);
        turn.prompt = Some(prompt.to_owned());
        self.pending = vec![message("user", vec![text_part(prompt)])];
    }

    /// Starts collecting a model response, opening a turn when none is open.
    fn output(&mut self, time: u64, part: Value) {
        let last = self.last_time;
        self.open_turn(last, None);
        if self.chat_start.is_none() {
            self.chat_start = Some(last.min(time));
        }
        self.parts.push(part);
    }

    fn end_chat(&mut self, time: u64, usage: Tokens) {
        if self.parts.is_empty() && usage.is_empty() {
            return;
        }
        let start = self.chat_start.take().unwrap_or(self.last_time);
        let chat = Chat {
            start,
            end: time,
            parts: std::mem::take(&mut self.parts),
            usage,
            input: std::mem::take(&mut self.pending),
        };
        let model = self.model.clone();
        let turn = self.open_turn(start, None);
        if turn.model.is_none() {
            turn.model = model;
        }
        turn.chats.push(chat);
    }

    fn close_turn(&mut self, time: u64, error: Option<String>) {
        if self.turns.last().is_none_or(|t| t.closed) {
            return;
        }
        self.end_chat(time, Tokens::default());
        if let Some(turn) = self.turns.last_mut() {
            turn.closed = true;
            turn.end = turn.end.max(time);
            if error.is_some() {
                turn.error = error;
            }
        }
    }

    fn response_item(&mut self, time: u64, p: &Value) -> bool {
        let kind = p.get("type").and_then(Value::as_str).unwrap_or_default();
        match kind {
            "message" => {
                let texts: Vec<String> =
                    p.get("content")
                        .and_then(Value::as_array)
                        .map_or_default(|items| {
                            items.iter().filter_map(|c| text(c.get("text"))).collect()
                        });
                let joined = texts.join("\n");
                match p.get("role").and_then(Value::as_str) {
                    Some("user") if !is_context(&joined) && !joined.trim().is_empty() => {
                        self.prompt(time, &joined);
                    }
                    Some("assistant") if !joined.is_empty() => {
                        self.output(time, text_part(&joined));
                        if let Some(turn) = self.turns.last_mut() {
                            turn.response = Some(joined);
                        }
                    }
                    _ => {}
                }
            }
            "reasoning" => {
                let summary: Vec<String> = p
                    .get("summary")
                    .and_then(Value::as_array)
                    .map_or_default(|s| s.iter().filter_map(|x| text(x.get("text"))).collect());
                if !summary.is_empty() {
                    self.output(time, reasoning_part(&summary.join("\n")));
                }
            }
            "function_call" | "custom_tool_call" | "local_shell_call" => {
                let id = text(p.get("call_id"))
                    .or_else(|| text(p.get("id")))
                    .unwrap_or_else(|| format!("call-{time}"));
                let name = text(p.get("name")).unwrap_or_else(|| {
                    if kind == "local_shell_call" {
                        "local_shell"
                    } else {
                        "unknown"
                    }
                    .to_owned()
                });
                let input = match kind {
                    "custom_tool_call" => structured(p.get("input")),
                    "local_shell_call" => p.get("action").cloned().unwrap_or(Value::Null),
                    _ => structured(p.get("arguments")),
                };
                self.output(time, tool_call_part(Some(&id), &name, &input));
                let turn = self.open_turn(time, None);
                turn.tools.push(ToolCall::new(id, name, input, time));
            }
            "function_call_output" | "custom_tool_call_output" => {
                let id = text(p.get("call_id")).unwrap_or_default();
                let output = structured(p.get("output"));
                let exit = output
                    .get("metadata")
                    .and_then(|m| uint(m.get("exit_code")))
                    .filter(|c| *c != 0);
                if let Some(turn) = self.turns.last_mut()
                    && let Some(tool) = turn.tools.iter_mut().find(|t| t.id == id)
                {
                    tool.end = Some(time);
                    tool.result = output.clone();
                    tool.error = exit.map(|c| format!("exit code {c}"));
                }
                self.pending.push(message(
                    "tool",
                    vec![tool_response_part(Some(&id), &output)],
                ));
            }
            "" => return false,
            _ => {}
        }
        true
    }

    fn event_msg(&mut self, time: u64, p: &Value) {
        match p.get("type").and_then(Value::as_str).unwrap_or_default() {
            "token_count" => {
                let Some(info) = p.get("info").filter(|i| !i.is_null()) else {
                    return;
                };
                let total = tokens(info.get("total_token_usage"));
                // Codex repeats a `token_count` event when only the rate limits changed:
                // the running total is the same, so it is not another request.
                if total.is_some() && total == self.last_total {
                    return;
                }
                let last = tokens(info.get("last_token_usage")).or_else(|| {
                    let (t, prev) = (total?, self.last_total.unwrap_or_default());
                    Some(Tokens {
                        input: minus(t.input, prev.input),
                        output: minus(t.output, prev.output),
                        cache_read: minus(t.cache_read, prev.cache_read),
                        cache_write: minus(t.cache_write, prev.cache_write),
                        reasoning: minus(t.reasoning, prev.reasoning),
                    })
                });
                if total.is_some() {
                    self.last_total = total;
                }
                self.end_chat(time, last.unwrap_or_default());
            }
            "user_message" => {
                if let Some(m) = text(p.get("message")).filter(|m| !is_context(m)) {
                    self.prompt(time, &m);
                }
            }
            "task_started" => {
                if self.turns.last().is_none_or(|t| t.closed) {
                    self.open_turn(time, text(p.get("turn_id")));
                }
            }
            "task_complete" => {
                if let Some(m) = text(p.get("last_agent_message"))
                    && let Some(turn) = self.turns.last_mut()
                {
                    turn.response = Some(m);
                }
                self.close_turn(time, None);
            }
            "turn_aborted" => {
                let reason = text(p.get("reason")).unwrap_or_else(|| "interrupted".into());
                self.close_turn(time, Some(format!("turn aborted: {reason}")));
            }
            _ => {}
        }
    }

    fn line(&mut self, line: &Value) -> bool {
        let time = line
            .get("timestamp")
            .and_then(crate::time::from_json)
            .unwrap_or(self.last_time);
        let kind = line.get("type").and_then(Value::as_str).unwrap_or_default();
        let known = match (kind, line.get("payload")) {
            ("session_meta", Some(p)) => {
                let p = p.get("meta").unwrap_or(p);
                self.session = text(p.get("id")).or_else(|| text(p.get("session_id")));
                self.version = text(p.get("cli_version"));
                self.provider = text(p.get("model_provider"));
                self.parent =
                    text(p.get("parent_thread_id")).or_else(|| text(p.get("forked_from_id")));
                self.role = text(p.get("agent_role")).or_else(|| text(p.get("agent_nickname")));
                if let Some(m) = text(p.get("model")) {
                    self.model = Some(m);
                }
                true
            }
            ("turn_context", Some(p)) => {
                if let Some(m) = text(p.get("model")) {
                    self.model = Some(m.clone());
                    if let Some(turn) = self.turns.last_mut().filter(|t| !t.closed) {
                        turn.model.get_or_insert(m);
                    }
                }
                true
            }
            ("response_item", Some(p)) => self.response_item(time, p),
            ("event_msg", Some(p)) => {
                self.event_msg(time, p);
                true
            }
            ("compacted" | "dynamic_tools_updated" | "inter_agent_communication", Some(_)) => true,
            // Old files: bare response items and a bare first metadata line.
            (_, None) if line.get("record_type").is_some() => true,
            ("", None) if line.get("id").is_some() => {
                self.session = text(line.get("id"));
                true
            }
            (_, None) => self.response_item(time, line),
            _ => false,
        };
        self.last_time = time;
        if let Some(turn) = self.turns.last_mut().filter(|t| !t.closed) {
            turn.end = turn.end.max(time);
        }
        known
    }
}

/// Imports one rollout file.
#[allow(clippy::too_many_lines, reason = "one span kind after another")]
pub(crate) fn import(path: &std::path::Path, lines: Lines, ctx: &Ctx) -> Batch {
    let mut batch = Batch {
        resource: build::resource(SERVICE, SOURCE, true),
        ..Batch::default()
    };
    let mut r = Reader::default();
    for line in lines {
        match line {
            Some(line) if r.line(&line) => {}
            _ => batch.unknown += 1,
        }
    }
    let session = r.session.clone().unwrap_or_else(|| {
        // rollout-YYYY-MM-DDTHH-MM-SS-<uuid>: the uuid is the last 36 characters.
        let stem = file_stem(path);
        stem.get(stem.len().saturating_sub(36)..)
            .unwrap_or(stem)
            .to_owned()
    });
    batch.resource.str("service.version", r.version.as_deref());
    let ids = Ids::new(SOURCE, &session);
    if ctx.settled {
        // A response with no token count after it: the agent stopped mid-request.
        let t = r.last_time;
        r.end_chat(t, Tokens::default());
    }
    let has_open_chat = !r.parts.is_empty();
    let count = r.turns.len();

    for (n, turn) in r.turns.iter().enumerate() {
        let is_last = n + 1 == count;
        let finished = turn.closed || !is_last;
        let trace = ids.trace(&format!("turn:{}", turn.key));
        let root = Ids::span(&trace, "turn");
        let place = Place {
            trace: trace.clone(),
            parent: Some(root.clone()),
        };
        let model = turn.model.as_deref();
        for (k, chat) in turn.chats.iter().enumerate() {
            let key = format!("chat:{}:{k}", turn.key);
            let mut b = SpanBuilder::chat(model, ids.session())
                .ids(&trace, Ids::span(&trace, &key), Some(root.clone()))
                .time(chat.start, chat.end);
            let a = b.attrs();
            a.str(
                "gen_ai.provider.name",
                r.provider.as_deref().or(Some("openai")),
            )
            .str("gen_ai.response.model", model);
            chat.usage.write(a);
            if !chat.input.is_empty() {
                a.value(
                    "gen_ai.input.messages",
                    ctx.content(Value::Array(chat.input.clone())),
                );
            }
            a.value(
                "gen_ai.output.messages",
                ctx.content(json!([message("assistant", chat.parts.clone())])),
            );
            batch.units.push(unit(ids.key(&key), b.done()));
        }
        if is_last && has_open_chat && !turn.closed {
            batch.open += 1;
        }
        for tool in &turn.tools {
            if tool.end.is_none() && !(finished || ctx.settled) {
                batch.open += 1;
                continue;
            }
            batch
                .units
                .push(tool_unit(&ids, &place, tool, turn.end, ctx));
        }
        if !(finished || ctx.settled) {
            batch.open += 1;
            continue;
        }
        let mut b = SpanBuilder::agent(SERVICE, ids.session())
            .ids(&trace, root, None)
            .time(turn.start, turn.end)
            .error(turn.error.clone());
        let a = b.attrs();
        a.str("gen_ai.request.model", model)
            .str("qulight.turn.id", Some(&turn.key))
            .str("qulight.parent.conversation.id", r.parent.as_deref())
            .str("gen_ai.agent.id", r.role.as_ref().map(|_| session.as_str()))
            .str("qulight.agent.role", r.role.as_deref());
        if let Some(p) = &turn.prompt {
            a.value(
                "gen_ai.input.messages",
                ctx.content(json!([message("user", vec![text_part(p)])])),
            );
        }
        if let Some(resp) = &turn.response {
            a.value(
                "gen_ai.output.messages",
                ctx.content(json!([message("assistant", vec![text_part(resp)])])),
            );
        }
        if !finished {
            a.bool("qulight.turn.incomplete", true);
        }
        batch
            .units
            .push(unit(ids.key(&format!("turn:{}", turn.key)), b.done()));
    }
    batch
}
