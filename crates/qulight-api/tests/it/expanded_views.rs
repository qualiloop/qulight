//! A trace of many model calls that each send the whole history so far stores each
//! message once, but a view that writes every span's content out repeats it about N^2 / 2
//! times. Such views are refused like any other over-large view.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::cast_precision_loss,
    reason = "test code fails loudly"
)]

use crate::common;

use common::{Conv, T0, conversation, engine, get, id16};
use qulight_api::Api;
use qulight_store::record::to_hex;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn langfuse_view_of_a_long_history_is_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(dir.path());
    // 60 calls, 20 KB messages: about 2.4 MB distinct, about 73 MB written out per span.
    engine
        .append(
            1,
            T0,
            conversation(&Conv {
                turns: 60,
                pad: 20_000,
                ..Conv::default()
            }),
        )
        .unwrap();
    let api = Api::new(engine);
    let tid = to_hex(&id16(1, 7));
    let (status, _, body) = get(&api, &format!("/api/public/traces/{tid}")).await;
    assert_eq!(status, 413, "{} bytes", body.len());
    // The native view refers to each item by number and stays available.
    let (status, _, body) = get(&api, &format!("/api/v1/traces/{tid}")).await;
    assert_eq!(status, 200);
    assert!(body.len() < 8 << 20, "{} bytes", body.len());
}
