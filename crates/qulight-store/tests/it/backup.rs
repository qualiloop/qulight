//! A copy of the data folder taken at one moment while the store runs (what a filesystem
//! or volume snapshot gives) opens like a restart after a crash: every span the log
//! acknowledged reads back once, whether it was in sealed files, in parts or only in the
//! log, and the copy keeps working.

use crate::common;

use std::collections::BTreeMap;
use std::path::Path;

use common::{Rng, T0, check_all, config, conversation_json, open_wal, payload, write_log};
use qulight_store::day::NS_PER_DAY;
use qulight_store::fault::Faults;
use qulight_store::{Engine, SpanRecord, SpanStore};

fn batch(seed: u64, n: usize, day: u64) -> Vec<Vec<u8>> {
    let mut rng = Rng(seed);
    (0..n)
        .map(|i| {
            let body = conversation_json(&mut rng, &format!("s{}", i % 3), day, 1 + i % 3, 0);
            payload(1, T0 + day * NS_PER_DAY + 1, &body)
        })
        .collect()
}

fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let target = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_tree(&e.path(), &target);
        } else {
            std::fs::copy(e.path(), &target).unwrap();
        }
    }
}

fn merge(a: &mut BTreeMap<i64, Vec<SpanRecord>>, b: BTreeMap<i64, Vec<SpanRecord>>) {
    for (p, v) in b {
        a.entry(p).or_default().extend(v);
    }
}

#[test]
fn a_copy_taken_at_one_moment_while_running_restores_every_span() {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("live");
    let wal = open_wal(&live.join("wal"));
    let (engine, _) = Engine::open(config(&live, Faults::none())).unwrap();
    // A sealed day, a day in part files, and spans only in the log.
    let mut want = write_log(&wal, &batch(1, 6, 0));
    engine.sync().unwrap();
    engine.flush().unwrap();
    engine.seal_all().unwrap();
    merge(&mut want, write_log(&wal, &batch(2, 6, 1)));
    engine.sync().unwrap();
    engine.flush().unwrap();
    merge(&mut want, write_log(&wal, &batch(3, 4, 1)));
    engine.sync().unwrap();
    // The copy, with the engine and the log still open.
    let copy = dir.path().join("copy");
    copy_tree(&live, &copy);
    let (restored, _) = Engine::open(config(&copy, Faults::none())).unwrap();
    restored.sync().unwrap();
    check_all(&restored, &want);
    // It keeps working: seal what it holds, and read it all again.
    restored.flush().unwrap();
    restored.seal_all().unwrap();
    check_all(&restored, &want);
    restored.close().unwrap();
    engine.close().unwrap();
    wal.close();
}
