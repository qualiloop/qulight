//! Timing of reading a session in readable form, and export files for checking with
//! other tools. Ignored by default; run in release:
//!
//! ```text
//! cargo test --release -p qulight-api --test it -- bench:: --ignored --nocapture
//! ```
//!
//! `QULIGHT_EXPORT_DIR=<dir>` also writes the exports there (Parquet, JSON Lines, OTLP).

#![allow(
    clippy::unwrap_used,
    clippy::print_stdout,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "benchmark code"
)]

use crate::common;

use std::time::Instant;

use common::{Conv, SEC, T0, conversation, engine, get};
use qulight_api::Api;

struct Case {
    name: &'static str,
    traces: u64,
    turns: usize,
    pad: usize,
}

fn percentile(v: &mut [f64], p: f64) -> f64 {
    v.sort_by(f64::total_cmp);
    let i = ((v.len() - 1) as f64 * p).round() as usize;
    v[i]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "benchmark: run in release with --ignored"]
async fn session_to_readable_form() {
    let cases = [
        // A working session: 20 traces of 10 model calls, 1.5 KB messages.
        Case {
            name: "20 traces x 10 calls, 1.5 KB messages",
            traces: 20,
            turns: 10,
            pad: 1500,
        },
        // One long agent loop: every call resends the whole history (k^2 on the wire).
        Case {
            name: "1 trace x 200 calls, 1.5 KB messages",
            traces: 1,
            turns: 200,
            pad: 1500,
        },
    ];
    for case in cases {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path());
        let mut spans = 0;
        for t in 0..case.traces {
            let recs = conversation(&Conv {
                session: "bench",
                trace: t + 1,
                turns: case.turns,
                start: T0 + 3600 * SEC + t * 600 * SEC,
                pad: case.pad,
                ..Conv::default()
            });
            spans += recs.len();
            engine.append(1, T0, recs).unwrap();
        }
        engine.flush().unwrap();
        engine.seal_all().unwrap();
        let api = Api::new(engine.clone());
        for (what, url) in [
            ("markdown", "/api/v1/sessions/bench?format=markdown"),
            ("json view", "/api/v1/sessions/bench"),
            ("jsonl export", "/api/v1/export?session_id=bench"),
        ] {
            let mut times = Vec::new();
            let mut bytes = 0;
            for _ in 0..21 {
                let t = Instant::now();
                let (status, _, body) = get(&api, url).await;
                times.push(t.elapsed().as_secs_f64() * 1000.0);
                assert_eq!(status, 200);
                bytes = body.len();
            }
            println!(
                "{} ({spans} spans, sealed): {what}: p50 {:.1} ms, p95 {:.1} ms, max {:.1} ms, {} bytes",
                case.name,
                percentile(&mut times, 0.5),
                percentile(&mut times, 0.95),
                percentile(&mut times, 1.0),
                bytes
            );
        }
        if let Some(out) = std::env::var_os("QULIGHT_EXPORT_DIR") {
            let out = std::path::PathBuf::from(out);
            std::fs::create_dir_all(&out).unwrap();
            for f in ["parquet", "jsonl", "otlp"] {
                let (status, _, body) =
                    get(&api, &format!("/api/v1/export?session_id=bench&format={f}")).await;
                assert_eq!(status, 200);
                let name = format!("{}-{}.{f}", case.traces, case.turns);
                std::fs::write(out.join(name), body).unwrap();
            }
        }
        engine.close().unwrap();
    }
}
