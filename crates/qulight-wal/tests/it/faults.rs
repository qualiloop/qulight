//! Failed writes and syncs: nothing unacknowledged is kept or read, and the log carries on
//! by itself once the fault is gone.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    reason = "test code fails loudly"
)]

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use bytes::Bytes;
use qulight_wal::{Position, RETRY_INTERVAL, Wal, WalConfig, WalError, WalFaults, WalReader};

fn setup(dir: &Path) -> (WalConfig, Arc<WalFaults>) {
    let faults = Arc::new(WalFaults::default());
    let mut cfg = WalConfig::new(dir.join("wal"));
    cfg.faults = Some(Arc::clone(&faults));
    (cfg, faults)
}

fn rec(s: &str) -> Vec<Bytes> {
    vec![Bytes::copy_from_slice(s.as_bytes())]
}

fn payloads(cfg: &WalConfig) -> Vec<String> {
    WalReader::new(&cfg.dir, cfg.max_record_bytes)
        .read_from(Position::START)
        .unwrap()
        .into_iter()
        .map(|e| String::from_utf8(e.payload).unwrap())
        .collect()
}

fn wait_retry() {
    std::thread::sleep(RETRY_INTERVAL + std::time::Duration::from_millis(50));
}

#[test]
fn full_disk_refuses_then_recovers_without_reopening() {
    let tmp = tempfile::tempdir().unwrap();
    let (cfg, faults) = setup(tmp.path());
    let (wal, _) = Wal::open(&cfg).unwrap();
    wal.append_blocking(rec("a")).unwrap();
    assert!(wal.stopped().is_none());

    faults.disk_full.store(true, Ordering::SeqCst);
    let e = wal.append_blocking(rec("lost-1")).unwrap_err();
    assert!(matches!(e, WalError::DiskFull(_)), "{e}");
    let stopped = wal.stopped().expect("stopped");
    assert!(stopped.disk_full, "{stopped:?}");
    // Within the retry interval appends are refused at once, as disk full.
    assert!(matches!(
        wal.append_blocking(rec("lost-2")),
        Err(WalError::DiskFull(_))
    ));
    // A retry while the disk is still full fails again.
    wait_retry();
    assert!(wal.append_blocking(rec("lost-3")).is_err());
    assert!(wal.stopped().is_some());

    faults.disk_full.store(false, Ordering::SeqCst);
    // Still refused until the retry interval has passed ...
    assert!(matches!(
        wal.append_blocking(rec("lost-4")),
        Err(WalError::DiskFull(_))
    ));
    wait_retry();
    // ... then the next append works and the log is whole: no partial frame in between.
    wal.append_blocking(rec("b")).unwrap();
    assert!(wal.stopped().is_none());
    wal.append_blocking(rec("c")).unwrap();
    wal.close();
    assert_eq!(payloads(&cfg), ["a", "b", "c"]);
    // And a reopen finds nothing to cut.
    let (wal, recovery) = Wal::open(&cfg).unwrap();
    assert_eq!(recovery.truncated_bytes, 0);
    wal.close();
}

#[test]
fn failed_sync_drops_the_unacknowledged_group() {
    let tmp = tempfile::tempdir().unwrap();
    let (cfg, faults) = setup(tmp.path());
    let (wal, _) = Wal::open(&cfg).unwrap();
    wal.append_blocking(rec("a")).unwrap();
    faults.sync_error.store(true, Ordering::SeqCst);
    assert!(wal.append_blocking(rec("never-acknowledged")).is_err());
    let stopped = wal.stopped().unwrap();
    assert!(!stopped.disk_full);
    faults.sync_error.store(false, Ordering::SeqCst);
    wait_retry();
    wal.append_blocking(rec("b")).unwrap();
    wal.close();
    assert_eq!(payloads(&cfg), ["a", "b"]);
}

#[test]
fn limited_reader_never_sees_unsynced_or_failed_frames() {
    let tmp = tempfile::tempdir().unwrap();
    let (cfg, faults) = setup(tmp.path());
    let (wal, _) = Wal::open(&cfg).unwrap();
    let reader = WalReader::new(&cfg.dir, cfg.max_record_bytes).with_limit(wal.durable_end());
    let a = wal.append_blocking(rec("a")).unwrap();
    assert_eq!(reader.read_from(Position::START).unwrap().len(), 1);
    // A sync that fails: the frame was written to the file, but a limited reader must not
    // see it, not even before the writer cuts it.
    faults.sync_error.store(true, Ordering::SeqCst);
    assert!(wal.append_blocking(rec("x")).is_err());
    let read = reader.read_from(Position::START).unwrap();
    assert_eq!(read.len(), 1);
    assert_eq!(read[0].position, a.position);
    faults.sync_error.store(false, Ordering::SeqCst);
    wait_retry();
    wal.append_blocking(rec("b")).unwrap();
    let got: Vec<Vec<u8>> = reader
        .read_from(Position::START)
        .unwrap()
        .into_iter()
        .map(|e| e.payload)
        .collect();
    assert_eq!(got, [b"a".to_vec(), b"b".to_vec()]);
    wal.close();
}

#[test]
fn append_all_is_all_or_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut cfg, faults) = setup(tmp.path());
    cfg.max_record_bytes = 8;
    let (wal, _) = Wal::open(&cfg).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let done = rt
        .block_on(wal.append_all(vec![rec("one"), rec("two"), rec("three")]))
        .unwrap();
    assert_eq!(done.len(), 3);
    assert!(done[0].position < done[1].position && done[1].position < done[2].position);
    // One record over the limit refuses the others too.
    assert!(matches!(
        rt.block_on(wal.append_all(vec![rec("ok"), rec("too-long-for-it")])),
        Err(WalError::TooLarge { .. })
    ));
    faults.sync_error.store(true, Ordering::SeqCst);
    assert!(
        rt.block_on(wal.append_all(vec![rec("p"), rec("q")]))
            .is_err()
    );
    faults.sync_error.store(false, Ordering::SeqCst);
    wal.close();
    assert_eq!(payloads(&cfg), ["one", "two", "three"]);
}

#[test]
fn disk_bytes_tracks_writes_and_rescans() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut cfg, _) = setup(tmp.path());
    cfg.segment_bytes = 200;
    let (wal, _) = Wal::open(&cfg).unwrap();
    assert_eq!(wal.disk_bytes(), 16);
    for _ in 0..10 {
        wal.append_blocking(vec![Bytes::from(vec![7u8; 50])])
            .unwrap();
    }
    // 10 frames of 58 bytes, and a 16-byte header per segment.
    let segments = std::fs::read_dir(&cfg.dir)
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .unwrap()
                .path()
                .extension()
                .is_some_and(|x| x == "wal")
        })
        .count() as u64;
    let exact = 10 * 58 + 16 * segments;
    assert_eq!(wal.disk_bytes(), exact);
    assert_eq!(wal.rescan().unwrap(), exact);
    // A consumer drops the old segments: the estimate stays high until a rescan.
    let removed = qulight_wal::remove_segments_before(&cfg.dir, segments).unwrap();
    assert!(removed > 0);
    assert_eq!(wal.disk_bytes(), exact);
    assert!(wal.rescan().unwrap() < exact);
    wal.close();
}

#[test]
fn rotation_failing_on_a_full_disk_recovers() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut cfg, faults) = setup(tmp.path());
    cfg.segment_bytes = 100;
    let (wal, _) = Wal::open(&cfg).unwrap();
    wal.append_blocking(vec![Bytes::from(vec![1u8; 60])])
        .unwrap();
    faults.disk_full.store(true, Ordering::SeqCst);
    // This one needs a new segment, then fails to write.
    assert!(
        wal.append_blocking(vec![Bytes::from(vec![2u8; 60])])
            .is_err()
    );
    faults.disk_full.store(false, Ordering::SeqCst);
    wait_retry();
    wal.append_blocking(vec![Bytes::from(vec![3u8; 60])])
        .unwrap();
    wal.append_blocking(vec![Bytes::from(vec![4u8; 60])])
        .unwrap();
    wal.close();
    let firsts: Vec<u8> = WalReader::new(&cfg.dir, cfg.max_record_bytes)
        .read_from(Position::START)
        .unwrap()
        .iter()
        .map(|e| e.payload[0])
        .collect();
    assert_eq!(firsts, [1, 3, 4]);
}
