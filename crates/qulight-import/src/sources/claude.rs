//! Claude Code session transcripts: `~/.claude/projects/<encoded cwd>/<session>.jsonl`,
//! with sub-agent transcripts in `<session>/subagents/agent-<id>.jsonl`.
//!
//! Best effort: the line format is not documented. Read as observed: one JSON object per
//! line with `type` (`user`, `assistant`, `summary`, `system`, ...), `uuid`, `sessionId`,
//! `timestamp`, `isSidechain` and `message` in the Anthropic Messages shape. One API
//! response may be split over several `assistant` lines sharing `message.id`; they are
//! merged. Token counts come from `message.usage`, where `input_tokens` excludes cache
//! reads and writes (the normaliser's rule for `service.name` `claude-code`).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::build::{
    self, Batch, Ctx, Ids, Place, SpanBuilder, Tokens, ToolCall, error_text, message,
    reasoning_part, text, text_part, tool_call_part, tool_response_part, tool_unit, uint, unit,
};
use crate::sources::{Lines, file_stem};

const SOURCE: &str = "claude-code";
const SERVICE: &str = "claude-code";

/// Record types that carry nothing to import.
const IGNORED_TYPES: &[&str] = &[
    "summary",
    "system",
    "file-history-snapshot",
    "queue-operation",
    "attachment",
    "progress",
    "custom-title",
    "tag",
    // Bookkeeping records that newer Claude Code versions write (found in real transcripts:
    // about 17,000 of the 114,000 lines that were reported as an unknown shape).
    "last-prompt",
    "ai-title",
    "agent-name",
    "mode",
    "permission-mode",
    "file-history-delta",
    "session-owner",
    "bridge-session",
];

/// Stop reasons after which the model is done with the turn.
const FINAL_STOPS: &[&str] = &["end_turn", "stop_sequence", "max_tokens", "refusal"];

/// The files of one session: the main transcript and its sub-agent transcripts.
#[derive(Debug, Default, Clone)]
pub(crate) struct SessionFiles {
    pub(crate) main: Option<PathBuf>,
    pub(crate) agents: Vec<PathBuf>,
}

/// Groups transcript files by session: `<dir>/<id>.jsonl` with `<dir>/<id>/subagents/*`.
pub(crate) fn group(files: Vec<PathBuf>) -> Vec<SessionFiles> {
    let mut sessions: BTreeMap<PathBuf, SessionFiles> = BTreeMap::new();
    for file in files {
        let parent = file.parent().map_or_default(Path::to_path_buf);
        let in_subagents = parent.file_name().is_some_and(|n| n == "subagents");
        if in_subagents && let Some(session_dir) = parent.parent() {
            let main = session_dir.with_extension("jsonl");
            sessions.entry(main).or_default().agents.push(file);
        } else {
            let main = Some(file.clone());
            sessions.entry(file).or_default().main = main;
        }
    }
    sessions
        .into_iter()
        .map(|(main_path, mut s)| {
            // Sub-agent files whose main transcript was not among the inputs still go in
            // one session, under the main file's name.
            if s.main.is_none() && main_path.is_file() {
                s.main = Some(main_path);
            }
            s.agents.sort();
            s
        })
        .collect()
}

// ---------------------------------------------------------------------------------------
// Records.

#[derive(Debug)]
enum Rec {
    Prompt {
        uuid: Option<String>,
        text: String,
    },
    Interrupt,
    Assistant {
        id: String,
        model: Option<String>,
        blocks: Vec<Value>,
        stop: Option<String>,
        usage: Tokens,
    },
    Results {
        results: Vec<(String, Value, bool)>,
        /// Sub-agent id named by the result of the tool call that started it.
        agent: Option<String>,
    },
}

struct Line {
    time: u64,
    rec: Rec,
}

fn blocks_of(content: Option<&Value>) -> Vec<Value> {
    match content {
        Some(Value::String(s)) => vec![json!({"type": "text", "text": s})],
        Some(Value::Array(items)) => items.clone(),
        _ => Vec::new(),
    }
}

fn joined_text(blocks: &[Value]) -> String {
    blocks
        .iter()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|b| b.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Tool result content as one value: text blocks become one string.
fn result_value(content: Option<&Value>) -> Value {
    match content {
        Some(Value::Array(items))
            if items
                .iter()
                .all(|b| b.get("type").and_then(Value::as_str) == Some("text")) =>
        {
            Value::String(joined_text(items))
        }
        Some(v) => v.clone(),
        None => Value::Null,
    }
}

enum Parsed {
    Rec(Rec),
    Ignored,
    Unknown,
}

fn parse_line(line: &Value) -> Parsed {
    let kind = line.get("type").and_then(Value::as_str).unwrap_or_default();
    let msg = line.get("message");
    match kind {
        "user" => {
            if line.get("isMeta").and_then(Value::as_bool) == Some(true)
                || line.get("isCompactSummary").and_then(Value::as_bool) == Some(true)
            {
                return Parsed::Ignored;
            }
            let blocks = blocks_of(msg.and_then(|m| m.get("content")));
            let results: Vec<(String, Value, bool)> = blocks
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
                .map(|b| {
                    (
                        text(b.get("tool_use_id")).unwrap_or_default(),
                        result_value(b.get("content")),
                        b.get("is_error").and_then(Value::as_bool) == Some(true),
                    )
                })
                .collect();
            if !results.is_empty() {
                let agent = line
                    .get("toolUseResult")
                    .and_then(|r| text(r.get("agentId")));
                return Parsed::Rec(Rec::Results { results, agent });
            }
            let prompt = joined_text(&blocks);
            if prompt
                .trim_start()
                .starts_with("[Request interrupted by user")
            {
                return Parsed::Rec(Rec::Interrupt);
            }
            if prompt.trim().is_empty() {
                return Parsed::Ignored;
            }
            Parsed::Rec(Rec::Prompt {
                uuid: text(line.get("uuid")),
                text: prompt,
            })
        }
        "assistant" => {
            let Some(msg) = msg else {
                return Parsed::Unknown;
            };
            let model = text(msg.get("model"));
            // Claude Code writes its own error notices as `<synthetic>` assistant lines.
            if model.as_deref() == Some("<synthetic>") {
                return Parsed::Ignored;
            }
            let usage = msg.get("usage");
            let get = |k: &str| uint(usage.and_then(|u| u.get(k)));
            Parsed::Rec(Rec::Assistant {
                id: text(msg.get("id"))
                    .or_else(|| text(line.get("requestId")))
                    .or_else(|| text(line.get("uuid")))
                    .unwrap_or_default(),
                model,
                blocks: blocks_of(msg.get("content")),
                stop: text(msg.get("stop_reason")),
                usage: Tokens {
                    input: get("input_tokens"),
                    output: get("output_tokens"),
                    cache_read: get("cache_read_input_tokens"),
                    cache_write: get("cache_creation_input_tokens"),
                    reasoning: None,
                },
            })
        }
        k if IGNORED_TYPES.contains(&k) => Parsed::Ignored,
        _ => Parsed::Unknown,
    }
}

// ---------------------------------------------------------------------------------------
// Turns.

#[derive(Debug)]
struct Chat {
    id: String,
    start: u64,
    end: u64,
    /// Index of the last record of this response in the stream.
    last: usize,
    model: Option<String>,
    blocks: Vec<Value>,
    stop: Option<String>,
    usage: Tokens,
    /// Messages new since the previous request: the prompt or tool results.
    input: Vec<Value>,
}

#[derive(Debug)]
struct Turn {
    key: String,
    start: u64,
    end: u64,
    prompt: Option<String>,
    chats: Vec<Chat>,
    tools: Vec<ToolCall>,
    interrupted: bool,
    /// A later prompt started a new turn.
    followed: bool,
}

impl Turn {
    fn new(key: String, start: u64) -> Self {
        Self {
            key,
            start,
            end: start,
            prompt: None,
            chats: Vec::new(),
            tools: Vec::new(),
            interrupted: false,
            followed: false,
        }
    }

    fn model(&self) -> Option<&str> {
        self.chats.iter().rev().find_map(|c| c.model.as_deref())
    }

    /// The model finished, or the user stopped it, and no tool call is waiting.
    fn finished(&self) -> bool {
        self.followed
            || self.interrupted
            || (self.tools.iter().all(|t| t.end.is_some())
                && self
                    .chats
                    .last()
                    .and_then(|c| c.stop.as_deref())
                    .is_some_and(|s| FINAL_STOPS.contains(&s)))
    }

    fn response(&self) -> Option<String> {
        self.chats
            .iter()
            .rev()
            .map(|c| joined_text(&c.blocks))
            .find(|t| !t.trim().is_empty())
    }
}

/// Reads one transcript into turns. A sub-agent transcript is one turn.
#[allow(
    clippy::too_many_lines,
    reason = "one pass over the records, read top to bottom"
)]
fn turns(lines: &[Line], one_turn: bool) -> Vec<Turn> {
    let mut turns: Vec<Turn> = Vec::new();
    let mut pending: Vec<Value> = Vec::new();
    let mut last_time = lines.first().map_or(0, |l| l.time);
    for (i, line) in lines.iter().enumerate() {
        let t = line.time;
        match &line.rec {
            Rec::Prompt { uuid, text } => {
                if one_turn && !turns.is_empty() {
                    pending.push(message("user", vec![text_part(text)]));
                } else {
                    if let Some(prev) = turns.last_mut() {
                        prev.followed = true;
                    }
                    let key = uuid.clone().unwrap_or_else(|| format!("line{i}-{t}"));
                    let mut turn = Turn::new(key, t);
                    turn.prompt = Some(text.clone());
                    turns.push(turn);
                    pending = vec![message("user", vec![text_part(text)])];
                }
            }
            Rec::Interrupt => {
                if let Some(turn) = turns.last_mut() {
                    turn.interrupted = true;
                }
            }
            Rec::Assistant {
                id,
                model,
                blocks,
                stop,
                usage,
            } => {
                if turns.is_empty() {
                    turns.push(Turn::new(format!("line{i}-{t}"), last_time));
                }
                let Some(turn) = turns.last_mut() else {
                    continue;
                };
                let chat = if let Some(c) = turn.chats.iter_mut().find(|c| &c.id == id) {
                    c
                } else {
                    turn.chats.push(Chat {
                        id: id.clone(),
                        start: last_time,
                        end: t,
                        last: i,
                        model: None,
                        blocks: Vec::new(),
                        stop: None,
                        usage: Tokens::default(),
                        input: std::mem::take(&mut pending),
                    });
                    let n = turn.chats.len() - 1;
                    &mut turn.chats[n]
                };
                chat.end = t;
                chat.last = i;
                if model.is_some() {
                    chat.model.clone_from(model);
                }
                if stop.is_some() {
                    chat.stop.clone_from(stop);
                }
                // Split lines repeat the usage; the later one is the more complete.
                if !usage.is_empty() {
                    chat.usage = *usage;
                }
                for block in blocks {
                    if block.get("type").and_then(Value::as_str) == Some("tool_use")
                        && let Some(tid) = text(block.get("id"))
                        && !turn.tools.iter().any(|x| x.id == tid)
                    {
                        turn.tools.push(ToolCall::new(
                            tid,
                            text(block.get("name")).unwrap_or_else(|| "unknown".into()),
                            block.get("input").cloned().unwrap_or(Value::Null),
                            t,
                        ));
                    }
                    chat.blocks.push(block.clone());
                }
            }
            Rec::Results { results, .. } => {
                let mut parts = Vec::new();
                if let Some(turn) = turns.last_mut() {
                    for (id, value, is_error) in results {
                        if let Some(tool) = turn.tools.iter_mut().find(|x| &x.id == id) {
                            tool.end = Some(t);
                            tool.result = value.clone();
                            tool.error = is_error.then(|| error_text(value));
                        }
                        parts.push(tool_response_part(Some(id), value));
                    }
                }
                if !parts.is_empty() {
                    pending.push(message("tool", parts));
                }
            }
        }
        if let Some(turn) = turns.last_mut() {
            turn.end = turn.end.max(t);
        }
        last_time = t;
    }
    turns
}

fn output_parts(blocks: &[Value]) -> Vec<Value> {
    blocks
        .iter()
        .filter_map(|b| match b.get("type").and_then(Value::as_str)? {
            "text" => Some(text_part(b.get("text")?.as_str()?)),
            "thinking" => Some(reasoning_part(b.get("thinking")?.as_str()?)),
            "tool_use" | "server_tool_use" => Some(tool_call_part(
                b.get("id").and_then(Value::as_str),
                b.get("name").and_then(Value::as_str).unwrap_or("unknown"),
                b.get("input").unwrap_or(&Value::Null),
            )),
            _ => None,
        })
        .collect()
}

/// Where a stream's spans go.
struct Root {
    trace: String,
    /// The span the turn (or sub-agent run) hangs under, if any.
    parent: Option<String>,
    /// Sub-agent id, for a sub-agent transcript.
    agent: Option<String>,
    /// Sub-agent type, from the tool call that started it.
    name: Option<String>,
}

/// Builds the units of one stream; items that look unfinished are counted in `batch.open`.
#[allow(clippy::too_many_lines, reason = "one span kind after another")]
fn build(
    turns: &[Turn],
    lines_len: usize,
    ids: &Ids,
    root: Option<&Root>,
    ctx: &Ctx,
    batch: &mut Batch,
) {
    let last_index = lines_len.saturating_sub(1);
    let count = turns.len();
    for (n, turn) in turns.iter().enumerate() {
        let is_last = n + 1 == count;
        let finished = turn.finished();
        let (trace, scope_key, root_name) = match root {
            Some(r) => (
                r.trace.clone(),
                format!("agent:{}", r.agent.as_deref().unwrap_or("sidechain")),
                r.name.as_deref().unwrap_or("subagent").to_owned(),
            ),
            None => (
                ids.trace(&format!("turn:{}", turn.key)),
                format!("turn:{}", turn.key),
                SERVICE.to_owned(),
            ),
        };
        let root_span = Ids::span(&trace, &scope_key);

        for chat in &turn.chats {
            let done = chat.last < last_index || finished || ctx.settled || !is_last;
            if !done {
                batch.open += 1;
                continue;
            }
            let mut b = SpanBuilder::chat(chat.model.as_deref(), ids.session())
                .ids(
                    &trace,
                    Ids::span(&trace, &format!("chat:{}", chat.id)),
                    Some(root_span.clone()),
                )
                .time(chat.start, chat.end);
            let a = b.attrs();
            a.str("gen_ai.provider.name", Some("anthropic"))
                .str("gen_ai.response.model", chat.model.as_deref())
                .str("gen_ai.response.id", Some(&chat.id))
                .value(
                    "gen_ai.response.finish_reasons",
                    chat.stop.as_ref().map(|s| json!([s])),
                );
            chat.usage.write(a);
            if !chat.input.is_empty() {
                a.value(
                    "gen_ai.input.messages",
                    ctx.content(Value::Array(chat.input.clone())),
                );
            }
            let mut out = message("assistant", output_parts(&chat.blocks));
            if let Some(stop) = &chat.stop {
                out["finish_reason"] = Value::String(stop.clone());
            }
            a.value("gen_ai.output.messages", ctx.content(json!([out])));
            if let Some(agent) = root.and_then(|r| r.agent.as_deref()) {
                a.str("gen_ai.agent.id", Some(agent));
            }
            batch
                .units
                .push(unit(ids.key(&format!("chat:{}", chat.id)), b.done()));
        }

        let place = Place {
            trace: trace.clone(),
            parent: Some(root_span.clone()),
        };
        for tool in &turn.tools {
            if tool.end.is_none() && !(ctx.settled || (finished && !is_last)) {
                batch.open += 1;
                continue;
            }
            batch
                .units
                .push(tool_unit(ids, &place, tool, turn.end, ctx));
        }

        if !(finished || ctx.settled) {
            batch.open += 1;
            continue;
        }
        let mut b = SpanBuilder::agent(&root_name, ids.session())
            .ids(&trace, root_span, root.and_then(|r| r.parent.clone()))
            .time(turn.start, turn.end);
        let a = b.attrs();
        a.str("gen_ai.request.model", turn.model());
        if let Some(r) = root {
            a.str("gen_ai.agent.id", r.agent.as_deref());
        } else {
            a.str("qulight.turn.id", Some(&turn.key));
        }
        if let Some(prompt) = &turn.prompt {
            a.value(
                "gen_ai.input.messages",
                ctx.content(json!([message("user", vec![text_part(prompt)])])),
            );
        }
        if let Some(response) = turn.response() {
            a.value(
                "gen_ai.output.messages",
                ctx.content(json!([message("assistant", vec![text_part(&response)])])),
            );
        }
        if turn.interrupted {
            a.bool("qulight.turn.interrupted", true);
        }
        if !finished {
            a.bool("qulight.turn.incomplete", true);
        }
        batch.units.push(unit(ids.key(&scope_key), b.done()));
    }
}

// ---------------------------------------------------------------------------------------
// Sessions.

struct Stream {
    lines: Vec<Line>,
    session: Option<String>,
    version: Option<String>,
}

fn read_stream(lines: Lines, batch: &mut Batch) -> BTreeMap<Option<String>, Stream> {
    // Main lines under `None`; sidechain lines (older versions wrote sub-agents into the
    // main file) under their agent id.
    let mut streams: BTreeMap<Option<String>, Stream> = BTreeMap::new();
    let mut last_time = 0;
    for line in lines {
        let Some(line) = line else {
            batch.unknown += 1;
            continue;
        };
        let time = line
            .get("timestamp")
            .and_then(crate::time::from_json)
            .unwrap_or(last_time);
        last_time = time;
        let rec = match parse_line(&line) {
            Parsed::Rec(r) => r,
            Parsed::Ignored => continue,
            Parsed::Unknown => {
                batch.unknown += 1;
                continue;
            }
        };
        let side = line.get("isSidechain").and_then(Value::as_bool) == Some(true);
        let key = side.then(|| text(line.get("agentId")).unwrap_or_else(|| "sidechain".into()));
        let stream = streams.entry(key).or_insert_with(|| Stream {
            lines: Vec::new(),
            session: None,
            version: None,
        });
        if stream.session.is_none() {
            stream.session = text(line.get("sessionId"));
        }
        if stream.version.is_none() {
            stream.version = text(line.get("version"));
        }
        stream.lines.push(Line { time, rec });
    }
    streams
}

/// Imports one session: its main transcript and sub-agent transcripts.
pub(crate) fn import(
    files: &SessionFiles,
    ctx: &Ctx,
    read: &dyn Fn(&Path) -> Option<Lines>,
) -> Batch {
    let mut batch = Batch {
        resource: build::resource(SERVICE, SOURCE, true),
        ..Batch::default()
    };
    let mut main_streams = files
        .main
        .as_deref()
        .and_then(read)
        .map_or_default(|l| read_stream(l, &mut batch));
    let mut agent_streams: Vec<(String, Stream)> = Vec::new();
    for path in &files.agents {
        let Some(lines) = read(path) else { continue };
        let id = file_stem(path).trim_start_matches("agent-").to_owned();
        for (_, stream) in read_stream(lines, &mut batch) {
            agent_streams.push((id.clone(), stream));
        }
    }
    let main = main_streams.remove(&None);
    for (key, stream) in main_streams {
        agent_streams.push((key.unwrap_or_default(), stream));
    }

    let session = main
        .as_ref()
        .and_then(|s| s.session.clone())
        .or_else(|| agent_streams.iter().find_map(|(_, s)| s.session.clone()))
        .or_else(|| files.main.as_deref().map(|p| file_stem(p).to_owned()))
        .unwrap_or_else(|| "unknown".to_owned());
    let version = main
        .as_ref()
        .and_then(|s| s.version.clone())
        .or_else(|| agent_streams.iter().find_map(|(_, s)| s.version.clone()));
    batch.resource.str("service.version", version.as_deref());
    let ids = Ids::new(SOURCE, &session).with_global_items();

    // Sub-agents named by the result of the tool call that started them hang under it.
    let mut links: HashMap<String, Root> = HashMap::new();
    if let Some(main) = &main {
        let main_turns = turns(&main.lines, false);
        let mut current: Option<String> = None;
        let mut turn_index = 0;
        for line in &main.lines {
            match &line.rec {
                Rec::Prompt { .. } => {
                    current = main_turns.get(turn_index).map(|t| t.key.clone());
                    turn_index += 1;
                }
                Rec::Results {
                    results,
                    agent: Some(agent),
                } => {
                    let key = current
                        .clone()
                        .or_else(|| main_turns.first().map(|t| t.key.clone()));
                    if let (Some(key), Some((tool_id, _, _))) = (key, results.first()) {
                        let trace = ids.trace(&format!("turn:{key}"));
                        let parent = Ids::span(&trace, &format!("tool:{tool_id}"));
                        let name = main_turns
                            .iter()
                            .flat_map(|t| &t.tools)
                            .find(|t| &t.id == tool_id)
                            .and_then(|t| text(t.input.get("subagent_type")));
                        links.insert(
                            agent.clone(),
                            Root {
                                trace,
                                parent: Some(parent),
                                agent: Some(agent.clone()),
                                name,
                            },
                        );
                    }
                }
                _ => {}
            }
        }
        build(&main_turns, main.lines.len(), &ids, None, ctx, &mut batch);
    }
    for (agent, stream) in &agent_streams {
        // The link to the turn that started a sub-agent comes from the Task result, which
        // is written when the sub-agent ends. Until then nothing of it is sent: it would go
        // to a fallback trace, recorded as sent, and stay apart from the rest of its turn.
        if main.is_some() && !ctx.settled && !links.contains_key(agent) {
            batch.open += 1;
            continue;
        }
        let root = links.remove(agent).unwrap_or_else(|| Root {
            trace: ids.trace(&format!("agent:{agent}")),
            parent: None,
            agent: Some(agent.clone()),
            name: None,
        });
        let agent_turns = turns(&stream.lines, true);
        build(
            &agent_turns,
            stream.lines.len(),
            &ids,
            Some(&root),
            ctx,
            &mut batch,
        );
    }
    batch
}

#[cfg(test)]
mod pending_link_tests {
    #![allow(
        clippy::unwrap_used,
        clippy::assert_is_empty,
        reason = "test code fails loudly"
    )]

    use std::path::{Path, PathBuf};

    use crate::build::{Batch, Ctx};
    use crate::sources::{self, claude};

    fn fixture() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/claude-code/projects/-work-app")
    }

    const SESSION: &str = "7d3e1f0a-0000-4000-8000-000000000001";

    /// Trace ids of the sub-agent's chat spans (the sub-agent runs claude-haiku-4-5).
    fn sub_chat_traces(batch: &Batch) -> Vec<String> {
        batch
            .units
            .iter()
            .flat_map(|u| &u.spans)
            .filter(|s| {
                s.name.starts_with("chat")
                    && s.attrs
                        .get("gen_ai.request.model")
                        .is_some_and(|m| m == "claude-haiku-4-5")
            })
            .map(|s| s.trace_id.clone())
            .collect()
    }

    #[test]
    fn sub_agent_waits_for_its_link_to_the_turn() {
        let main_path = fixture().join(format!("{SESSION}.jsonl"));
        let agent_path = fixture().join(SESSION).join("subagents/agent-a1.jsonl");
        let main_all = sources::read_lines(&main_path).unwrap();
        let mut agent_lines = sources::read_lines(&agent_path).unwrap();
        // The sub-agent goes on after its first answer, so that answer counts as finished.
        agent_lines.push(Some(serde_json::json!({
            "type": "user", "isSidechain": true, "agentId": "a1", "sessionId": SESSION,
            "uuid": "s-3", "parentUuid": "s-2", "timestamp": "2026-12-04T12:00:10.000Z",
            "message": {"role": "user", "content": "and the tests?"}
        })));
        // The main transcript as it is while the sub-agent still runs: up to, not
        // including, the Task result that names the sub-agent.
        let cut = main_all
            .iter()
            .position(|l| {
                l.as_ref()
                    .is_some_and(|v| v.to_string().contains("agentId"))
            })
            .unwrap();
        let main_early = main_all[..cut].to_vec();
        let files = claude::SessionFiles {
            main: Some(main_path.clone()),
            agents: vec![agent_path.clone()],
        };
        let ctx = Ctx {
            capture_content: true,
            max_content_bytes: 64 * 1024,
            settled: false,
        };
        let import = |main: &sources::Lines| {
            claude::import(&files, &ctx, &|p| {
                Some(if p == main_path.as_path() {
                    main.clone()
                } else {
                    agent_lines.clone()
                })
            })
        };
        let early = sub_chat_traces(&import(&main_early));
        let later = sub_chat_traces(&import(&main_all));
        assert!(!later.is_empty());
        for t in &early {
            assert!(
                later.contains(t),
                "sent early in trace {t}, later in {later:?}"
            );
        }
    }
}
