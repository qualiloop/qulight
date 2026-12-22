//! Lowering `max_record_bytes` between runs must not cut or refuse records that were
//! already acknowledged under the old limit.

#![allow(clippy::expect_used, reason = "test code fails loudly")]

use bytes::Bytes;
use qulight_wal::{MAX_FRAME_BYTES, Position, Wal, WalConfig, WalReader};

#[test]
fn lower_limit_keeps_acknowledged_records() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut cfg = WalConfig::new(dir.path().join("wal"));
    cfg.max_record_bytes = 100;
    {
        let (wal, _) = Wal::open(&cfg).expect("open");
        wal.append_blocking(vec![Bytes::from(vec![7u8; 50])])
            .expect("append big");
        wal.append_blocking(vec![Bytes::from(vec![8u8; 10])])
            .expect("append small");
        wal.close();
    }
    cfg.max_record_bytes = 20;
    let (wal, recovery) = Wal::open(&cfg).expect("reopen");
    assert_eq!(recovery.truncated_bytes, 0, "{recovery:?}");
    // New records still obey the new limit.
    assert!(
        wal.append_blocking(vec![Bytes::from(vec![9u8; 50])])
            .is_err()
    );
    wal.close();
    let read: Vec<usize> = WalReader::new(&cfg.dir, MAX_FRAME_BYTES)
        .read_from(Position::START)
        .expect("read")
        .into_iter()
        .map(|e| e.payload.len())
        .collect();
    assert_eq!(read, vec![50, 10]);
}
