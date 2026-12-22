//! Property test: any sequence of appends, flushes, seals and restarts reads back the
//! same spans a plain list holds.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    reason = "test code fails loudly and uses small numbers"
)]

use crate::common;

use std::collections::BTreeMap;

use common::{Rng, T0, check_all, config, text};
use proptest::prelude::*;
use qulight_store::day::NS_PER_DAY;
use qulight_store::fault::Faults;
use qulight_store::{Engine, SpanRecord};

#[derive(Debug, Clone)]
enum Op {
    /// project, day, spans as (trace, session, item picks)
    Append(i64, u64, Vec<(u8, u8, Vec<u8>)>),
    Flush,
    Seal(i64, u64),
    Reopen,
    Check,
}

fn op() -> impl Strategy<Value = Op> {
    let span = (0u8..6, 0u8..4, prop::collection::vec(0u8..12, 0..5));
    prop_oneof![
        6 => (1i64..3, 0u64..3, prop::collection::vec(span, 1..5)).prop_map(|(p, d, s)| Op::Append(p, d, s)),
        1 => Just(Op::Flush),
        1 => (1i64..3, 0u64..3).prop_map(|(p, d)| Op::Seal(p, d)),
        1 => Just(Op::Reopen),
        1 => Just(Op::Check),
    ]
}

/// Content items: small, medium, and large ones that share long stretches (so chunks
/// repeat between them).
fn pool() -> Vec<Vec<u8>> {
    let mut rng = Rng(11);
    let shared = text(&mut rng, 9_000);
    (0..12)
        .map(|i| {
            let body = match i % 4 {
                0 => text(&mut rng, 20),
                1 => text(&mut rng, 600),
                2 => format!("{shared}{}", text(&mut rng, 3_000)),
                _ => format!("{}{shared}", text(&mut rng, 5_000)),
            };
            serde_json::json!({"t": "in", "i": i, "text": body})
                .to_string()
                .into_bytes()
        })
        .collect()
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 32, failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn engine_matches_a_plain_list(ops in prop::collection::vec(op(), 1..40)) {
        let items = pool();
        let dir = tempfile::tempdir().unwrap();
        let (mut engine, _) = Engine::open(config(dir.path(), Faults::none())).unwrap();
        let mut want: BTreeMap<i64, Vec<SpanRecord>> = BTreeMap::new();
        let mut next_span = 0u64;
        for op in ops {
            match op {
                Op::Append(p, d, spans) => {
                    let recs: Vec<SpanRecord> = spans
                        .into_iter()
                        .map(|(t, s, picks)| {
                            next_span += 1;
                            SpanRecord {
                                trace_id: [t + 1; 16],
                                span_id: next_span.to_le_bytes(),
                                session: format!("s{s}"),
                                name: "chat".into(),
                                start: T0 + d * NS_PER_DAY + next_span,
                                end: T0 + d * NS_PER_DAY + next_span + 7,
                                tokens: [next_span, 1, 0, 0, 0],
                                attrs: format!("{{\"n\":{next_span}}}"),
                                items: picks.iter().map(|&i| items[usize::from(i)].clone()).collect(),
                                ..SpanRecord::default()
                            }
                        })
                        .collect();
                    want.entry(p).or_default().extend(recs.iter().cloned());
                    engine.append(p, T0 + d * NS_PER_DAY, recs).unwrap();
                }
                Op::Flush => engine.flush().unwrap(),
                Op::Seal(p, d) => {
                    let day = u32::try_from(T0 / NS_PER_DAY + d).unwrap();
                    engine.seal(p, day).unwrap();
                }
                Op::Reopen => {
                    engine.close().unwrap();
                    drop(engine);
                    engine = Engine::open(config(dir.path(), Faults::none())).unwrap().0;
                }
                Op::Check => check_all(&engine, &want),
            }
        }
        check_all(&engine, &want);
        engine.close().unwrap();
    }
}
