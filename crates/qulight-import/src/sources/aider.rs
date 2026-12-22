//! Aider: the analytics log (`--analytics-log FILE`) and the chat history
//! (`.aider.chat.history.md`).
//!
//! The analytics log is JSONL, `{event, properties, user_id, time}` with `time` in Unix
//! seconds (from the Aider source). Each `message_send` event is one model request with
//! `main_model`, `prompt_tokens` (including cache tokens), `completion_tokens` and `cost`.
//! A `launched` event starts a session; Aider has no session id of its own.
//!
//! The chat history is Markdown (best effort, not a documented format): `# aider chat
//! started at <local time>` starts a session, `#### ` lines are the user's prompts, `> `
//! lines are Aider's own output, and the rest is the model's answer. It has no times per
//! message and no tokens, so it only gives the prompts and answers; turn times are the
//! session start plus one millisecond per turn, marked `qulight.import.time_estimated`.
//! The two files are not linked: import the analytics log for tokens and cost.

use std::collections::HashMap;

use serde_json::{Value, json};

use crate::build::{
    self, Batch, Ctx, Ids, SpanBuilder, Tokens, float, message, text, text_part, uint, unit,
};
use crate::sources::Lines;

const SOURCE: &str = "aider";
const SERVICE: &str = "aider";

/// `anthropic/claude-sonnet-4-5` to provider and model.
fn split_model(full: &str) -> (Option<&str>, &str) {
    match full.split_once('/') {
        Some((provider, model)) if !provider.is_empty() && !model.is_empty() => {
            (Some(provider), model)
        }
        _ => (None, full),
    }
}

/// Imports an analytics log.
pub(crate) fn import_analytics(lines: Lines, _ctx: &Ctx) -> Batch {
    let mut batch = Batch {
        resource: build::resource(SERVICE, "aider-analytics", false),
        ..Batch::default()
    };
    let mut session: Option<String> = None;
    let mut seen: HashMap<String, usize> = HashMap::new();
    for line in lines {
        let Some(line) = line else {
            batch.unknown += 1;
            continue;
        };
        let Some(event) = text(line.get("event")) else {
            batch.unknown += 1;
            continue;
        };
        let time = line
            .get("time")
            .and_then(crate::time::from_json)
            .unwrap_or(0);
        let user = text(line.get("user_id"));
        if event == "launched" || session.is_none() {
            session = Some(format!(
                "aider-{}-{}",
                user.as_deref().unwrap_or("unknown"),
                time / 1_000_000_000
            ));
        }
        if event != "message_send" {
            continue;
        }
        let props = line.get("properties").cloned().unwrap_or(Value::Null);
        let canonical = line.to_string();
        let n = seen.entry(canonical.clone()).or_insert(0);
        *n += 1;
        let item = format!("msg:{}:{n}", qulight_hook::otlp::trace_id(&[&canonical]));
        let sess = session.clone().unwrap_or_default();
        let ids = Ids::new(SOURCE, &sess);
        let full_model = text(props.get("main_model"));
        let (provider, model) = full_model.as_deref().map_or((None, None), |m| {
            let (p, m) = split_model(m);
            (p, Some(m))
        });
        let trace = ids.trace(&item);
        let mut b = SpanBuilder::chat(model, ids.session())
            .ids(&trace, Ids::span(&trace, "chat"), None)
            .time(time, time);
        let a = b.attrs();
        a.str("gen_ai.provider.name", provider)
            .str("gen_ai.response.model", model)
            .str("user.id", user.as_deref())
            .str(
                "aider.edit_format",
                text(props.get("edit_format")).as_deref(),
            )
            .str("aider.weak_model", text(props.get("weak_model")).as_deref())
            .str(
                "aider.editor_model",
                text(props.get("editor_model")).as_deref(),
            )
            .float("gen_ai.usage.cost", float(props.get("cost")));
        Tokens {
            input: uint(props.get("prompt_tokens")),
            output: uint(props.get("completion_tokens")),
            ..Tokens::default()
        }
        .write(a);
        batch.units.push(unit(ids.key(&item), b.done()));
    }
    batch
}

#[derive(Debug, Default)]
struct MdTurn {
    prompt: String,
    answer: String,
}

#[derive(Debug)]
struct MdSession {
    started: String,
    time: u64,
    model: Option<String>,
    turns: Vec<MdTurn>,
}

/// Imports a chat history file.
#[allow(
    clippy::too_many_lines,
    reason = "parse, then build; read top to bottom"
)]
pub(crate) fn import_history(text_in: &str, ctx: &Ctx) -> Batch {
    let mut batch = Batch {
        resource: build::resource(SERVICE, "aider-chat-history", true),
        ..Batch::default()
    };
    let mut sessions: Vec<MdSession> = Vec::new();
    let mut in_prompt = false;
    for line in text_in.lines() {
        if let Some(started) = line.strip_prefix("# aider chat started at ") {
            let started = started.trim().to_owned();
            let time = crate::time::parse_iso(&started).unwrap_or(0);
            if time == 0 {
                batch.unknown += 1;
            }
            sessions.push(MdSession {
                started,
                time,
                model: None,
                turns: Vec::new(),
            });
            in_prompt = false;
            continue;
        }
        let Some(session) = sessions.last_mut() else {
            if !line.trim().is_empty() {
                batch.unknown += 1;
            }
            continue;
        };
        if let Some(prompt) = line.strip_prefix("#### ") {
            if in_prompt && let Some(turn) = session.turns.last_mut() {
                turn.prompt.push('\n');
                turn.prompt.push_str(prompt);
            } else {
                session.turns.push(MdTurn {
                    prompt: prompt.to_owned(),
                    answer: String::new(),
                });
            }
            in_prompt = true;
            continue;
        }
        in_prompt = false;
        if let Some(info) = line
            .strip_prefix("> ")
            .or_else(|| (line == ">").then_some(""))
        {
            if let Some(rest) = info.strip_prefix("Main model: ") {
                let model = rest.split(" with ").next().unwrap_or(rest).trim();
                if !model.is_empty() {
                    session.model = Some(model.to_owned());
                }
            }
            continue;
        }
        if let Some(turn) = session.turns.last_mut() {
            turn.answer.push_str(line);
            turn.answer.push('\n');
        }
    }

    let session_count = sessions.len();
    for (s, session) in sessions.iter().enumerate() {
        let sid = format!("aider-chat-{}", session.time / 1_000_000_000);
        let ids = Ids::new(SOURCE, &sid);
        let (provider, model) = session.model.as_deref().map_or((None, None), |m| {
            let (p, m) = split_model(m);
            (p, Some(m))
        });
        let turn_count = session.turns.len();
        for (i, turn) in session.turns.iter().enumerate() {
            let last = s + 1 == session_count && i + 1 == turn_count;
            if last && !ctx.settled {
                batch.open += 1;
                continue;
            }
            let item = format!("turn:{}:{i}", session.started);
            let trace = ids.trace(&item);
            let t = session.time + crate::time::ms(i as u64);
            let mut b = SpanBuilder::agent(SERVICE, ids.session())
                .ids(&trace, Ids::span(&trace, "turn"), None)
                .time(t, t);
            let a = b.attrs();
            a.str("gen_ai.request.model", model)
                .str("gen_ai.provider.name", provider)
                .bool("qulight.import.time_estimated", true)
                .value(
                    "gen_ai.input.messages",
                    ctx.content(json!([message(
                        "user",
                        vec![text_part(turn.prompt.trim())]
                    )])),
                );
            let answer = turn.answer.trim();
            if !answer.is_empty() {
                a.value(
                    "gen_ai.output.messages",
                    ctx.content(json!([message("assistant", vec![text_part(answer)])])),
                );
            }
            batch.units.push(unit(ids.key(&item), b.done()));
        }
    }
    batch
}
