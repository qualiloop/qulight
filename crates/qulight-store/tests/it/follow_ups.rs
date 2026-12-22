//! Fragments merged into their span, large log records split by span, metric points,
//! and dictionaries retrained when compression drifts.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    reason = "test code fails loudly and uses small numbers"
)]

use crate::common;

use common::{
    Rng, T0, check_all, config, conversation_json, open_wal, payload, payload_of, text, write_log,
};
use qulight_store::day::NS_PER_DAY;
use qulight_store::fault::Faults;
use qulight_store::metrics::{COUNTER, HISTOGRAM};
use qulight_store::record::FLAG_FRAGMENT;
use qulight_store::{Engine, MetricPoint, SpanRecord, SpanStore};
use qulight_wal::record::Signal;

const TRACE: &str = "0af7651916cd43dd8448eb211c80319c";
const SPAN: &str = "b7ad6b7169203331";

fn span_json(start: u64) -> String {
    serde_json::json!({"resourceSpans": [{
    "resource": {"attributes": [{"key": "service.name", "value": {"stringValue": "app"}}]},
    "scopeSpans": [{"scope": {"name": "t"}, "spans": [{
        "traceId": TRACE, "spanId": SPAN, "name": "chat m", "kind": 3,
        "startTimeUnixNano": start.to_string(),
        "endTimeUnixNano": (start + 1_000_000_000).to_string(),
        "attributes": [
            {"key": "gen_ai.operation.name", "value": {"stringValue": "chat"}},
            {"key": "gen_ai.request.model", "value": {"stringValue": "m"}},
            {"key": "gen_ai.conversation.id", "value": {"stringValue": "conv"}},
            {"key": "gen_ai.usage.input_tokens", "value": {"intValue": "10"}},
        ]}]}]}]})
    .to_string()
}

/// A content event of the span above, sent as its own log request.
fn details_json(time: u64) -> String {
    let msgs = serde_json::json!([{"role": "user", "parts": [{"type": "text", "content": "hello there"}]}]);
    let out =
        serde_json::json!([{"role": "assistant", "parts": [{"type": "text", "content": "hi"}]}]);
    serde_json::json!({"resourceLogs": [{
    "resource": {"attributes": [{"key": "service.name", "value": {"stringValue": "app"}}]},
    "scopeLogs": [{"scope": {"name": "t"}, "logRecords": [{
        "timeUnixNano": time.to_string(),
        "eventName": "gen_ai.client.inference.operation.details",
        "traceId": TRACE, "spanId": SPAN,
        "attributes": [
            {"key": "gen_ai.operation.name", "value": {"stringValue": "chat"}},
            {"key": "gen_ai.input.messages", "value": {"stringValue": msgs.to_string()}},
            {"key": "gen_ai.output.messages", "value": {"stringValue": out.to_string()}},
        ]}]}]}]})
    .to_string()
}

fn trace_of(engine: &Engine, project: i64) -> Vec<SpanRecord> {
    let mut got = Vec::new();
    let mut id = [0u8; 16];
    id.copy_from_slice(
        &(0..16)
            .map(|i| u8::from_str_radix(&TRACE[2 * i..2 * i + 2], 16).unwrap())
            .collect::<Vec<u8>>(),
    );
    engine
        .trace(project, &id, &mut |r| {
            got.push(r);
            Ok(())
        })
        .unwrap();
    got
}

#[test]
fn fragments_merge_into_their_span_before_and_after_sealing() {
    let dir = tempfile::tempdir().unwrap();
    let wal = open_wal(&dir.path().join("wal"));
    let start = T0 + NS_PER_DAY / 3;
    // The content event comes first, in its own request, then the span.
    let want = write_log(
        &wal,
        &[
            payload_of(Signal::Logs, 1, start, &details_json(start + 900_000_000)),
            payload(1, start, &span_json(start)),
        ],
    );
    assert_eq!(want[&1].len(), 2);
    assert_eq!(
        want[&1]
            .iter()
            .filter(|r| r.flags & FLAG_FRAGMENT != 0)
            .count(),
        1
    );
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    for step in 0..3 {
        let got = trace_of(&engine, 1);
        assert_eq!(got.len(), 1, "step {step}");
        let r = &got[0];
        assert_eq!(r.flags & FLAG_FRAGMENT, 0);
        assert_eq!(r.tokens[0], 10);
        assert_eq!(r.session, "conv");
        assert_eq!(r.items.len(), 2, "messages from the fragment");
        check_all(&engine, &want);
        match step {
            0 => engine.flush().unwrap(),
            _ => {
                engine.seal_all().unwrap();
            }
        }
    }
    engine.close().unwrap();
    drop(engine);
    // Reopened: the sealed day holds one merged row.
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    assert_eq!(trace_of(&engine, 1).len(), 1);
    engine.close().unwrap();
    wal.close();
}

#[test]
fn results_come_in_time_order_across_days_and_files() {
    let dir = tempfile::tempdir().unwrap();
    let wal = open_wal(&dir.path().join("wal"));
    let mut rng = Rng(11);
    // One session over three days, sent newest day first, in several requests.
    let logs: Vec<Vec<u8>> = (0u64..9)
        .map(|i| {
            let day = 2 - i % 3;
            let body = conversation_json(&mut rng, "one", day, 3, 0);
            payload(1, T0 + day * NS_PER_DAY + 1, &body)
        })
        .collect();
    let want = write_log(&wal, &logs);
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    let starts = |e: &Engine| {
        let mut s = Vec::new();
        e.session(1, "one", &mut |r| {
            s.push(r.start);
            Ok(())
        })
        .unwrap();
        s
    };
    for _ in 0..2 {
        let s = starts(&engine);
        assert_eq!(s.len(), 27);
        assert!(s.windows(2).all(|w| w[0] <= w[1]));
        engine.flush().unwrap();
    }
    engine.seal_all().unwrap();
    let s = starts(&engine);
    assert!(s.windows(2).all(|w| w[0] <= w[1]));
    check_all(&engine, &want);
    engine.close().unwrap();
    wal.close();
}

/// One request with many spans: the buffer is flushed between its spans, and a crash
/// after such a flush replays only the spans after it.
#[test]
fn a_large_record_is_split_by_span() {
    let dir = tempfile::tempdir().unwrap();
    let wal = open_wal(&dir.path().join("wal"));
    let mut rng = Rng(12);
    let body = conversation_json(&mut rng, "big", 0, 60, 0);
    let want = write_log(&wal, &[payload(1, T0 + 1, &body)]);
    let mut cfg = config(dir.path(), Faults::none());
    cfg.buffer_bytes = 16 * 1024;
    let (engine, _) = Engine::open(cfg.clone()).unwrap();
    engine.sync().unwrap();
    let st = engine.stats();
    assert!(st.flushes >= 3, "{} flushes", st.flushes);
    // Each flush happens as soon as the cap is reached: at most one span over it.
    assert!(
        st.buffer_bytes < 16 * 1024 + 64 * 1024,
        "{}",
        st.buffer_bytes
    );
    check_all(&engine, &want);
    // Stop without the final flush: the rest of the record comes back from the log.
    drop(engine);
    let (engine, rec) = Engine::open(cfg).unwrap();
    assert!(rec.flush_seq >= 3);
    check_all(&engine, &want);
    engine.flush().unwrap();
    engine.seal_all().unwrap();
    check_all(&engine, &want);
    engine.close().unwrap();
    wal.close();
}

fn metrics_json(day: u64, i: u64) -> String {
    // Later requests carry earlier points, so the store gets them out of time order.
    let t = T0 + day * NS_PER_DAY + 1_000 + 1_000 - i;
    serde_json::json!({"resourceMetrics": [{
        "resource": {"attributes": [
            {"key": "service.name", "value": {"stringValue": "claude-code"}},
            {"key": "session.id", "value": {"stringValue": format!("s{i}")}}]},
        "scopeMetrics": [{"scope": {"name": "com.anthropic.claude_code"}, "metrics": [
            {"name": "claude_code.token.usage", "unit": "tokens", "sum": {"isMonotonic": true, "aggregationTemporality": 1,
              "dataPoints": [{"timeUnixNano": t.to_string(), "asInt": (100 + i).to_string(),
                "attributes": [{"key": "type", "value": {"stringValue": "input"}},
                               {"key": "model", "value": {"stringValue": "claude-x"}}]}]}},
            {"name": "gen_ai.client.operation.duration", "unit": "s", "histogram": {"aggregationTemporality": 2,
              "dataPoints": [{"timeUnixNano": t.to_string(), "count": "4", "sum": 2.5,
                "bucketCounts": ["1", "2", "1"], "explicitBounds": [0.5, 1.0]}]}},
            {"name": "process.runtime.memory", "gauge": {"dataPoints": [{"timeUnixNano": t.to_string(), "asInt": "1"}]}}
        ]}]}]})
    .to_string()
}

fn all_metrics(engine: &Engine, project: i64) -> Vec<MetricPoint> {
    let mut got = Vec::new();
    engine
        .metrics(project, 0, u64::MAX, &mut |p| {
            got.push(p);
            Ok(())
        })
        .unwrap();
    got.sort_by(|a, b| (a.time, &a.name).cmp(&(b.time, &b.name)));
    got
}

#[test]
fn metric_points_are_kept_flushed_sealed_and_reopened() {
    let dir = tempfile::tempdir().unwrap();
    let wal = open_wal(&dir.path().join("wal"));
    let logs: Vec<Vec<u8>> = (0..40)
        .map(|i| {
            payload_of(
                Signal::Metrics,
                3,
                T0 + 2 * NS_PER_DAY,
                &metrics_json(i % 2, i),
            )
        })
        .collect();
    write_log(&wal, &logs);
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    let check = |engine: &Engine| {
        let got = all_metrics(engine, 3);
        assert_eq!(got.len(), 80);
        let c = got
            .iter()
            .find(|p| p.name == "claude_code.token.usage" && p.session == "s7")
            .unwrap();
        assert_eq!(
            (c.kind, c.temporality, c.value.to_bits()),
            (COUNTER, 1, 107f64.to_bits())
        );
        assert_eq!(
            (c.model.as_str(), c.service.as_str()),
            ("claude-x", "claude-code")
        );
        let h = got.iter().find(|p| p.kind == HISTOGRAM).unwrap();
        assert_eq!(
            (h.count, h.buckets.clone(), h.bounds.clone()),
            (4, vec![1, 2, 1], vec![0.5, 1.0])
        );
        // A time window of the second day only.
        let mut n = 0;
        engine
            .metrics(3, T0 + NS_PER_DAY, T0 + 2 * NS_PER_DAY, &mut |_| {
                n += 1;
                Ok(())
            })
            .unwrap();
        assert_eq!(n, 40);
    };
    check(&engine);
    assert_eq!(engine.stats().metric_points, 80);
    assert_eq!(engine.stats().metric_points_dropped, 40);
    engine.flush().unwrap();
    check(&engine);
    assert!(engine.seal_all().unwrap() >= 2);
    check(&engine);
    // Sealed days hand their points out by time.
    let mut times = Vec::new();
    engine
        .metrics(3, 0, u64::MAX, &mut |p| {
            times.push(p.time);
            Ok(())
        })
        .unwrap();
    assert!(times.is_sorted(), "sealed metric points by time");
    // More points after sealing land in a new part and seal again.
    write_log(
        &wal,
        &[payload_of(
            Signal::Metrics,
            3,
            T0 + 2 * NS_PER_DAY,
            &metrics_json(0, 99),
        )],
    );
    assert_eq!(all_metrics(&engine, 3).len(), 82);
    engine.close().unwrap();
    drop(engine);
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    assert_eq!(all_metrics(&engine, 3).len(), 82);
    assert_eq!(engine.seal_all().unwrap(), 1);
    assert_eq!(all_metrics(&engine, 3).len(), 82);
    assert_eq!(engine.days(3).len(), 2);
    engine.close().unwrap();
    wal.close();
}

/// Content that looks nothing like what the dictionary was trained on.
fn other_json(rng: &mut Rng, day: u64, n: usize) -> String {
    let spans: Vec<serde_json::Value> = (0..n)
        .map(|_| {
            let blob: String = (0..600).map(|_| char::from(b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ{}[]:,"[rng.below(42) as usize])).collect();
            let s = T0 + day * NS_PER_DAY + rng.below(NS_PER_DAY / 2);
            serde_json::json!({
                "traceId": format!("{:016x}{:016x}", rng.next(), rng.next()),
                "spanId": format!("{:016x}", rng.next()),
                "name": "tool", "startTimeUnixNano": s.to_string(), "endTimeUnixNano": (s + 5).to_string(),
                "attributes": [{"key": "input.value", "value": {"stringValue": blob}}]})
        })
        .collect();
    serde_json::json!({"resourceSpans": [{"resource": {"attributes": []},
        "scopeSpans": [{"scope": {"name": "x"}, "spans": spans}]}]})
    .to_string()
}

#[test]
fn dictionary_is_retrained_when_compression_drifts() {
    let dir = tempfile::tempdir().unwrap();
    let wal = open_wal(&dir.path().join("wal"));
    let mut rng = Rng(13);
    let day0: Vec<Vec<u8>> = (0..30)
        .map(|i| {
            payload(
                1,
                T0 + 1,
                &conversation_json(&mut rng, &format!("a{i}"), 0, 3, 0),
            )
        })
        .collect();
    let mut want = write_log(&wal, &day0);
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    engine.seal_all().unwrap();
    let dicts = || {
        std::fs::read_dir(dir.path().join("store").join("p1"))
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
    assert_eq!(dicts(), 1);
    // A day like the first: the dictionary still fits.
    let day1: Vec<Vec<u8>> = (0..30)
        .map(|i| {
            payload(
                1,
                T0 + NS_PER_DAY,
                &conversation_json(&mut rng, &format!("b{i}"), 1, 3, 0),
            )
        })
        .collect();
    for (p, v) in write_log(&wal, &day1) {
        want.entry(p).or_default().extend(v);
    }
    engine.seal_all().unwrap();
    assert_eq!((dicts(), engine.stats().dict_retrains), (1, 0));
    // A day of different content: retrained.
    let day2: Vec<Vec<u8>> = (0..20)
        .map(|_| payload(1, T0 + 2 * NS_PER_DAY, &other_json(&mut rng, 2, 10)))
        .collect();
    for (p, v) in write_log(&wal, &day2) {
        want.entry(p).or_default().extend(v);
    }
    engine.seal_all().unwrap();
    assert_eq!((dicts(), engine.stats().dict_retrains), (2, 1));
    check_all(&engine, &want);
    engine.close().unwrap();
    drop(engine);
    let (engine, rec) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    assert_eq!(rec.damaged.len(), 0);
    check_all(&engine, &want);
    let _ = text(&mut rng, 1);
    engine.tick().unwrap();
    assert_eq!(
        dicts(),
        2,
        "the first dictionary is still used by days 0 and 1"
    );
    engine.close().unwrap();
    drop(engine);
    // Retention drops days 0 and 1 (the clock is day 40): nothing uses the first
    // dictionary any more, so it is deleted; the newest stays.
    let mut cfg = config(dir.path(), Faults::none());
    cfg.project_retention_days.insert(1, 38);
    let (engine, _) = Engine::open(cfg).unwrap();
    engine.tick().unwrap();
    assert_eq!((dicts(), engine.stats().dicts_dropped), (1, 1));
    for v in want.values_mut() {
        v.retain(|r| r.start >= T0 + 2 * NS_PER_DAY);
    }
    check_all(&engine, &want);
    engine.close().unwrap();
    drop(engine);
    let (engine, rec) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    assert_eq!(rec.damaged.len(), 0);
    check_all(&engine, &want);
    engine.close().unwrap();
    wal.close();
}
