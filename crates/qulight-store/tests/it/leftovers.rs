//! Data correctness at the edges: spans that share an id, a log replayed at start, spans
//! without a start or end time or from the future, retention of data not flushed yet,
//! unknown prices, the doubled tool result rule across requests, and dictionaries of
//! damaged files.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::cast_possible_truncation,
    clippy::many_single_char_names,
    reason = "test code fails loudly and uses small numbers"
)]

use crate::common;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use common::{T0, config, open_wal, payload, write_log};
use qulight_store::day::NS_PER_DAY;
use qulight_store::fault::Faults;
use qulight_store::record::{
    FLAG_FRAGMENT, FLAG_NO_END, FLAG_NO_START, FLAG_START_CLAMPED, canonical, hex_id,
};
use qulight_store::{Engine, SpanRecord, SpanStore};
use serde_json::{Value as Json, json};

const TRACE: &str = "0af7651916cd43dd8448eb211c80319c";

/// One OTLP/JSON span.
fn span(id: &str, parent: Option<&str>, name: &str, start: u64, end: u64, extra: &[Json]) -> Json {
    let mut attrs = vec![json!({"key": "app.tag", "value": {"stringValue": name}})];
    attrs.extend(extra.iter().cloned());
    let mut s = json!({
        "traceId": TRACE,
        "spanId": id,
        "name": name,
        "kind": 1,
        "startTimeUnixNano": start.to_string(),
        "endTimeUnixNano": end.to_string(),
        "attributes": attrs,
    });
    if let Some(p) = parent {
        s["parentSpanId"] = json!(p);
    }
    s
}

fn body(spans: &[Json]) -> String {
    json!({"resourceSpans": [{
        "resource": {"attributes": [{"key": "service.name", "value": {"stringValue": "agent"}}]},
        "scopeSpans": [{"scope": {"name": "test"}, "spans": spans}],
    }]})
    .to_string()
}

fn trace_of(engine: &Engine) -> Vec<SpanRecord> {
    let mut out = Vec::new();
    engine
        .trace(1, &hex_id(TRACE), &mut |r| {
            out.push(r);
            Ok(())
        })
        .unwrap();
    out
}

fn events(r: &SpanRecord) -> Vec<Json> {
    let a: Json = serde_json::from_str(&r.attrs).unwrap();
    a.get("events")
        .and_then(Json::as_array)
        .cloned()
        .unwrap_or_default()
}

fn same_id_events(r: &SpanRecord) -> Vec<Json> {
    events(r)
        .into_iter()
        .filter(|e| e["name"] == qulight_normalise::SAME_ID_EVENT)
        .collect()
}

const DAY: u64 = T0 + 3 * NS_PER_DAY;

#[test]
fn two_spans_with_one_id_in_one_request_are_kept_as_one_with_an_event() {
    let dir = tempfile::tempdir().unwrap();
    let wal = open_wal(&dir.path().join("wal"));
    let s = DAY + 1_000;
    let a = span("b7ad6b7169203331", None, "workflow", s, s + 10, &[]);
    let b = span(
        "b7ad6b7169203331",
        Some("00f067aa0ba902b7"),
        "agent",
        s + 1,
        s + 9,
        &[],
    );
    write_log(&wal, &[payload(1, s, &body(&[a, b]))]);
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    engine.seal_all().unwrap();
    let got = trace_of(&engine);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].name, "agent", "the span that ended first wins");
    let ev = same_id_events(&got[0]);
    assert_eq!(ev.len(), 1, "{}", got[0].attrs);
    assert_eq!(ev[0]["attributes"]["name"], "workflow");
    assert_eq!(ev[0]["attributes"]["app.tag"], "workflow");
    assert_eq!(engine.stats().same_id_spans, 1);
}

#[test]
fn two_spans_with_one_id_in_two_requests_are_counted_at_the_seal() {
    let dir = tempfile::tempdir().unwrap();
    let wal = open_wal(&dir.path().join("wal"));
    let s = DAY + 1_000;
    let a = span("b7ad6b7169203331", None, "workflow", s, s + 10, &[]);
    let b = span(
        "b7ad6b7169203331",
        Some("00f067aa0ba902b7"),
        "agent",
        s + 1,
        s + 9,
        &[],
    );
    write_log(
        &wal,
        &[payload(1, s, &body(&[a])), payload(1, s, &body(&[b]))],
    );
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    // Before the seal, a lookup merges the two the same way.
    let got = trace_of(&engine);
    assert_eq!(got.len(), 1);
    assert_eq!(same_id_events(&got[0]).len(), 1);
    engine.seal_all().unwrap();
    let got = trace_of(&engine);
    assert_eq!(got.len(), 1);
    assert_eq!(same_id_events(&got[0]).len(), 1, "{}", got[0].attrs);
    assert_eq!(engine.stats().same_id_spans, 1);
}

#[test]
fn a_span_sent_again_is_not_doubled() {
    let dir = tempfile::tempdir().unwrap();
    let wal = open_wal(&dir.path().join("wal"));
    let s = DAY + 1_000;
    let mut a = span("b7ad6b7169203331", None, "chat", s, s + 10, &[]);
    a["events"] = json!([{"name": "retry", "timeUnixNano": (s + 2).to_string()}]);
    let p = payload(1, s, &body(&[a]));
    write_log(&wal, &[p.clone(), p]);
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    engine.seal_all().unwrap();
    let got = trace_of(&engine);
    assert_eq!(got.len(), 1);
    assert_eq!(events(&got[0]).len(), 1, "{}", got[0].attrs);
    assert_eq!(engine.stats().same_id_spans, 0);
}

#[test]
fn records_in_the_log_at_open_are_not_told_to_the_observer() {
    let dir = tempfile::tempdir().unwrap();
    let wal = open_wal(&dir.path().join("wal"));
    let s = DAY + 1_000;
    write_log(
        &wal,
        &[payload(
            1,
            s,
            &body(&[span("1111111111111111", None, "old", s, s + 5, &[])]),
        )],
    );
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    let told = Arc::new(Mutex::new(Vec::new()));
    let t = Arc::clone(&told);
    engine.set_observer(Some(Arc::new(move |_, r: &SpanRecord| {
        t.lock().unwrap().push(r.name.clone());
    })));
    engine.tick().unwrap();
    assert!(told.lock().unwrap().is_empty());
    write_log(
        &wal,
        &[payload(
            1,
            s,
            &body(&[span("2222222222222222", None, "new", s, s + 5, &[])]),
        )],
    );
    engine.tick().unwrap();
    assert_eq!(*told.lock().unwrap(), vec!["new".to_owned()]);
    assert_eq!(trace_of(&engine).len(), 2);
}

#[test]
fn spans_without_start_or_end_time_or_from_the_future_are_kept_findable() {
    let dir = tempfile::tempdir().unwrap();
    let wal = open_wal(&dir.path().join("wal"));
    let received = DAY + 7_000_000_000;
    write_log(
        &wal,
        &[payload(
            1,
            received,
            &body(&[
                span("1111111111111111", None, "no start", 0, 0, &[]),
                span(
                    "2222222222222222",
                    None,
                    "no start, an end",
                    0,
                    received - 5,
                    &[],
                ),
                span(
                    "3333333333333333",
                    None,
                    "future",
                    received + 3 * NS_PER_DAY,
                    received + 3 * NS_PER_DAY + 40,
                    &[],
                ),
                span("4444444444444444", None, "no end", received - 9, 0, &[]),
            ]),
        )],
    );
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    for sealed in [false, true] {
        if sealed {
            engine.seal_all().unwrap();
        }
        let got = trace_of(&engine);
        let by = |n: &str| got.iter().find(|r| r.name == n).unwrap().clone();
        let a = by("no start");
        assert_eq!(
            (a.start, a.flags & FLAG_NO_START),
            (received, FLAG_NO_START)
        );
        assert_ne!(a.flags & FLAG_NO_END, 0);
        let b = by("no start, an end");
        assert_eq!((b.start, b.end), (received - 5, received - 5));
        assert_ne!(b.flags & FLAG_NO_START, 0);
        let c = by("future");
        assert_eq!((c.start, c.end), (received, received + 40));
        assert_ne!(c.flags & FLAG_START_CLAMPED, 0);
        let meta: Json = serde_json::from_str(&c.attrs).unwrap();
        assert_eq!(
            meta["sent_start_unix_nano"],
            (received + 3 * NS_PER_DAY).to_string()
        );
        let d = by("no end");
        assert_eq!(d.flags & (FLAG_NO_END | FLAG_NO_START), FLAG_NO_END);
        // All on the day they were received, where a list of that day finds them.
        let day = (received / NS_PER_DAY) as u32;
        let mut n = 0;
        engine
            .scan_day(1, day, &|_| true, false, &mut |_| {
                n += 1;
                Ok(())
            })
            .unwrap();
        assert_eq!(n, 4, "sealed {sealed}");
    }
}

#[test]
fn a_late_record_with_the_start_fills_in_a_span_stored_without_one() {
    let dir = tempfile::tempdir().unwrap();
    let wal = open_wal(&dir.path().join("wal"));
    let received = DAY + 7_000_000_000;
    let a = span("1111111111111111", None, "chat", 0, 0, &[]);
    let b = span(
        "1111111111111111",
        None,
        "chat",
        received - 50,
        received - 10,
        &[],
    );
    write_log(
        &wal,
        &[
            payload(1, received, &body(&[a])),
            payload(1, received, &body(&[b])),
        ],
    );
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    engine.seal_all().unwrap();
    let got = trace_of(&engine);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!((got[0].start, got[0].end), (received - 50, received - 10));
    assert_eq!(got[0].flags & (FLAG_NO_START | FLAG_NO_END), 0);
}

#[test]
fn retention_covers_spans_not_flushed_yet() {
    let dir = tempfile::tempdir().unwrap();
    let clock = Arc::new(AtomicU64::new(T0 + 10 * NS_PER_DAY));
    let wal = open_wal(&dir.path().join("wal"));
    let old = T0 + 5 * NS_PER_DAY;
    let mid = T0 + 8 * NS_PER_DAY + 1_000;
    write_log(
        &wal,
        &[
            payload(
                1,
                old,
                &body(&[span("1111111111111111", None, "old", old, old + 5, &[])]),
            ),
            payload(
                1,
                mid,
                &body(&[span("2222222222222222", None, "mid", mid, mid + 5, &[])]),
            ),
        ],
    );
    let mut cfg = config(dir.path(), Faults::none());
    let c = Arc::clone(&clock);
    cfg.clock = Arc::new(move || c.load(Ordering::SeqCst));
    cfg.retention_days = 2;
    let (engine, _) = Engine::open(cfg).unwrap();
    // Five days old with two kept: never taken in.
    let names: Vec<String> = trace_of(&engine).into_iter().map(|r| r.name).collect();
    assert_eq!(names, vec!["mid".to_owned()]);
    assert_eq!(engine.stats().spans_past_retention, 1);
    assert_eq!(engine.storage_report().spans_past_retention, 1);
    // A day that passes retention while its spans wait in the buffer goes with them.
    clock.store(T0 + 11 * NS_PER_DAY, Ordering::SeqCst);
    engine.apply_retention().unwrap();
    assert_eq!(trace_of(&engine).len(), 0);
    engine.flush().unwrap();
    assert_eq!(trace_of(&engine).len(), 0);
    assert_eq!(engine.stats().buffer_bytes, 0);
}

#[test]
fn a_span_without_a_price_has_an_unknown_cost() {
    let dir = tempfile::tempdir().unwrap();
    let wal = open_wal(&dir.path().join("wal"));
    let s = DAY + 1_000;
    let tokens = [
        json!({"key": "gen_ai.operation.name", "value": {"stringValue": "chat"}}),
        json!({"key": "gen_ai.usage.input_tokens", "value": {"intValue": "100"}}),
        json!({"key": "gen_ai.usage.output_tokens", "value": {"intValue": "10"}}),
    ];
    let model = |m: &str| json!({"key": "gen_ai.request.model", "value": {"stringValue": m}});
    let mut priced = tokens.to_vec();
    priced.push(model("gpt-4o"));
    let mut unpriced = tokens.to_vec();
    unpriced.push(model("model-nobody-prices-1"));
    write_log(
        &wal,
        &[payload(
            1,
            s,
            &body(&[
                span("1111111111111111", None, "priced", s, s + 5, &priced),
                span("2222222222222222", None, "unpriced", s, s + 5, &unpriced),
                span("3333333333333333", None, "no usage", s, s + 5, &[]),
            ]),
        )],
    );
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    engine.seal_all().unwrap();
    let got = trace_of(&engine);
    let by = |n: &str| got.iter().find(|r| r.name == n).unwrap().clone();
    assert!(by("priced").cost > 0.0 && by("priced").cost_known());
    assert!(!by("unpriced").cost_known());
    assert_eq!(by("unpriced").cost, 0.0);
    assert!(by("no usage").cost_known());
}

fn item(v: &Json) -> Vec<u8> {
    canonical(v)
}

fn user_with_result(id: &str) -> Vec<u8> {
    item(
        &json!({"t": "in", "role": "user", "name": null, "finish_reason": null,
        "parts": [{"type": "tool_result", "id": id, "response": "42", "is_error": false}]}),
    )
}

fn tool_message(id: &str) -> Vec<u8> {
    item(
        &json!({"t": "in", "role": "tool", "name": null, "finish_reason": null,
        "parts": [{"type": "tool_result", "id": id, "response": "42", "is_error": false}]}),
    )
}

#[test]
fn tool_results_sent_twice_in_two_requests_are_shown_once() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    let s = DAY + 1_000;
    let base = SpanRecord {
        trace_id: hex_id(TRACE),
        span_id: hex_id("1111111111111111"),
        name: "chat".into(),
        kind: "llm".into(),
        start: s,
        end: s + 10,
        attrs: "{}".into(),
        items: vec![user_with_result("call_1")],
        ..SpanRecord::default()
    };
    // The log records of the call come in a later request: a fragment.
    let frag = SpanRecord {
        flags: FLAG_FRAGMENT,
        name: "gen_ai.tool.message".into(),
        items: vec![tool_message("call_1"), tool_message("call_2")],
        ..base.clone()
    };
    engine.append(1, s, vec![base]).unwrap();
    engine.flush().unwrap();
    engine.append(1, s, vec![frag]).unwrap();
    for sealed in [false, true] {
        if sealed {
            engine.seal_all().unwrap();
        }
        let got = trace_of(&engine);
        assert_eq!(got.len(), 1);
        // call_2 is in no user message: kept.
        assert_eq!(
            got[0].items,
            vec![user_with_result("call_1"), tool_message("call_2")],
            "sealed {sealed}"
        );
    }
}

fn other_json(rng: &mut common::Rng, day: u64, n: usize) -> String {
    let spans: Vec<Json> = (0..n)
        .map(|_| {
            let blob: String = (0..600)
                .map(|_| {
                    char::from(b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ{}[]:,"[rng.below(42) as usize])
                })
                .collect();
            let s = T0 + day * NS_PER_DAY + rng.below(NS_PER_DAY / 2);
            json!({
                "traceId": format!("{:016x}{:016x}", rng.next(), rng.next()),
                "spanId": format!("{:016x}", rng.next()),
                "name": "tool", "startTimeUnixNano": s.to_string(), "endTimeUnixNano": (s + 5).to_string(),
                "attributes": [{"key": "input.value", "value": {"stringValue": blob}}]})
        })
        .collect();
    json!({"resourceSpans": [{"resource": {"attributes": []},
        "scopeSpans": [{"scope": {"name": "x"}, "spans": spans}]}]})
    .to_string()
}

#[test]
fn dictionaries_of_damaged_files_are_kept() {
    let dir = tempfile::tempdir().unwrap();
    let wal = open_wal(&dir.path().join("wal"));
    let mut rng = common::Rng(13);
    // Day 0 sealed with the first dictionary, day 2 of other content with a retrained one.
    let day0: Vec<Vec<u8>> = (0..30)
        .map(|i| {
            let b = common::conversation_json(&mut rng, &format!("a{i}"), 0, 3, 0);
            payload(1, T0 + 1, &b)
        })
        .collect();
    write_log(&wal, &day0);
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    engine.seal_all().unwrap();
    let day2: Vec<Vec<u8>> = (0..20)
        .map(|_| payload(1, T0 + 2 * NS_PER_DAY, &other_json(&mut rng, 2, 10)))
        .collect();
    write_log(&wal, &day2);
    engine.seal_all().unwrap();
    assert_eq!(engine.stats().dict_retrains, 1);
    engine.close().unwrap();
    drop(engine);
    let pdir = dir.path().join("store").join("p1");
    let dicts = || {
        std::fs::read_dir(&pdir)
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("dict-")
            })
            .count()
    };
    assert_eq!(dicts(), 2);
    // Day 0's sealed file turned out damaged: the engine renames such a file to
    // `*.damaged` and leaves it for hand recovery, which needs its dictionary.
    let day0_dir = pdir.join(qulight_store::day::folder((T0 / NS_PER_DAY) as u32));
    let mut renamed = 0;
    for e in std::fs::read_dir(&day0_dir).unwrap() {
        let p = e.unwrap().path();
        if p.extension().is_some_and(|x| x == "pls") {
            let mut to = p.as_os_str().to_owned();
            to.push(".damaged");
            std::fs::rename(&p, std::path::PathBuf::from(to)).unwrap();
            renamed += 1;
        }
    }
    assert!(renamed > 0);
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    engine.tick().unwrap();
    assert_eq!((dicts(), engine.stats().dicts_dropped), (2, 0));
    engine.close().unwrap();
    drop(engine);
    // Once the damaged file is gone, so is the dictionary only it used.
    for e in std::fs::read_dir(&day0_dir).unwrap() {
        std::fs::remove_file(e.unwrap().path()).unwrap();
    }
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    engine.tick().unwrap();
    assert_eq!((dicts(), engine.stats().dicts_dropped), (1, 1));
}
