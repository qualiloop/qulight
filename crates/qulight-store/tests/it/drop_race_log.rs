//! Metric points that arrive through the log for a day being deleted wait in the log
//! until the day's folder is gone, then start a new day. `drop_race.rs` covers spans;
//! metric points take a separate wait (the whole record waits before any of it is taken
//! in).

use crate::common;

use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use common::{Rng, T0, config, conversation_json, open_wal, payload, payload_of, write_log};
use qulight_store::day::NS_PER_DAY;
use qulight_store::fault::{Faults, StepHook};
use qulight_store::{Engine, MetricPoint, SpanStore};
use qulight_wal::record::Signal;

const DAY0: u32 = (T0 / NS_PER_DAY) as u32;

/// A hook that stops the first thread to reach `step` until the test says go.
fn gate(step: &'static str) -> (StepHook, mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (reached_tx, reached_rx) = mpsc::channel();
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let once = Mutex::new(Some((reached_tx, go_rx)));
    let hook: StepHook = Arc::new(move |s| {
        if s != step {
            return;
        }
        let taken = once.lock().unwrap().take();
        if let Some((tx, rx)) = taken {
            tx.send(()).unwrap();
            rx.recv().unwrap();
        }
    });
    (hook, reached_rx, go_tx)
}

/// One kept counter point (the token usage) at `t`.
fn metrics_json(t: u64) -> String {
    serde_json::json!({"resourceMetrics": [{
        "resource": {"attributes": [
            {"key": "service.name", "value": {"stringValue": "claude-code"}},
            {"key": "session.id", "value": {"stringValue": "late"}}]},
        "scopeMetrics": [{"scope": {"name": "com.anthropic.claude_code"}, "metrics": [
            {"name": "claude_code.token.usage", "unit": "tokens", "sum": {"isMonotonic": true, "aggregationTemporality": 1,
              "dataPoints": [{"timeUnixNano": t.to_string(), "asInt": "123",
                "attributes": [{"key": "type", "value": {"stringValue": "input"}},
                               {"key": "model", "value": {"stringValue": "claude-x"}}]}]}}
        ]}]}]})
    .to_string()
}

fn all_metrics(engine: &Engine) -> Vec<MetricPoint> {
    let mut got = Vec::new();
    engine
        .metrics(1, 0, u64::MAX, &mut |p| {
            got.push(p);
            Ok(())
        })
        .unwrap();
    got
}

/// `step` is where the deleting thread is held (see `drop_race.rs`).
fn late_points_survive(step: &'static str) {
    let dir = tempfile::tempdir().unwrap();
    let (hook, reached, go) = gate(step);
    let wal = open_wal(&dir.path().join("wal"));
    let mut rng = Rng(5);
    let received = T0 + NS_PER_DAY / 2;
    write_log(
        &wal,
        &[
            payload(1, received, &conversation_json(&mut rng, "old", 0, 2, 0)),
            payload_of(Signal::Metrics, 1, received, &metrics_json(received)),
        ],
    );
    let (engine, _) = Engine::open(config(dir.path(), Faults::hook(hook))).unwrap();
    engine.flush().unwrap();
    assert_eq!(engine.days(1), vec![DAY0]);
    assert_eq!(all_metrics(&engine).len(), 1, "{step}: the old point");

    let late = received + 1;
    std::thread::scope(|s| {
        let deleting = s.spawn(|| engine.drop_days_before(1, DAY0 + 1));
        reached.recv().unwrap();
        write_log(
            &wal,
            &[payload_of(Signal::Metrics, 1, late, &metrics_json(late))],
        );
        // The record waits in the log: a flush now must not write it into the folder
        // being deleted, nor into the day about to leave memory.
        engine.flush().unwrap();
        go.send(()).unwrap();
        assert_eq!(deleting.join().unwrap().unwrap(), 1, "{step}");
    });
    engine.flush().unwrap();
    assert_eq!(
        engine.days(1),
        vec![DAY0],
        "{step}: the late point starts a new day"
    );
    let got = all_metrics(&engine);
    assert_eq!(
        got.iter().map(|p| p.time).collect::<Vec<_>>(),
        vec![late],
        "{step}: only the late point, the old one went with its day"
    );
    // On disk, not only in memory.
    drop(engine);
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    engine.flush().unwrap();
    assert_eq!(
        all_metrics(&engine)
            .iter()
            .map(|p| p.time)
            .collect::<Vec<_>>(),
        vec![late],
        "{step}: after a restart"
    );
}

#[test]
fn late_metric_points_while_the_day_is_claimed_are_kept() {
    late_points_survive("drop.mark");
}

#[test]
fn late_metric_points_while_the_day_folder_is_deleted_are_kept() {
    late_points_survive("drop.file");
}
