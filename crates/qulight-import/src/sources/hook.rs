//! Saved hook payloads: what an agent passed to its hooks, kept in files and replayed
//! through the same parsing and span building as `qulight hook`.
//!
//! Accepted shapes, one record per line (`.jsonl`) or per file (`.json`, an object or an
//! array of objects):
//! - the payload itself, as the agent wrote it to stdin (Cline's `hooks.jsonl` is this);
//! - an envelope `{"agent": "codex", "event": "Stop", "time": ..., "payload": {...}}`, for
//!   payloads that carry neither their event name nor a time.
//!
//! The agent is `--agent`, else the envelope's, else guessed from the payload keys. The time
//! is the envelope's, else the payload's (`timestamp`, `time_ms`, `ts`); records without
//! one are placed one millisecond after the record before (or before the next timed one).
//! A file with no times at all is placed at its modification time at the first import,
//! kept in the ledger so later runs give the same times.

use std::collections::{BTreeMap, HashMap};

use qulight_hook::Agent;
use qulight_hook::replay::{Replay, detect_agent};
use serde_json::Value;

use crate::build::{self, Batch, Ctx, Unit};

/// One saved record.
#[derive(Debug)]
pub(crate) struct Record {
    pub(crate) agent: Option<Agent>,
    pub(crate) event: Option<String>,
    pub(crate) time: Option<u64>,
    pub(crate) payload: Value,
    /// Stable text of the record, for its ledger key.
    pub(crate) canonical: String,
}

/// Reads a record from a JSON value. Returns `None` for values that are not objects.
pub(crate) fn record(v: Value) -> Option<Record> {
    let obj = v.as_object()?;
    let canonical = v.to_string();
    let is_envelope = obj.get("payload").is_some_and(Value::is_object)
        && !obj.contains_key("hook_event_name")
        && !obj.contains_key("session_id");
    if is_envelope {
        let get = |k: &str| obj.get(k).and_then(Value::as_str).map(str::to_owned);
        let time = ["time", "timestamp", "time_ms", "ts"]
            .iter()
            .find_map(|k| obj.get(*k).and_then(crate::time::from_json));
        let agent = get("agent").as_deref().and_then(Agent::from_arg);
        let event = get("event").or_else(|| get("hook_event_name"));
        let payload = obj.get("payload").cloned().unwrap_or(Value::Null);
        let time = time.or_else(|| payload_time(&payload));
        return Some(Record {
            agent,
            event,
            time,
            payload,
            canonical,
        });
    }
    Some(Record {
        agent: None,
        event: None,
        time: payload_time(&v),
        payload: v,
        canonical,
    })
}

fn payload_time(v: &Value) -> Option<u64> {
    ["timestamp", "time_ms", "ts"]
        .iter()
        .find_map(|k| v.get(*k).and_then(crate::time::from_json))
}

/// Fills in missing times: one millisecond after the record before, or before the next
/// timed record; with no times at all, from `base` (called with the first record's text).
fn fill_times(records: &[Record], base: &mut dyn FnMut(&str) -> u64) -> Vec<u64> {
    let ms = crate::time::ms(1);
    let first_known = records.iter().position(|r| r.time.is_some());
    let mut times = Vec::with_capacity(records.len());
    let start = match first_known {
        Some(j) => records[j].time.unwrap_or(0).saturating_sub(ms * j as u64),
        None => records.first().map_or(0, |r| base(&r.canonical)),
    };
    let mut last: Option<u64> = None;
    for (i, r) in records.iter().enumerate() {
        let t = r.time.unwrap_or_else(|| match last {
            Some(l) => l + ms,
            None => start + ms * i as u64,
        });
        times.push(t);
        last = Some(t);
    }
    times
}

/// Replays the records in order. Returns one batch per agent.
pub(crate) fn import(
    records: Vec<Record>,
    forced: Option<Agent>,
    ctx: &Ctx,
    base: &mut dyn FnMut(&str) -> u64,
) -> Vec<Batch> {
    let times = fill_times(&records, base);
    let mut replay = Replay::new(ctx.capture_content, ctx.max_content_bytes);
    let mut batches: BTreeMap<&'static str, Batch> = BTreeMap::new();
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut sticky: Option<Agent> = None;
    for (record, time) in records.into_iter().zip(times) {
        let agent = forced
            .or(record.agent)
            .or_else(|| {
                detect_agent(&record.payload)
                    .filter(|a| *a != Agent::ClaudeCode || sticky.is_none())
            })
            .or(sticky)
            .unwrap_or(Agent::ClaudeCode);
        sticky = Some(agent);
        let n = seen.entry(record.canonical.clone()).or_insert(0);
        *n += 1;
        let item = format!(
            "line:{}:{n}",
            qulight_hook::otlp::trace_id(&[&record.canonical])
        );
        let out = replay.apply(agent, record.event.as_deref(), record.payload, time);
        let batch = batches.entry(agent.id()).or_insert_with(|| Batch {
            resource: build::resource(agent.service_name(), &format!("hook-{}", agent.id()), false),
            ..Batch::default()
        });
        if batch.resource.get("service.version").is_none() {
            batch
                .resource
                .str("service.version", out.agent_version.as_deref());
        }
        let session = out.session_id.unwrap_or_else(|| "unknown".to_owned());
        batch.units.push(Unit {
            key: format!("hook|{}|{session}|{item}", agent.id()),
            spans: out.spans,
            logs: vec![out.log],
        });
    }
    batches.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rec(v: Value) -> Record {
        record(v).unwrap_or_else(|| unreachable!())
    }

    #[test]
    fn envelopes_and_times() {
        let r = rec(
            json!({"agent": "codex", "event": "Stop", "time": 1_764_849_600_000_u64, "payload": {"x": 1}}),
        );
        assert_eq!(r.agent, Some(Agent::Codex));
        assert_eq!(r.event.as_deref(), Some("Stop"));
        assert_eq!(r.time, Some(1_764_849_600_000_000_000));
        let plain = rec(json!({"session_id": "s", "hook_event_name": "Stop", "payload": {}}));
        assert!(
            plain.agent.is_none(),
            "a payload with its own keys is not an envelope"
        );
    }

    #[test]
    fn missing_times_are_filled_in_order() {
        let ms = 1_000_000;
        let records = vec![
            rec(json!({"a": 1})),
            rec(json!({"a": 2, "timestamp": "2025-12-04T12:00:00Z"})),
            rec(json!({"a": 3})),
        ];
        let base_t = 1_764_849_600_000 * ms;
        let times = fill_times(&records, &mut |_| unreachable!());
        assert_eq!(times, vec![base_t - ms, base_t, base_t + ms]);
        let untimed = vec![rec(json!({"a": 1})), rec(json!({"a": 2}))];
        let times = fill_times(&untimed, &mut |_| 7_000 * ms);
        assert_eq!(times, vec![7_000 * ms, 7_001 * ms]);
    }
}
