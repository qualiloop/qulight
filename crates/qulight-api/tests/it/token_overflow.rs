//! Token counts are whatever the sender wrote, up to `u64::MAX`: sums must saturate, not
//! panic (debug) or wrap to a small number (release).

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

const RANGE: &str = "from=2026-12-01&to=2026-12-03";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn huge_token_counts_do_not_overflow() {
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(dir.path());
    let mut spans = conversation(&Conv::default());
    for s in spans.iter_mut().filter(|s| s.kind == "llm") {
        s.tokens = [u64::MAX, 1, 0, 0, 0];
    }
    engine.append(1, T0, spans).unwrap();
    let api = Api::new(engine);
    let tid = to_hex(&id16(1, 7));
    for path in [
        format!("/api/v1/traces?{RANGE}"),
        format!("/api/v1/traces?{RANGE}&min_tokens=5"),
        format!("/api/v1/sessions?{RANGE}"),
        format!("/api/v1/usage?{RANGE}"),
        format!("/api/v1/traces/{tid}"),
        format!("/api/public/traces/{tid}"),
    ] {
        let (status, _, body) = get(&api, &path).await;
        assert_eq!(status, 200, "{path}: {}", String::from_utf8_lossy(&body));
        let text = String::from_utf8_lossy(&body);
        assert!(
            text.contains(&u64::MAX.to_string()),
            "{path}: no saturated total in {text}"
        );
    }
}
