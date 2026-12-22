//! Write-ahead log behaviour: durability order, recovery of torn tails, rotation and
//! concurrent writers.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    reason = "test code fails loudly"
)]

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bytes::Bytes;
use qulight_wal::{Position, Wal, WalConfig, WalError, WalReader};

fn config(dir: &Path) -> WalConfig {
    WalConfig::new(dir.join("wal"))
}

fn open(cfg: &WalConfig) -> Wal {
    Wal::open(cfg).expect("open wal").0
}

fn reader(cfg: &WalConfig) -> WalReader {
    WalReader::new(&cfg.dir, cfg.max_record_bytes)
}

fn payloads(cfg: &WalConfig) -> Vec<Vec<u8>> {
    reader(cfg)
        .read_from(Position::START)
        .expect("read wal")
        .into_iter()
        .map(|e| e.payload)
        .collect()
}

fn segment_files(cfg: &WalConfig) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(&cfg.dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "wal"))
        .collect();
    files.sort();
    files
}

fn append_raw(path: &Path, bytes: &[u8]) {
    let mut f = OpenOptions::new().append(true).open(path).unwrap();
    f.write_all(bytes).unwrap();
    f.sync_all().unwrap();
}

#[test]
fn appended_records_are_readable_at_once_and_in_order() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = config(tmp.path());
    let wal = open(&cfg);
    let mut positions = Vec::new();
    for i in 0..10u32 {
        let a = wal
            .append_blocking(vec![
                Bytes::from(format!("head-{i}|")),
                Bytes::from(vec![u8::try_from(i).unwrap(); 100]),
            ])
            .unwrap();
        positions.push(a.position);
        // Readable right after the acknowledgement, writer still open.
        let all = reader(&cfg).read_from(Position::START).unwrap();
        assert_eq!(all.len(), usize::try_from(i).unwrap() + 1);
        assert!(
            all.last()
                .unwrap()
                .payload
                .starts_with(format!("head-{i}|").as_bytes())
        );
    }
    assert!(positions.windows(2).all(|w| w[0] < w[1]));

    // Reading from a position returns that record and the ones after it.
    let tail = reader(&cfg).read_from(positions[7]).unwrap();
    assert_eq!(tail.len(), 3);
    assert_eq!(tail[0].position, positions[7]);
    assert_eq!(tail[0].next_position(), positions[8]);
    wal.close();
}

#[test]
fn empty_record_is_allowed() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = config(tmp.path());
    let wal = open(&cfg);
    wal.append_blocking(vec![]).unwrap();
    wal.close();
    assert_eq!(payloads(&cfg), vec![Vec::<u8>::new()]);
}

#[test]
fn second_open_of_the_same_folder_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = config(tmp.path());
    let wal = open(&cfg);
    assert!(matches!(Wal::open(&cfg), Err(WalError::Locked(_))));
    wal.close();
    // Released on close.
    open(&cfg).close();
}

#[test]
fn appends_after_close_fail() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = config(tmp.path());
    let wal = open(&cfg);
    wal.close();
    assert!(matches!(
        wal.append_blocking(vec![Bytes::from_static(b"x")]),
        Err(WalError::Closed)
    ));
}

#[test]
fn oversized_record_is_refused_and_log_stays_usable() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = config(tmp.path());
    cfg.max_record_bytes = 16;
    let wal = open(&cfg);
    assert!(matches!(
        wal.append_blocking(vec![Bytes::from(vec![0u8; 17])]),
        Err(WalError::TooLarge { len: 17, max: 16 })
    ));
    wal.append_blocking(vec![Bytes::from_static(b"fits")])
        .unwrap();
    wal.close();
    assert_eq!(payloads(&cfg), vec![b"fits".to_vec()]);
}

/// Writes three records, closes, damages the tail with `damage`, reopens.
fn recover_after(
    damage: impl FnOnce(&Path),
) -> (WalConfig, qulight_wal::Recovery, tempfile::TempDir) {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = config(tmp.path());
    let wal = open(&cfg);
    for i in 0..3u8 {
        wal.append_blocking(vec![Bytes::from(vec![i; 50])]).unwrap();
    }
    wal.close();
    let files = segment_files(&cfg);
    assert_eq!(files.len(), 1);
    damage(&files[0]);
    let (wal, recovery) = Wal::open(&cfg).unwrap();
    // The log takes new records after recovery and they read back after the old ones.
    wal.append_blocking(vec![Bytes::from_static(b"after")])
        .unwrap();
    wal.close();
    (cfg, recovery, tmp)
}

#[test]
fn recovery_cuts_a_partial_frame_header() {
    let (cfg, recovery, _tmp) = recover_after(|p| append_raw(p, &[7, 0, 0]));
    assert_eq!(recovery.truncated_bytes, 3);
    assert_eq!(recovery.records_in_active_segment, 3);
    assert!(
        recovery
            .truncated_reason
            .unwrap()
            .contains("header cut short")
    );
    let all = payloads(&cfg);
    assert_eq!(all.len(), 4);
    assert_eq!(all[3], b"after");
}

#[test]
fn recovery_cuts_a_partial_payload() {
    // A header announcing 100 bytes followed by only 10 of them.
    let (cfg, recovery, _tmp) = recover_after(|p| {
        let mut bytes = 100u32.to_le_bytes().to_vec();
        bytes.extend_from_slice(&[0, 0, 0, 0]);
        bytes.extend_from_slice(&[1; 10]);
        append_raw(p, &bytes);
    });
    assert_eq!(recovery.truncated_bytes, 18);
    assert_eq!(payloads(&cfg).len(), 4);
}

#[test]
fn recovery_cuts_a_frame_with_a_bad_crc() {
    let (cfg, recovery, _tmp) = recover_after(|p| {
        let mut bytes = 4u32.to_le_bytes().to_vec();
        bytes.extend_from_slice(&0xdead_beef_u32.to_le_bytes());
        bytes.extend_from_slice(b"junk");
        append_raw(p, &bytes);
    });
    assert_eq!(recovery.truncated_bytes, 12);
    assert!(recovery.truncated_reason.unwrap().contains("CRC"));
    assert_eq!(payloads(&cfg).len(), 4);
}

#[test]
fn recovery_cuts_a_record_torn_in_the_middle() {
    // Cut the last record in half: the first two survive.
    let (cfg, recovery, _tmp) = recover_after(|p| {
        let len = std::fs::metadata(p).unwrap().len();
        let f = OpenOptions::new().write(true).open(p).unwrap();
        f.set_len(len - 25).unwrap();
    });
    assert_eq!(recovery.records_in_active_segment, 2);
    assert_eq!(recovery.truncated_bytes, 58 - 25);
    let all = payloads(&cfg);
    assert_eq!(all.len(), 3);
    assert_eq!(all[0], vec![0u8; 50]);
    assert_eq!(all[1], vec![1u8; 50]);
    assert_eq!(all[2], b"after");
}

#[test]
fn recovery_cuts_a_flipped_bit_in_the_last_record() {
    let (cfg, recovery, _tmp) = recover_after(|p| {
        let mut bytes = std::fs::read(p).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0x01;
        std::fs::write(p, bytes).unwrap();
    });
    assert_eq!(recovery.records_in_active_segment, 2);
    assert_eq!(recovery.truncated_bytes, 58);
    assert_eq!(payloads(&cfg).len(), 3);
}

#[test]
fn recovery_rewrites_a_segment_header_cut_short() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = config(tmp.path());
    std::fs::create_dir_all(&cfg.dir).unwrap();
    std::fs::write(cfg.dir.join("00000000000000000001.wal"), b"PLW").unwrap();
    let (wal, recovery) = Wal::open(&cfg).unwrap();
    assert_eq!(recovery.truncated_bytes, 3);
    wal.append_blocking(vec![Bytes::from_static(b"ok")])
        .unwrap();
    wal.close();
    assert_eq!(payloads(&cfg), vec![b"ok".to_vec()]);
}

#[test]
fn a_foreign_file_is_not_overwritten() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = config(tmp.path());
    std::fs::create_dir_all(&cfg.dir).unwrap();
    std::fs::write(
        cfg.dir.join("00000000000000000001.wal"),
        b"this is not a write-ahead log segment",
    )
    .unwrap();
    assert!(matches!(Wal::open(&cfg), Err(WalError::Corrupt { .. })));
}

#[test]
fn segments_rotate_and_read_back_in_order() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = config(tmp.path());
    cfg.segment_bytes = 1024;
    let wal = open(&cfg);
    for i in 0..100u32 {
        wal.append_blocking(vec![Bytes::from(i.to_le_bytes().repeat(25))])
            .unwrap();
    }
    wal.close();
    let files = segment_files(&cfg);
    assert!(
        files.len() > 5,
        "expected several segments, got {}",
        files.len()
    );
    for f in &files {
        assert!(std::fs::metadata(f).unwrap().len() <= 1024);
    }
    let all = payloads(&cfg);
    assert_eq!(all.len(), 100);
    for (i, p) in all.iter().enumerate() {
        assert_eq!(p, &u32::try_from(i).unwrap().to_le_bytes().repeat(25));
    }

    // Reopening continues in the last segment.
    let (wal, recovery) = Wal::open(&cfg).unwrap();
    assert_eq!(recovery.segments, files.len());
    assert_eq!(recovery.truncated_bytes, 0);
    wal.append_blocking(vec![Bytes::from_static(b"more")])
        .unwrap();
    wal.close();
    assert_eq!(payloads(&cfg).len(), 101);
}

#[test]
fn damage_in_an_older_segment_is_reported_not_skipped() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = config(tmp.path());
    cfg.segment_bytes = 256;
    let wal = open(&cfg);
    for i in 0..20u8 {
        wal.append_blocking(vec![Bytes::from(vec![i; 60])]).unwrap();
    }
    wal.close();
    let files = segment_files(&cfg);
    assert!(files.len() >= 3);
    let mut bytes = std::fs::read(&files[0]).unwrap();
    bytes[30] ^= 0xff;
    std::fs::write(&files[0], bytes).unwrap();
    let result: Result<Vec<_>, _> = reader(&cfg).iter_from(Position::START).unwrap().collect();
    assert!(matches!(result, Err(WalError::Corrupt { segment: 1, .. })));
}

#[test]
fn concurrent_writers_all_land_once_and_intact() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = config(tmp.path());
    cfg.segment_bytes = 64 * 1024;
    let wal = Arc::new(open(&cfg));
    let threads = 8;
    let per_thread = 200;
    let handles: Vec<_> = (0..threads)
        .map(|t| {
            let wal = Arc::clone(&wal);
            std::thread::spawn(move || {
                let mut acks = Vec::new();
                for i in 0..per_thread {
                    let body = format!("thread {t} record {i} ").repeat(1 + i % 7);
                    let a = wal
                        .append_blocking(vec![Bytes::from(body.clone())])
                        .unwrap();
                    acks.push((a.position, body));
                }
                acks
            })
        })
        .collect();
    let mut expected: HashMap<Position, String> = HashMap::new();
    for h in handles {
        for (pos, body) in h.join().unwrap() {
            assert!(
                expected.insert(pos, body).is_none(),
                "duplicate position {pos}"
            );
        }
    }
    wal.close();
    let all = reader(&cfg).read_from(Position::START).unwrap();
    assert_eq!(all.len(), threads * per_thread);
    for entry in all {
        let body = expected
            .remove(&entry.position)
            .expect("unexpected position");
        assert_eq!(entry.payload, body.into_bytes());
    }
    assert!(expected.is_empty());
}

/// The log holds prompts and responses: on Unix its folder and files are owner-only.
#[cfg(unix)]
#[test]
fn log_files_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let cfg = config(&tmp.path().join("nested"));
    let wal = open(&cfg);
    wal.append_blocking(vec![Bytes::from_static(b"secret prompt")])
        .unwrap();
    wal.close();
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&cfg.dir), 0o700);
    assert_eq!(mode(&tmp.path().join("nested")), 0o700);
    for file in std::fs::read_dir(&cfg.dir).unwrap() {
        let path = file.unwrap().path();
        assert_eq!(mode(&path), 0o600, "{}", path.display());
    }
}

#[test]
fn private_dir_creation_is_idempotent() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("a").join("b");
    qulight_wal::create_private_dir_all(&dir).unwrap();
    qulight_wal::create_private_dir_all(&dir).unwrap();
    assert!(dir.is_dir());
}

#[test]
fn concurrent_appends_share_syncs() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = config(tmp.path());
    let wal = Arc::new(open(&cfg));
    let threads = 64;
    let start = Arc::new(std::sync::Barrier::new(threads));
    let handles: Vec<_> = (0..threads)
        .map(|t| {
            let (wal, start) = (Arc::clone(&wal), Arc::clone(&start));
            std::thread::spawn(move || {
                start.wait();
                wal.append_blocking(vec![Bytes::from(format!("record {t}"))])
                    .unwrap();
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    let stats = wal.stats();
    wal.close();
    assert_eq!(stats.records, threads as u64);
    // Appends queued while a sync runs go out together with the next one.
    assert!(
        stats.syncs < stats.records,
        "no appends were grouped: {stats:?}"
    );
    assert_eq!(payloads(&cfg).len(), threads);
}
