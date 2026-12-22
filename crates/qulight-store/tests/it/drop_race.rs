//! A late span for a day that is being deleted (by age retention, the size cap or the
//! storage endpoint) is not lost: it waits in the log while the day goes, then starts a
//! new day. Before, a span taken in while the day's folder was being deleted went with
//! the folder.

use crate::common;

use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use common::{Rng, T0, check_all, config, conversation_json, open_wal, payload, write_log};
use qulight_store::day::NS_PER_DAY;
use qulight_store::fault::{Faults, StepHook};
use qulight_store::{Engine, SpanRecord, SpanStore};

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

fn direct_span() -> SpanRecord {
    let at = u64::from(DAY0) * NS_PER_DAY + 7_200_000_000_000;
    SpanRecord {
        trace_id: [9; 16],
        span_id: [9; 8],
        name: "direct".to_owned(),
        start: at,
        end: at + 5,
        ..SpanRecord::default()
    }
}

/// `step` is where the deleting thread is held: "drop.mark" is after the day is claimed
/// and before it leaves memory; "drop.file" is after it left memory and before its files
/// are deleted.
fn late_span_survives(step: &'static str) {
    let dir = tempfile::tempdir().unwrap();
    let (hook, reached, go) = gate(step);
    let wal = open_wal(&dir.path().join("wal"));
    let mut rng = Rng(3);
    let old = write_log(
        &wal,
        &[payload(
            1,
            T0 + NS_PER_DAY / 2,
            &conversation_json(&mut rng, "old", 0, 2, 0),
        )],
    );
    let (engine, _) = Engine::open(config(dir.path(), Faults::hook(hook))).unwrap();
    engine.flush().unwrap();
    assert_eq!(engine.days(1), vec![DAY0]);

    let mut want = std::thread::scope(|s| {
        let deleting = s.spawn(|| engine.drop_days_before(1, DAY0 + 1));
        reached.recv().unwrap();
        // Through the log, as the server sends: the flush does not wait and does not
        // take the span in yet.
        let want = write_log(
            &wal,
            &[payload(
                1,
                T0 + NS_PER_DAY / 2 + 1,
                &conversation_json(&mut rng, "late", 0, 2, 0),
            )],
        );
        engine.flush().unwrap();
        // Directly: waits for the deletion.
        let direct = s.spawn(|| engine.append(1, T0 + NS_PER_DAY / 2, vec![direct_span()]));
        go.send(()).unwrap();
        assert_eq!(deleting.join().unwrap().unwrap(), 1, "{step}");
        direct.join().unwrap().unwrap();
        want
    });
    want.get_mut(&1).unwrap().push(direct_span());
    engine.flush().unwrap();
    assert_eq!(
        engine.days(1),
        vec![DAY0],
        "{step}: the late spans start a new day"
    );
    check_all(&engine, &want);
    for r in &old[&1] {
        let mut n = 0;
        engine
            .trace(1, &r.trace_id, &mut |_| {
                n += 1;
                Ok(())
            })
            .unwrap();
        assert_eq!(n, 0, "{step}: a span of the deleted day came back");
    }
    // On disk, not only in memory: the same after a restart.
    drop(engine);
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    engine.flush().unwrap();
    check_all(&engine, &want);
}

#[test]
fn a_late_span_while_the_day_is_claimed_is_kept() {
    late_span_survives("drop.mark");
}

#[test]
fn a_late_span_while_the_day_folder_is_deleted_is_kept() {
    late_span_survives("drop.file");
}

/// A deletion that failed half way leaves its folder marked (the next open would finish
/// it). A span for that day before then must not be written into the marked folder,
/// where the open would delete it: the flush finishes the deletion first.
#[test]
fn a_span_for_a_half_deleted_folder_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let day_dir = dir
        .path()
        .join("store")
        .join("p1")
        .join(qulight_store::day::folder(DAY0));
    // Opening finishes a marked folder by itself: this one is left while running.
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    std::fs::create_dir_all(&day_dir).unwrap();
    std::fs::write(day_dir.join("DROPPING"), b"PLDROP01").unwrap();
    std::fs::write(day_dir.join("left-over.tmp"), b"x").unwrap();
    engine
        .append(1, T0 + NS_PER_DAY / 2, vec![direct_span()])
        .unwrap();
    engine.flush().unwrap();
    assert!(!day_dir.join("DROPPING").exists());
    assert!(!day_dir.join("left-over.tmp").exists());
    drop(engine);
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    let mut want = std::collections::BTreeMap::new();
    want.insert(1, vec![direct_span()]);
    check_all(&engine, &want);
}
