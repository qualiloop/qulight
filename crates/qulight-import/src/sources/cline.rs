//! Cline and Roo Code task folders: `<VS Code global storage>/<extension>/tasks/<taskId>/`
//! with `ui_messages.json` (and `task_metadata.json` for the model).
//!
//! Best effort: the files are internal state of the extensions, not a documented format.
//! `ui_messages.json` is the array of chat messages the extension shows: `{ts, type: "ask"
//! | "say", say | ask, text, partial}`. Each `say: "api_req_started"` message starts one
//! model request; its `text` is JSON with `tokensIn` (excluding cache), `tokensOut`,
//! `cacheWrites`, `cacheReads`, `cost` and, when stopped, `cancelReason`.

use std::path::Path;

use serde_json::{Value, json};

use crate::build::{
    self, Batch, Ctx, Ids, Place, SpanBuilder, Tokens, ToolCall, float, message, reasoning_part,
    text, text_part, tool_call_part, tool_response_part, tool_unit, uint, unit,
};

/// Which extension wrote the folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Flavor {
    Cline,
    Roo,
}

impl Flavor {
    pub(crate) fn source(self) -> &'static str {
        match self {
            Self::Cline => "cline",
            Self::Roo => "roo-code",
        }
    }
}

#[derive(Debug)]
struct Chat {
    ts: u64,
    end: u64,
    info: Option<Value>,
    parts: Vec<Value>,
    input: Vec<Value>,
    error: Option<String>,
}

#[derive(Debug)]
struct Turn {
    ts: u64,
    end: u64,
    prompt: Option<String>,
    response: Option<String>,
    chats: Vec<Chat>,
    tools: Vec<ToolCall>,
    completed: bool,
}

fn json_text(v: Option<&Value>) -> Option<Value> {
    serde_json::from_str(v?.as_str()?).ok()
}

/// The model from `task_metadata.json` in use at `ts` (milliseconds).
fn model_at(metadata: Option<&Value>, ts_ms: u64) -> Option<String> {
    let usage = metadata?.get("model_usage")?.as_array()?;
    let mut best: Option<(u64, String)> = None;
    for entry in usage {
        let Some(model) = text(entry.get("model_id")) else {
            continue;
        };
        let at = uint(entry.get("ts")).unwrap_or(0);
        if at <= ts_ms && best.as_ref().is_none_or(|(b, _)| at >= *b) {
            best = Some((at, model));
        }
    }
    best.map(|(_, m)| m)
        .or_else(|| usage.last().and_then(|e| text(e.get("model_id"))))
}

fn usage(flavor: Flavor, info: &Value) -> Tokens {
    let get = |k: &str| uint(info.get(k));
    let (input, read, write) = (get("tokensIn"), get("cacheReads"), get("cacheWrites"));
    Tokens {
        // `service.name` `cline` is read with input excluding cache, as Cline reports it.
        // Roo Code has no rule in the normaliser, so its input is sent including cache, the
        // OpenTelemetry convention.
        input: match flavor {
            Flavor::Cline => input,
            Flavor::Roo => input.map(|i| i + read.unwrap_or(0) + write.unwrap_or(0)),
        },
        output: get("tokensOut"),
        cache_read: read,
        cache_write: write,
        reasoning: None,
    }
}

/// Whether an `api_req_started` record has its final numbers.
fn finished_info(info: Option<&Value>) -> bool {
    info.is_some_and(|i| {
        i.get("cost").is_some_and(|c| !c.is_null())
            || i.get("cancelReason").is_some_and(|c| !c.is_null())
            || i.get("tokensOut").is_some_and(|c| !c.is_null())
    })
}

/// Imports one task folder.
#[allow(
    clippy::too_many_lines,
    reason = "one pass over the messages, then the spans"
)]
pub(crate) fn import(dir: &Path, flavor: Flavor, ctx: &Ctx) -> Batch {
    let source = flavor.source();
    let mut batch = Batch {
        resource: build::resource(source, source, true),
        ..Batch::default()
    };
    let read = |name: &str| -> Option<Value> {
        let bytes = super::read_file(&dir.join(name)).ok()?;
        serde_json::from_slice(&bytes).ok()
    };
    let Some(Value::Array(messages)) = read("ui_messages.json") else {
        batch.unknown += 1;
        return batch;
    };
    let metadata = read("task_metadata.json");
    let task = dir
        .file_name()
        .map_or_default(|n| n.to_string_lossy().into_owned());
    let ids = Ids::new(source, &task);

    let mut turns: Vec<Turn> = Vec::new();
    let mut pending: Vec<Value> = Vec::new();
    for m in &messages {
        let Some(ts) = uint(m.get("ts")) else {
            batch.unknown += 1;
            continue;
        };
        if m.get("partial").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let t = crate::time::ms(ts);
        let kind = m.get("type").and_then(Value::as_str).unwrap_or_default();
        let name = m.get(kind).and_then(Value::as_str).unwrap_or_default();
        let body = text(m.get("text"));
        let new_turn = matches!((kind, name), ("say", "task" | "user_feedback"));
        if new_turn || turns.is_empty() {
            if let Some(prev) = turns.last_mut()
                && new_turn
            {
                prev.completed = true;
            }
            if new_turn || turns.is_empty() {
                turns.push(Turn {
                    ts: t,
                    end: t,
                    prompt: None,
                    response: None,
                    chats: Vec::new(),
                    tools: Vec::new(),
                    completed: false,
                });
            }
        }
        let Some(turn) = turns.last_mut() else {
            continue;
        };
        turn.end = turn.end.max(t);
        if let Some(chat) = turn.chats.last_mut() {
            chat.end = chat.end.max(t);
        }
        match (kind, name) {
            ("say", "task" | "user_feedback") => {
                turn.prompt.clone_from(&body);
                pending = body
                    .iter()
                    .map(|b| message("user", vec![text_part(b)]))
                    .collect();
            }
            ("say", "api_req_started") => {
                for tool in turn.tools.iter_mut().filter(|x| x.end.is_none()) {
                    tool.end = Some(t);
                }
                let info = json_text(m.get("text"));
                let error = info.as_ref().and_then(|i| {
                    text(i.get("cancelReason"))
                        .map(|r| format!("request cancelled: {r}"))
                        .or_else(|| text(i.get("streamingFailedMessage")))
                });
                turn.chats.push(Chat {
                    ts: t,
                    end: t,
                    info,
                    parts: Vec::new(),
                    input: std::mem::take(&mut pending),
                    error,
                });
            }
            ("say", "text") | ("say" | "ask", "completion_result") | ("ask", "followup") => {
                if let Some(b) = &body {
                    if let Some(chat) = turn.chats.last_mut() {
                        chat.parts.push(text_part(b));
                    }
                    turn.response = Some(b.clone());
                }
                if name == "completion_result" {
                    turn.completed = true;
                }
            }
            ("say", "reasoning") => {
                if let (Some(b), Some(chat)) = (&body, turn.chats.last_mut()) {
                    chat.parts.push(reasoning_part(b));
                }
            }
            ("ask", "tool" | "command" | "use_mcp_server") => {
                let parsed = json_text(m.get("text"));
                let (tool_name, input) = match name {
                    "command" => ("execute_command".to_owned(), json!({ "command": body })),
                    "use_mcp_server" => {
                        let p = parsed.unwrap_or(Value::Null);
                        let server = text(p.get("serverName")).unwrap_or_default();
                        let tool = text(p.get("toolName")).unwrap_or_else(|| "mcp".into());
                        (format!("mcp__{server}__{tool}"), structured_args(&p))
                    }
                    _ => {
                        let p = parsed.unwrap_or(Value::Null);
                        (text(p.get("tool")).unwrap_or_else(|| "tool".into()), p)
                    }
                };
                let id = format!("ts{ts}");
                if let Some(chat) = turn.chats.last_mut() {
                    chat.parts
                        .push(tool_call_part(Some(&id), &tool_name, &input));
                }
                turn.tools.push(ToolCall::new(id, tool_name, input, t));
            }
            ("say", "command_output" | "mcp_server_response") => {
                // Output belongs to the latest command or MCP call; it may come in parts.
                if let Some(tool) = turn.tools.last_mut() {
                    let mut result = tool.result.as_str().unwrap_or_default().to_owned();
                    if let Some(b) = &body {
                        if !result.is_empty() {
                            result.push('\n');
                        }
                        result.push_str(b);
                    }
                    tool.result = Value::String(result);
                    tool.end = Some(t);
                    pending.push(message(
                        "tool",
                        vec![tool_response_part(Some(&tool.id), &tool.result)],
                    ));
                }
            }
            ("say", "error") | ("ask", "api_req_failed") => {
                if let Some(chat) = turn.chats.last_mut() {
                    chat.error
                        .get_or_insert_with(|| body.clone().unwrap_or_else(|| "error".into()));
                }
            }
            _ => {}
        }
    }

    let count = turns.len();
    for (n, turn) in turns.iter().enumerate() {
        let is_last = n + 1 == count;
        let finished = turn.completed || !is_last;
        let trace = ids.trace(&format!("turn:{}", turn.ts));
        let root = Ids::span(&trace, "turn");
        let place = Place {
            trace: trace.clone(),
            parent: Some(root.clone()),
        };
        let chat_count = turn.chats.len();
        let mut last_model = None;
        for (k, chat) in turn.chats.iter().enumerate() {
            let done =
                finished_info(chat.info.as_ref()) || k + 1 < chat_count || finished || ctx.settled;
            if !done {
                batch.open += 1;
                continue;
            }
            let model = model_at(metadata.as_ref(), chat.ts / 1_000_000);
            let key = format!("chat:{}", chat.ts);
            let mut b = SpanBuilder::chat(model.as_deref(), ids.session())
                .ids(&trace, Ids::span(&trace, &key), Some(root.clone()))
                .time(chat.ts, chat.end)
                .error(chat.error.clone());
            let a = b.attrs();
            if let Some(info) = &chat.info {
                usage(flavor, info).write(a);
                a.float("gen_ai.usage.cost", float(info.get("cost")));
            }
            if !chat.input.is_empty() {
                a.value(
                    "gen_ai.input.messages",
                    ctx.content(Value::Array(chat.input.clone())),
                );
            }
            if !chat.parts.is_empty() {
                a.value(
                    "gen_ai.output.messages",
                    ctx.content(json!([message("assistant", chat.parts.clone())])),
                );
            }
            batch.units.push(unit(ids.key(&key), b.done()));
            last_model = model;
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
        let mut b = SpanBuilder::agent(source, ids.session())
            .ids(&trace, root, None)
            .time(turn.ts, turn.end);
        let a = b.attrs();
        a.str("gen_ai.request.model", last_model.as_deref())
            .str("qulight.turn.id", Some(&turn.ts.to_string()));
        if let Some(p) = &turn.prompt {
            a.value(
                "gen_ai.input.messages",
                ctx.content(json!([message("user", vec![text_part(p)])])),
            );
        }
        if let Some(r) = &turn.response {
            a.value(
                "gen_ai.output.messages",
                ctx.content(json!([message("assistant", vec![text_part(r)])])),
            );
        }
        if !finished {
            a.bool("qulight.turn.incomplete", true);
        }
        batch
            .units
            .push(unit(ids.key(&format!("turn:{}", turn.ts)), b.done()));
    }
    batch
}

/// MCP tool arguments are a JSON string inside the message.
fn structured_args(p: &Value) -> Value {
    match p.get("arguments") {
        Some(Value::String(s)) => {
            serde_json::from_str(s).unwrap_or_else(|_| Value::String(s.clone()))
        }
        Some(v) => v.clone(),
        None => Value::Null,
    }
}
