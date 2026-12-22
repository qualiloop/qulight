//! One day whose sealed file cannot be read must not stop the store: late spans for it are
//! stored without sharing content with that file, the day is reported damaged, and every
//! other project and day goes on.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test code fails loudly"
)]

use crate::common;

use std::collections::BTreeMap;

use common::{Rng, T0, check_all, config, conversation_json, open_wal, payload, write_log};
use qulight_store::day::NS_PER_DAY;
use qulight_store::fault::Faults;
use qulight_store::{Engine, SpanStore};

#[test]
fn a_late_span_for_a_day_with_a_damaged_hash_list_does_not_stop_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let wal = open_wal(&dir.path().join("wal"));
    let mut rng = Rng(5);
    let mut want: BTreeMap<i64, Vec<_>> = write_log(
        &wal,
        &[payload(
            1,
            T0 + NS_PER_DAY,
            &conversation_json(&mut rng, "s1", 1, 3, 0),
        )],
    );
    {
        let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
        engine.seal_all().unwrap();
        engine.close().unwrap();
    }
    // Damage the hash list of the sealed file (it follows the 8-byte header).
    let day = std::fs::read_dir(dir.path().join("store/p1"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.is_dir())
        .unwrap();
    let seal = day.join("seal-00000001.pls");
    let mut b = std::fs::read(&seal).unwrap();
    b[9] ^= 0xff;
    std::fs::write(&seal, b).unwrap();

    // A late span for that day, then a span for another project.
    for (p, got) in write_log(
        &wal,
        &[
            payload(
                1,
                T0 + NS_PER_DAY,
                &conversation_json(&mut rng, "s2", 1, 2, 0),
            ),
            payload(
                2,
                T0 + 2 * NS_PER_DAY,
                &conversation_json(&mut rng, "s3", 2, 2, 0),
            ),
        ],
    ) {
        want.entry(p).or_default().extend(got);
    }
    let (engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
    engine.tick().unwrap();
    engine.flush().unwrap();
    // Project 2 is stored; project 1's late spans are stored too (the old ones of the
    // damaged file can no longer be read from it, so only the new ones are checked).
    let p2 = BTreeMap::from([(2, want[&2].clone())]);
    check_all(&engine, &p2);
    // Nothing is lost: only the hash list is damaged, so every span of both projects,
    // old and late, reads back.
    check_all(&engine, &want);
    assert_eq!(engine.days(1).len(), 1);
    assert_eq!(engine.stats().hash_lists_unread, 1);
    let r = engine.storage_report();
    let d1 = &r.projects.iter().find(|p| p.project == 1).unwrap().days[0];
    assert!(d1.damaged, "{d1:?}");
    let d2 = &r.projects.iter().find(|p| p.project == 2).unwrap().days[0];
    assert!(!d2.damaged);
    // Ingest keeps going.
    write_log(
        &wal,
        &[payload(
            2,
            T0 + 2 * NS_PER_DAY,
            &conversation_json(&mut rng, "s4", 2, 1, 0),
        )],
    );
    engine.tick().unwrap();
    assert!(engine.stats().spans >= 4);
}
