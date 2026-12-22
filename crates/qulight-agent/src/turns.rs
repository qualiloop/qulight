//! `sessions turns`: the Turns tab of the web UI on the command line and in MCP. The same
//! grouping as `turnGroups`, `turnSummary` and `turnsOf` in the web UI's `app.js`: coding
//! agents often split one turn over several trace ids (spans in one trace, log events in
//! traces made up from the session and prompt or turn id). Traces whose spans carry the same
//! prompt id (Claude Code, Gemini CLI) or turn id (Codex) are one turn; a trace made only of
//! log events without either id joins the turn that runs at its time.
//!
//! The session is read in pages (`GET /api/v1/sessions/{id}?limit=..`) as the web UI does,
//! so a session too large for one answer works too. Each span is reduced to the few facts
//! a turn needs while its page's content is at hand.

use std::fmt::Write as _;

use serde_json::{Map, Value, json};

use crate::client::{api_error, encode};
use crate::read::client;
use crate::untrusted::{clean, part};
use crate::{Ctx, Failure, Output};

/// Traces per page, as the web UI asks.
const PAGE_TRACES: u32 = 10_000;

/// Largest page read (the server answers at most 24 MiB).
const PAGE_LIMIT: u64 = 25 * 1024 * 1024;

/// What a turn needs to know about one span.
#[derive(Debug, Clone, Default)]
struct Span {
    trace_id: String,
    start: u128,
    end: u128,
    prompt_id: Option<String>,
    turn_id: Option<String>,
    from_log: bool,
    error: bool,
    llm: bool,
    /// Cost and tokens (in, out) of a billable span.
    billable: Option<(Option<f64>, u64, u64)>,
    /// Where a prompt may come from, in the order the web UI looks: the last user message
    /// of the input (with text), a `prompt` attribute, the input value of a span named like
    /// a prompt.
    prompt: Option<String>,
    /// The last output message with text.
    reply: Option<String>,
    /// The tool called, and the call id when the span has one.
    tool: Option<(String, Option<String>)>,
}

/// Text of a message's text parts (or its value, when it is text).
fn message_text(m: &Value) -> String {
    match m.get("parts").and_then(Value::as_array) {
        Some(parts) => parts
            .iter()
            .filter(|p| p["type"] == "text")
            .map(|p| p["text"].as_str().unwrap_or(""))
            .collect::<Vec<_>>()
            .join("\n"),
        None => m["value"].as_str().unwrap_or("").to_owned(),
    }
}

/// A value as text: JSON shown indented, as the web UI does.
fn pretty(v: &Value) -> String {
    match v {
        Value::String(s) => {
            let t = s.trim_start();
            if (t.starts_with('{') || t.starts_with('['))
                && let Ok(j) = serde_json::from_str::<Value>(s)
            {
                return serde_json::to_string_pretty(&j).unwrap_or_else(|_| s.clone());
            }
            s.clone()
        }
        other => serde_json::to_string_pretty(other).unwrap_or_default(),
    }
}

fn ns(v: &Value) -> Option<u128> {
    match v {
        Value::String(s) => s.parse().ok(),
        Value::Number(n) => n.as_u64().map(u128::from),
        _ => None,
    }
}

/// A non-empty text or number of an object, as text.
fn some_id(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn span_of(sp: &Value, content: &[Value]) -> Span {
    let item = |i: &Value| {
        i.as_u64()
            .and_then(|i| content.get(usize::try_from(i).ok()?))
    };
    let items = |k: &str| -> Vec<&Value> {
        sp[k]
            .as_array()
            .map_or_default(|a| a.iter().filter_map(item).collect())
    };
    let corr = &sp["metadata"]["correlation"];
    let attrs = &sp["metadata"]["attributes"];
    let start = ns(&sp["start_unix_nano"]).unwrap_or(0);
    let name = sp["name"].as_str().unwrap_or("");
    let usage = &sp["usage"];
    let billable = (usage["role"] == "billable").then(|| {
        (
            sp["cost_usd"].as_f64(),
            usage["input_tokens"].as_u64().unwrap_or(0),
            usage["output_tokens"].as_u64().unwrap_or(0),
        )
    });
    // The web UI stops at the first span that has any of these, in this order.
    let prompt = if sp.get("input").is_some_and(|v| !v.is_null()) {
        items("input")
            .into_iter()
            .filter(|m| m["role"] == "user")
            .map(message_text)
            .rfind(|t| !t.is_empty())
    } else {
        None
    }
    .or_else(|| attrs["prompt"].as_str().map(str::to_owned))
    .or_else(|| {
        let lower = name.to_lowercase();
        let named = lower.contains("prompt") || lower.contains("user");
        item(&sp["input_value"])
            .filter(|_| named)
            .map(|v| match v.get("value") {
                None | Some(Value::Null) => String::new(),
                Some(x) => pretty(x),
            })
    });
    let reply = items("output")
        .into_iter()
        .map(message_text)
        .rfind(|t| !t.is_empty());
    let tool_name = match item(&sp["tool_call"]) {
        Some(c) => c["name"].as_str().map(str::to_owned),
        None if sp["tool_call"].is_null() && sp["kind"] == "tool" => Some(name.to_owned()),
        None => None,
    }
    .filter(|n| !n.is_empty());
    let call_id = ["call_id", "gen_ai.tool.call.id", "tool_use_id"]
        .iter()
        .find_map(|k| some_id(&attrs[*k]));
    Span {
        trace_id: sp["trace_id"].as_str().unwrap_or("").to_owned(),
        start,
        end: ns(&sp["end_unix_nano"]).unwrap_or(start),
        prompt_id: some_id(&corr["prompt_id"]),
        turn_id: some_id(&corr["turn_id"]),
        from_log: sp["flags"]
            .as_array()
            .is_some_and(|f| f.iter().any(|x| x == "from_log")),
        error: sp["status"] == "error",
        llm: sp["kind"] == "llm",
        billable,
        prompt,
        reply,
        tool: tool_name.map(|n| (n, call_id)),
    }
}

/// A session read for its turns: its totals, its traces (start order) and its spans.
#[derive(Debug, Default)]
struct Session {
    summary: Value,
    traces: Vec<Value>,
    spans: Vec<Span>,
}

/// Reads every page of a session.
fn read_session(id: &str, ctx: &Ctx<'_>) -> Result<Session, Failure> {
    let client = client(ctx)?;
    let mut s = Session::default();
    let mut cursor: Option<String> = None;
    let mut pages = 0;
    loop {
        pages += 1;
        let mut path = format!("/api/v1/sessions/{}?limit={PAGE_TRACES}", encode(id));
        if let Some(c) = &cursor {
            let _ = write!(path, "&cursor={}", encode(c));
        }
        let resp = client.get(&path, PAGE_LIMIT)?;
        if !(200..300).contains(&resp.status) {
            return Err(api_error(&resp));
        }
        let page = resp.json()?;
        let content = page["content"].as_array().map_or(&[][..], Vec::as_slice);
        for sp in page["spans"].as_array().map_or(&[][..], Vec::as_slice) {
            s.spans.push(span_of(sp, content));
        }
        s.summary = page["session"].clone();
        s.traces = page["traces"].as_array().cloned().unwrap_or_default();
        cursor = page["next_cursor"].as_str().map(str::to_owned);
        if cursor.is_none() {
            break;
        }
    }
    // In start order across pages, as in one answer.
    if pages > 1 {
        s.spans
            .sort_by(|a, b| a.start.cmp(&b.start).then(a.trace_id.cmp(&b.trace_id)));
    }
    Ok(s)
}

/// One turn: its traces and spans (start order); `loose` when log events joined it.
#[derive(Debug)]
struct Group<'a> {
    traces: Vec<&'a Value>,
    spans: Vec<&'a Span>,
    start: u128,
    loose: bool,
}

fn trace_start(t: &Value) -> u128 {
    t["start_time"]
        .as_str()
        .and_then(qulight_api::params::parse_time)
        .map_or(0, u128::from)
}

/// The web UI's `turnGroups`.
fn groups(s: &Session) -> Vec<Group<'_>> {
    let mut by_trace: Vec<(&str, Vec<&Span>)> = Vec::new();
    for sp in &s.spans {
        match by_trace.iter_mut().find(|(t, _)| *t == sp.trace_id) {
            Some((_, v)) => v.push(sp),
            None => by_trace.push((&sp.trace_id, vec![sp])),
        }
    }
    let spans_of = |id: &str| -> Vec<&Span> {
        by_trace
            .iter()
            .find(|(t, _)| *t == id)
            .map_or_else(Vec::new, |(_, v)| v.clone())
    };
    let key_of = |spans: &[&Span]| -> Option<String> {
        spans
            .iter()
            .find_map(|sp| sp.prompt_id.as_ref().map(|p| format!("p:{p}")))
            .or_else(|| {
                spans
                    .iter()
                    .find_map(|sp| sp.turn_id.as_ref().map(|t| format!("t:{t}")))
            })
    };
    let mut keyed: Vec<(String, Group<'_>)> = Vec::new();
    let mut loose: Vec<&Span> = Vec::new();
    for t in &s.traces {
        let id = t["trace_id"].as_str().unwrap_or("");
        let spans = spans_of(id);
        let key = match key_of(&spans) {
            Some(k) => k,
            None if !spans.is_empty() && spans.iter().all(|sp| sp.from_log) => {
                loose.extend(spans);
                continue;
            }
            None => format!("tr:{id}"),
        };
        match keyed.iter_mut().find(|(k, _)| *k == key) {
            Some((_, g)) => {
                g.traces.push(t);
                g.spans.extend(spans);
            }
            None => keyed.push((
                key,
                Group {
                    traces: vec![t],
                    spans,
                    start: 0,
                    loose: false,
                },
            )),
        }
    }
    let mut list: Vec<Group<'_>> = keyed.into_iter().map(|(_, g)| g).collect();
    for g in &mut list {
        g.start = g
            .spans
            .iter()
            .map(|sp| sp.start)
            .min()
            .unwrap_or_else(|| trace_start(g.traces[0]));
    }
    list.sort_by_key(|g| g.start);
    if !list.is_empty() {
        // Log events with neither id go to the last turn that started by the time they
        // ended (a prompt event ends as its turn starts), or the first turn.
        for sp in loose {
            let at = list.iter().rposition(|g| g.start <= sp.end).unwrap_or(0);
            list[at].spans.push(sp);
            list[at].loose = true;
        }
    } else if !loose.is_empty() {
        for t in &s.traces {
            list.push(Group {
                traces: vec![t],
                spans: spans_of(t["trace_id"].as_str().unwrap_or("")),
                start: trace_start(t),
                loose: false,
            });
        }
    }
    for g in &mut list {
        g.spans.sort_by_key(|sp| sp.start);
    }
    list
}

/// The web UI's `turnSummary`: the trace's totals, or added up from the billable spans of
/// a joined turn.
fn summary(g: &Group<'_>) -> Value {
    if g.traces.len() == 1 && !g.loose {
        return g.traces[0].clone();
    }
    let main = g
        .traces
        .iter()
        .find(|t| {
            let n = t["name"].as_str().unwrap_or("");
            ["turn", "interaction", "agent"]
                .iter()
                .any(|w| n.contains(w))
        })
        .unwrap_or(&g.traces[0]);
    let (mut priced, mut unpriced) = (0_u64, 0_u64);
    let (mut cost, mut input, mut output, mut calls, mut errors) = (0.0, 0, 0, 0, 0);
    let (mut t0, mut t1) = (u128::MAX, 0);
    for sp in &g.spans {
        t0 = t0.min(sp.start);
        t1 = t1.max(sp.end);
        errors += u64::from(sp.error);
        calls += u64::from(sp.llm);
        if let Some((c, i, o)) = sp.billable {
            if let Some(c) = c {
                cost += c;
                if c != 0.0 || i != 0 || o != 0 {
                    priced += 1;
                }
            } else {
                unpriced += 1;
            }
            input += i;
            output += o;
        }
    }
    let t0 = if g.spans.is_empty() { 0 } else { t0 };
    json!({
        "trace_id": main["trace_id"],
        "name": main["name"],
        "start_time": qulight_api::params::format_time(u64::try_from(t0).unwrap_or(u64::MAX)),
        "duration_ms": ms(t1.saturating_sub(t0)),
        "status": if errors > 0 { "error" } else { "ok" },
        "error_count": errors,
        "llm_call_count": calls,
        "cost_call_count":priced+unpriced,"unpriced_count":unpriced,
        "cost_usd": (priced > 0 || unpriced == 0).then_some(cost),
        "pricing_incomplete": unpriced > 0,
        "usage": { "input_tokens": input, "output_tokens": output, "total_tokens": input + output },
    })
}

#[allow(
    clippy::cast_precision_loss,
    reason = "a duration in ms, shown with three decimals"
)]
fn ms(ns: u128) -> f64 {
    (ns as f64 / 1e3).round() / 1e3
}

/// The web UI's `turnsOf`, as JSON: each turn's totals with its prompt, reply, tools and
/// number of traces.
fn turns(s: &Session) -> Vec<Value> {
    groups(s)
        .iter()
        .map(|g| {
            let mut t = summary(g);
            let prompt = g.spans.iter().find_map(|sp| sp.prompt.clone());
            let reply = g.spans.iter().rev().find_map(|sp| sp.reply.clone());
            // A tool run can show as a span and as a log event of the same call: count
            // call ids once.
            let mut tools: Vec<(String, u64)> = Vec::new();
            let mut seen: Vec<&str> = Vec::new();
            for sp in &g.spans {
                let Some((name, id)) = &sp.tool else { continue };
                if let Some(id) = id {
                    if seen.contains(&id.as_str()) {
                        continue;
                    }
                    seen.push(id);
                }
                match tools.iter_mut().find(|(n, _)| n == name) {
                    Some((_, c)) => *c += 1,
                    None => tools.push((name.clone(), 1)),
                }
            }
            tools.sort_by_key(|t| std::cmp::Reverse(t.1));
            let mut traces: Vec<&str> = g.spans.iter().map(|sp| sp.trace_id.as_str()).collect();
            traces.sort_unstable();
            traces.dedup();
            if let Value::Object(m) = &mut t {
                m.insert("prompt".into(), json!(prompt.unwrap_or_default()));
                m.insert("reply".into(), json!(reply.unwrap_or_default()));
                m.insert(
                    "tools".into(),
                    Value::Array(
                        tools
                            .iter()
                            .map(|(n, c)| json!({"name": n, "count": c}))
                            .collect(),
                    ),
                );
                m.insert("trace_count".into(), json!(traces.len()));
            }
            t
        })
        .collect()
}

fn one_line(text: &str, width: usize) -> String {
    let text = clean(text).split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= width {
        return text;
    }
    let mut out: String = text.chars().take(width.saturating_sub(1)).collect();
    out.push('~');
    out
}

/// What the web UI shows for a turn's prompt.
fn prompt_shown(t: &Value) -> String {
    match t["prompt"].as_str().unwrap_or("") {
        "" => format!(
            "Prompt not recorded ({})",
            t["name"]
                .as_str()
                .filter(|n| !n.is_empty())
                .unwrap_or("turn")
        ),
        // Codex sends "[REDACTED]" unless it is told to log prompts.
        "[REDACTED]" => {
            "Prompt hidden by the source (Codex: set log_user_prompt = true)".to_owned()
        }
        p => p.to_owned(),
    }
}

fn table(id: &str, turns: &[Value], total: &Value) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "Session {}: {} turns\n", clean(id), turns.len());
    let _ = writeln!(
        out,
        "{:>3} {:<20} {:<48} {:<28} {:>6} {:>5} {:>9} {:>10} STATUS",
        "#", "START (UTC)", "PROMPT / REPLY", "TOOLS", "TRACES", "CALLS", "TOKENS", "COST"
    );
    let tokens = |t: &Value| {
        t["usage"]["input_tokens"].as_u64().unwrap_or(0)
            + t["usage"]["output_tokens"].as_u64().unwrap_or(0)
    };
    let cost = crate::read::cost;
    for (n, t) in turns.iter().enumerate() {
        let start: String = t["start_time"]
            .as_str()
            .unwrap_or("")
            .replace('T', " ")
            .chars()
            .take(19)
            .collect();
        let tools = t["tools"].as_array().map_or_default(|a| {
            a.iter()
                .map(|x| {
                    let name = x["name"].as_str().unwrap_or("");
                    match x["count"].as_u64() {
                        Some(c) if c > 1 => format!("{name} x{c}"),
                        _ => name.to_owned(),
                    }
                })
                .collect::<Vec<_>>()
                .join(", ")
        });
        let _ = writeln!(
            out,
            "{:>3} {:<20} {:<48} {:<28} {:>6} {:>5} {:>9} {:>10} {}",
            n + 1,
            start,
            one_line(&prompt_shown(t), 48),
            one_line(&tools, 28),
            t["trace_count"],
            t["llm_call_count"].as_u64().unwrap_or(0),
            tokens(t),
            cost(t),
            t["status"].as_str().unwrap_or("")
        );
        if let Some(r) = t["reply"].as_str().filter(|r| !r.is_empty()) {
            let _ = writeln!(out, "{:>3} {:<20} {}", "", "", one_line(r, 48));
        }
    }
    let _ = writeln!(
        out,
        "\nTotal: {} traces, {} calls, {} tokens, {}{}",
        total["trace_count"],
        total["llm_call_count"],
        tokens(total),
        cost(total),
        total["note"]
            .as_str()
            .map_or_else(String::new, |n| format!(". {n}"))
    );
    out
}

/// `sessions turns`.
pub(crate) fn run(args: &Map<String, Value>, ctx: &Ctx<'_>) -> Result<Output, Failure> {
    let id = args
        .get("session_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let s = read_session(id, ctx)?;
    let list = turns(&s);
    let sum = |k: &str| -> u64 { list.iter().map(|t| t[k].as_u64().unwrap_or(0)).sum() };
    let used = |k: &str| -> u64 {
        list.iter()
            .map(|t| t["usage"][k].as_u64().unwrap_or(0))
            .sum()
    };
    let shared = sum("trace_count") > s.traces.len() as u64;
    let note = [
        (list.len() > 1).then_some("Duration adds up the turns, without the time between them."),
        shared.then_some("A trace that is part of several turns counts once."),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" ");
    let (input, output) = (used("input_tokens"), used("output_tokens"));
    let incomplete = list.iter().any(|t| t["pricing_incomplete"] == true);
    let known = sum("cost_call_count") > sum("unpriced_count")
        || !incomplete
        || list
            .iter()
            .any(|t| t["cost_usd"].as_f64().is_some_and(|c| c > 0.0));
    let total = json!({
        "cost_call_count":sum("cost_call_count"),"unpriced_count":sum("unpriced_count"),
        "trace_count": s.traces.len(),
        "llm_call_count": sum("llm_call_count"),
        "duration_ms": list.iter().map(|t| t["duration_ms"].as_f64().unwrap_or(0.0)).sum::<f64>(),
        "cost_usd": known.then(||list.iter().filter_map(|t| t["cost_usd"].as_f64()).sum::<f64>()),
        "pricing_incomplete":incomplete,
        "usage": { "input_tokens": input, "output_tokens": output, "total_tokens": input + output },
        "note": if note.is_empty() { Value::Null } else { json!(note) },
    });
    let human = table(id, &list, &total);
    let value = json!({
        "session_id": id,
        "session": s.summary,
        "turns": list,
        "total": total,
    });
    let mut output = Output {
        human,
        machine: value.to_string(),
        json: Some(value),
        untrusted: true,
        ..Output::default()
    };
    let max = args
        .get("max_bytes")
        .and_then(Value::as_i64)
        .map(|m| usize::try_from(m.max(1)).unwrap_or(1))
        .or((ctx.surface == crate::Surface::Mcp).then_some(crate::read::MCP_DEFAULT_BYTES))
        .map(|m| m.min(crate::read::MCP_MAX_BYTES));
    if let Some(max) = max
        && output.machine.len() > max
    {
        let (slice, _) = part(&output.machine, 0, Some(max));
        let end = slice.len();
        output.machine.truncate(end);
        output.meta.insert("truncated".into(), json!(true));
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(trace: &str, start: u64, extra: &Value) -> Value {
        let mut v = json!({
            "trace_id": trace, "span_id": "s", "name": "span", "kind": "llm", "status": "ok",
            "start_unix_nano": start.to_string(), "end_unix_nano": (start + 1_000_000).to_string(),
        });
        for (k, x) in extra.as_object().unwrap() {
            v[k] = x.clone();
        }
        v
    }

    fn session(spans: &[Value], content: &[Value], traces: &[&str]) -> Session {
        Session {
            summary: Value::Null,
            traces: traces
                .iter()
                .map(|t| json!({"trace_id": t, "name": format!("trace {t}"), "start_time": "2026-12-01T00:00:00Z"}))
                .collect(),
            spans: spans.iter().map(|s| span_of(s, content)).collect(),
        }
    }

    #[test]
    fn traces_with_one_prompt_id_are_one_turn_and_loose_log_events_join_by_time() {
        let content = vec![
            json!({"role": "user", "parts": [{"type": "text", "text": "fix the bug"}]}),
            json!({"role": "assistant", "parts": [{"type": "text", "text": "done"}]}),
            json!({"name": "Bash", "parts": []}),
        ];
        let spans = vec![
            span(
                "a",
                1_000,
                &json!({"metadata": {"correlation": {"prompt_id": "p1"}}, "input": [0], "output": [1],
                "usage": {"role": "billable", "input_tokens": 10, "output_tokens": 5}, "cost_usd": 0.5}),
            ),
            span(
                "b",
                2_000,
                &json!({"metadata": {"correlation": {"prompt_id": "p1"}, "attributes": {"call_id": "c1"}}, "kind": "tool", "tool_call": 2}),
            ),
            span(
                "b",
                2_500,
                &json!({"metadata": {"correlation": {"prompt_id": "p1"}, "attributes": {"call_id": "c1"}}, "kind": "tool", "name": "Bash", "tool_call": null}),
            ),
            span(
                "c",
                9_000_000_000,
                &json!({"metadata": {"correlation": {"prompt_id": "p2"}, "attributes": {"prompt": "second"}}, "status": "error"}),
            ),
            // Only log events, no id: joins the turn that started by its end.
            span(
                "d",
                3_000,
                &json!({"flags": ["from_log"], "usage": {"role": "billable", "input_tokens": 1, "output_tokens": 1}, "cost_usd": 0.25}),
            ),
        ];
        let s = session(&spans, &content, &["a", "b", "c", "d"]);
        let t = turns(&s);
        assert_eq!(t.len(), 2, "{t:?}");
        assert_eq!(t[0]["prompt"], "fix the bug");
        assert_eq!(t[0]["reply"], "done");
        assert_eq!(t[0]["tools"], json!([{"name": "Bash", "count": 1}]));
        assert_eq!(t[0]["trace_count"], 3);
        assert_eq!(t[0]["usage"]["input_tokens"], 11);
        assert!((t[0]["cost_usd"].as_f64().unwrap() - 0.75).abs() < 1e-9);
        assert_eq!(t[1]["prompt"], "second");
        // A single trace keeps its own totals.
        assert_eq!(t[1]["trace_id"], "c");
        assert!(prompt_shown(&json!({"prompt": "[REDACTED]"})).contains("Codex"));
        assert!(prompt_shown(&json!({"prompt": "", "name": "x"})).contains("(x)"));
    }

    #[test]
    fn values_are_shown_like_the_web_ui() {
        assert_eq!(pretty(&json!("{\"a\":1}")), "{\n  \"a\": 1\n}");
        assert_eq!(pretty(&json!("plain")), "plain");
        assert_eq!(message_text(&json!({"value": "v"})), "v");
        assert_eq!(
            message_text(
                &json!({"parts": [{"type": "text", "text": "a"}, {"type": "tool_call"}, {"type": "text", "text": "b"}]})
            ),
            "a\nb"
        );
    }
}
