//! A request whose records need a new segment either lands whole or not at all.

#![allow(clippy::expect_used, reason = "test code fails loudly")]

use bytes::Bytes;
use qulight_wal::{Position, Wal, WalConfig, WalReader};

fn rec(byte: u8) -> Vec<Bytes> {
    vec![Bytes::from(vec![byte; 10])]
}

#[test]
fn failed_rotation_leaves_no_part_of_the_request_durable() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut cfg = WalConfig::new(dir.path().join("wal"));
    // Header (16) plus two frames of 8 + 10 bytes.
    cfg.segment_bytes = 16 + 2 * 18;
    let (wal, _) = Wal::open(&cfg).expect("open");
    wal.append_blocking(rec(1)).expect("first");
    // A folder where the next segment file goes makes creating it fail.
    std::fs::create_dir(cfg.dir.join(format!("{:020}.wal", 2))).expect("blocker");
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    let refused = rt.block_on(wal.append_all(vec![rec(2), rec(3)]));
    assert!(refused.is_err(), "{refused:?}");
    let durable: Vec<u8> = WalReader::new(&cfg.dir, cfg.max_record_bytes)
        .with_limit(wal.durable_end())
        .read_from(Position::START)
        .expect("read")
        .iter()
        .map(|e| e.payload[0])
        .collect();
    // The refused request's first record must not have been made durable.
    assert_eq!(durable, [1]);
    wal.close();
}

#[test]
fn rotate_starts_a_new_segment_only_after_a_record() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = WalConfig::new(dir.path().join("wal"));
    let (wal, _) = Wal::open(&cfg).expect("open");
    let segments = || {
        std::fs::read_dir(&cfg.dir)
            .expect("list")
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".wal"))
            .count()
    };
    let before = segments();
    // An empty segment is not rotated.
    wal.rotate_blocking().expect("rotate");
    assert_eq!(segments(), before);
    wal.append_blocking(rec(1)).expect("first");
    wal.rotate_blocking().expect("rotate");
    assert_eq!(segments(), before + 1);
    wal.append_blocking(rec(2)).expect("second");
    let got: Vec<(u64, u8)> = WalReader::new(&cfg.dir, cfg.max_record_bytes)
        .with_limit(wal.durable_end())
        .read_from(Position::START)
        .expect("read")
        .iter()
        .map(|e| (e.position.segment, e.payload[0]))
        .collect();
    assert_eq!(got.len(), 2);
    assert!(got[1].0 > got[0].0, "{got:?}");
    // The first segment can go once its records are taken in.
    let removed = qulight_wal::remove_segments_before(&cfg.dir, got[1].0).expect("trim");
    assert_eq!(removed, 1);
    wal.close();
}
