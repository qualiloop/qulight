//! A client that stops reading without closing the connection must not keep the export
//! slot (shared by every project) or a tail slot for good.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::cast_precision_loss,
    reason = "test code fails loudly"
)]

use crate::common;

use std::time::Duration;

use common::{Conv, SEC, T0, caller, conversation, engine, get};
use qulight_api::{Api, Body};

const RANGE: &str = "from=2026-12-01&to=2026-12-03";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stalled_export_gives_the_slot_back() {
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(dir.path());
    // About 2 MB of export: far more than the chunks queued for one client.
    engine
        .append(
            1,
            T0,
            conversation(&Conv {
                turns: 10,
                pad: 20_000,
                ..Conv::default()
            }),
        )
        .unwrap();
    let mut api = Api::new(engine);
    api.set_stall_limit(Duration::from_millis(500));
    let stalled = api.handle(Some(&caller()), "/api/v1/export", RANGE).await;
    let Body::Stream(rx) = stalled.body else {
        panic!("an export streams")
    };
    // Never read `rx`: the export thread fills the queue and waits.
    let second = tokio::time::timeout(
        Duration::from_secs(20),
        get(&api, &format!("/api/v1/export?{RANGE}")),
    )
    .await
    .expect("the second export waited for a stalled client");
    assert_eq!(second.0, 200);
    assert!(second.2.len() > 1_000_000);
    drop(rx);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stalled_tail_gives_its_slot_back() {
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(dir.path());
    let mut api = Api::new(engine.clone());
    api.set_stall_limit(Duration::from_millis(500));
    let r = api.handle(Some(&caller()), "/api/v1/tail", "").await;
    let Body::Stream(rx) = r.body else {
        panic!("a tail streams")
    };
    assert_eq!(api.tail_listeners(), 1);
    // Separate bursts, so the tail has more events than its queue holds.
    for i in 0..8u64 {
        engine
            .append(
                1,
                T0,
                conversation(&Conv {
                    trace: 10 + i,
                    start: T0 + i * SEC,
                    ..Conv::default()
                }),
            )
            .unwrap();
        tokio::time::sleep(Duration::from_millis(350)).await;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while api.tail_listeners() > 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(api.tail_listeners(), 0, "a stalled tail kept its slot");
    drop(rx);
}
