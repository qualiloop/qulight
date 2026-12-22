//! A Langfuse-compatible subset of the public read API: a trace with its observations
//! and a session with its traces, by id, in the shapes Langfuse clients parse. Spans map
//! to observations (`GENERATION` for model calls and embeddings, `EVENT` for events,
//! `SPAN` for the rest); a trace's input and output come from its root span, else its
//! first and last model call.

use std::collections::HashMap;

use qulight_store::SpanRecord;
use qulight_store::record::to_hex;
use serde_json::{Value as Json, json};

use crate::params::format_time;
use crate::query::{Meta, TraceSummary, round_usd};
use crate::view::{Gathered, clean_item, item_tag};

#[allow(
    clippy::cast_precision_loss,
    reason = "durations are far below 2^52 ns"
)]
fn secs(ns: u64) -> f64 {
    ns as f64 / 1e9
}

/// A message in the chat shape (`role`, `content`): text parts joined, other parts kept.
fn chat_message(v: &Json) -> Json {
    let role = v.get("role").cloned().unwrap_or(json!("user"));
    let parts = v
        .get("parts")
        .and_then(Json::as_array)
        .cloned()
        .unwrap_or_default();
    let all_text = parts
        .iter()
        .all(|p| p.get("type").and_then(Json::as_str) == Some("text"));
    let content = if all_text {
        json!(
            parts
                .iter()
                .filter_map(|p| p.get("text").and_then(Json::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        )
    } else {
        Json::Array(parts)
    };
    let mut m = json!({"role": role, "content": content});
    if let (Some(n), Json::Object(o)) = (v.get("name").filter(|n| !n.is_null()), &mut m) {
        o.insert("name".into(), n.clone());
    }
    m
}

/// Input and output of one span in Langfuse form.
fn io_of(g: &Gathered, refs: &[u32]) -> (Json, Json) {
    let mut input = Vec::new();
    let mut output = Vec::new();
    let mut in_value = Json::Null;
    let mut out_value = Json::Null;
    let mut tool = Json::Null;
    for &i in refs {
        let Some(b) = g.items.get(i as usize) else {
            continue;
        };
        let v = clean_item(b);
        match item_tag(b) {
            "system" => {
                input.push(json!({"role": "system", "content": chat_message(&v)["content"]}));
            }
            "in" => input.push(chat_message(&v)),
            "out" => output.push(chat_message(&v)),
            "input_value" => in_value = v.get("value").cloned().unwrap_or(Json::Null),
            "output_value" => out_value = v.get("value").cloned().unwrap_or(Json::Null),
            "tool" => tool = v,
            _ => {}
        }
    }
    let input = if !input.is_empty() {
        Json::Array(input)
    } else if !in_value.is_null() {
        in_value
    } else {
        tool.get("arguments").cloned().unwrap_or(Json::Null)
    };
    let output = match output.len() {
        0 if !out_value.is_null() => out_value,
        0 => tool.get("result").cloned().unwrap_or(Json::Null),
        1 => output.swap_remove(0),
        _ => Json::Array(output),
    };
    (input, output)
}

fn observation(g: &Gathered, r: &SpanRecord, refs: &[u32]) -> Json {
    let ty = match r.kind.as_str() {
        "llm" | "embedding" => "GENERATION",
        "event" => "EVENT",
        _ => "SPAN",
    };
    let (input, output) = io_of(g, refs);
    let meta: Json = serde_json::from_str(&r.attrs).unwrap_or_else(|_| json!({}));
    let t = r.tokens;
    json!({
        "id": to_hex(&r.span_id),
        "traceId": to_hex(&r.trace_id),
        "type": ty,
        "name": r.name,
        "startTime": format_time(r.start),
        "endTime": format_time(r.end),
        "completionStartTime": null,
        "model": if r.model.is_empty() { Json::Null } else { json!(r.model) },
        "modelParameters": {},
        "input": input,
        "output": output,
        "metadata": meta,
        "level": if r.status == 2 { "ERROR" } else { "DEFAULT" },
        "statusMessage": meta.get("status_message").cloned().unwrap_or(Json::Null),
        "parentObservationId": if r.parent_id == [0; 8] { Json::Null } else { json!(to_hex(&r.parent_id)) },
        "version": null,
        "promptId": null,
        "environment": "default",
        "usage": {"input": t[0], "output": t[1], "total": t[0].saturating_add(t[1]), "unit": "TOKENS"},
        "usageDetails": {"input": t[0], "output": t[1], "total": t[0].saturating_add(t[1]), "cache_read_input_tokens": t[2], "cache_creation_input_tokens": t[3], "reasoning_tokens": t[4]},
        "costDetails": if r.cost_known() { json!({"total": round_usd(r.cost)}) } else { json!({}) },
        "promptTokens": t[0],
        "completionTokens": t[1],
        "totalTokens": t[0].saturating_add(t[1]),
        "calculatedTotalCost": if r.cost_known() { json!(round_usd(r.cost)) } else { Json::Null },
        "totalCost": if r.cost_known() { json!(round_usd(r.cost)) } else { Json::Null },
        "latency": secs(r.end.saturating_sub(r.start)),
    })
}

/// The spans a trace's input and output come from: the root span's, else the first and
/// last model call's.
fn head_spans(g: &Gathered, spans: &[usize]) -> Option<(usize, usize)> {
    if let Some(r) = spans
        .iter()
        .copied()
        .find(|&i| g.spans[i].0.parent_id == [0; 8] && !g.spans[i].1.is_empty())
    {
        return Some((r, r));
    }
    let mut llm = spans
        .iter()
        .copied()
        .filter(|&i| g.spans[i].0.kind == "llm");
    let first = llm.next()?;
    Some((first, llm.next_back().unwrap_or(first)))
}

/// Bytes a trace head writes of its input and output (counted in full for both spans).
fn head_bytes(g: &Gathered, spans: &[usize]) -> usize {
    match head_spans(g, spans) {
        Some((a, b)) if a == b => g.written_bytes(&g.spans[a].1),
        Some((a, b)) => g
            .written_bytes(&g.spans[a].1)
            .saturating_add(g.written_bytes(&g.spans[b].1)),
        None => 0,
    }
}

/// Bytes counted per trace head besides its input and output.
const HEAD_BYTES: usize = 512;

/// Refuses a trace view over the bound: each observation writes its content in full (a
/// trace of N calls that each send the history so far writes about N^2 / 2 messages), and
/// the trace writes its input and output again.
///
/// # Errors
///
/// When the answer would pass the bound.
pub fn check_trace(g: &Gathered) -> qulight_store::Result<()> {
    let all: Vec<usize> = (0..g.spans.len()).collect();
    let mut bytes = g
        .meta_bytes()
        .saturating_add(HEAD_BYTES + head_bytes(g, &all));
    for (_, refs) in &g.spans {
        bytes = bytes.saturating_add(g.written_bytes(refs));
        if bytes > g.limit() {
            return Err(g.too_large());
        }
    }
    if bytes > g.limit() {
        return Err(g.too_large());
    }
    Ok(())
}

/// Refuses a session view over the bound: each trace writes its input and output in full.
///
/// # Errors
///
/// When the answer would pass the bound.
pub fn check_session(g: &Gathered) -> qulight_store::Result<()> {
    let mut bytes = 0usize;
    for (_, spans) in by_trace(g) {
        bytes = bytes.saturating_add(HEAD_BYTES + head_bytes(g, &spans));
        if bytes > g.limit() {
            return Err(g.too_large());
        }
    }
    Ok(())
}

/// A trace without observations (session listing form).
fn trace_head(g: &Gathered, id: [u8; 16], spans: &[usize]) -> Json {
    let mut s = TraceSummary::default();
    for &i in spans {
        let r = &g.spans[i].0;
        s.add(r, &Meta::of(r));
    }
    let (input, output) = match head_spans(g, spans) {
        Some((a, b)) if a == b => io_of(g, &g.spans[a].1),
        Some((a, b)) => (io_of(g, &g.spans[a].1).0, io_of(g, &g.spans[b].1).1),
        None => (Json::Null, Json::Null),
    };
    let user = s.totals.users.list().first().cloned();
    json!({
        "id": to_hex(&id),
        "timestamp": format_time(s.totals.start),
        "name": s.name,
        "input": input,
        "output": output,
        "sessionId": if s.session.is_empty() { Json::Null } else { json!(s.session) },
        "release": null,
        "version": null,
        "userId": user,
        "metadata": {"models": s.totals.models.list(), "sources": s.totals.sources.list(), "services": s.totals.services.list()},
        "tags": [],
        "public": false,
        "environment": "default",
        "htmlPath": "",
        "latency": secs(s.totals.end.saturating_sub(s.totals.start)),
        "totalCost": round_usd(s.totals.cost),
    })
}

fn by_trace(g: &Gathered) -> Vec<([u8; 16], Vec<usize>)> {
    let mut order: Vec<[u8; 16]> = Vec::new();
    let mut map: HashMap<[u8; 16], Vec<usize>> = HashMap::new();
    for (i, (r, _)) in g.spans.iter().enumerate() {
        map.entry(r.trace_id)
            .or_insert_with(|| {
                order.push(r.trace_id);
                Vec::new()
            })
            .push(i);
    }
    order
        .into_iter()
        .map(|id| {
            let v = map.remove(&id).unwrap_or_default();
            (id, v)
        })
        .collect()
}

/// `GET /api/public/traces/{traceId}`.
#[must_use]
pub fn trace(g: &Gathered, id: [u8; 16]) -> Json {
    let all: Vec<usize> = (0..g.spans.len()).collect();
    let mut t = trace_head(g, id, &all);
    if let Json::Object(o) = &mut t {
        o.insert(
            "observations".into(),
            Json::Array(
                g.spans
                    .iter()
                    .map(|(r, refs)| observation(g, r, refs))
                    .collect(),
            ),
        );
        o.insert("scores".into(), json!([]));
    }
    t
}

/// `GET /api/public/sessions/{sessionId}`.
#[must_use]
pub fn session(g: &Gathered, id: &str, project: &str) -> Json {
    let traces: Vec<Json> = by_trace(g)
        .into_iter()
        .map(|(tid, spans)| trace_head(g, tid, &spans))
        .collect();
    let created = g.spans.first().map_or(0, |(r, _)| r.start);
    json!({
        "id": id,
        "createdAt": format_time(created),
        "projectId": project,
        "environment": "default",
        "traces": traces,
    })
}
