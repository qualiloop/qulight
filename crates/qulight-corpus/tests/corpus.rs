//! Checks on the committed fixture corpus in `testdata/corpus`.

use std::fs;
use std::path::{Path, PathBuf};

use prost::Message as _;
use qulight_corpus::otlp::{
    ExportLogsServiceRequest, ExportMetricsServiceRequest, ExportTraceServiceRequest, json,
};
use qulight_corpus::scenarios::{self, DEFAULT_SEED, SCENARIOS};
use serde_json::Value as J;

fn corpus_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/corpus")
}

fn files(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for e in fs::read_dir(dir)? {
        let p = e?.path();
        if p.is_dir() {
            files(&p, out)?;
        } else {
            out.push(p);
        }
    }
    Ok(())
}

#[test]
fn committed_fixtures_match_a_fresh_generation() {
    let diffs = scenarios::check(&corpus_dir(), DEFAULT_SEED).expect("check");
    assert!(
        diffs.is_empty(),
        "fixtures are stale; run `cargo run -p qulight-corpus -- fixtures`:\n{}",
        diffs.join("\n")
    );
}

#[test]
fn protobuf_and_json_files_hold_the_same_request() {
    let mut all = Vec::new();
    files(&corpus_dir(), &mut all).expect("list corpus files");
    let mut checked = 0;
    for pb in all
        .iter()
        .filter(|p| p.extension().is_some_and(|e| e == "pb"))
    {
        let bytes = fs::read(pb).expect("pb");
        let js: J = serde_json::from_slice(&fs::read(pb.with_extension("json")).expect("json"))
            .expect("valid json");
        let stem = pb.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
        let from_pb = if stem.contains("traces") {
            Some(json::traces(
                &ExportTraceServiceRequest::decode(&bytes[..]).expect("traces pb"),
            ))
        } else if stem.contains("logs") {
            Some(json::logs(
                &ExportLogsServiceRequest::decode(&bytes[..]).expect("logs pb"),
            ))
        } else if stem.contains("metrics") {
            Some(json::metrics(
                &ExportMetricsServiceRequest::decode(&bytes[..]).expect("metrics pb"),
            ))
        } else {
            None
        }
        .expect("signal name in the file name");
        assert_eq!(from_pb, js, "{}", pb.display());
        checked += 1;
    }
    assert!(checked > 50, "only {checked} protobuf files");
}

#[test]
fn every_json_file_parses_and_expected_values_are_consistent() {
    let mut all = Vec::new();
    files(&corpus_dir(), &mut all).expect("list corpus files");
    for p in &all {
        let name = p.to_string_lossy();
        if name.ends_with(".json") {
            let parsed = serde_json::from_slice::<J>(&fs::read(p).expect("read"));
            assert!(parsed.is_ok(), "{name}: {parsed:?}");
            let v = parsed.expect("checked above");
            if name.ends_with("expected.json") {
                for s in v["sessions"].as_array().into_iter().flatten() {
                    let t = &s["tokens"];
                    let input = t["input"].as_u64().unwrap_or(0);
                    let parts = t["cache_read"].as_u64().unwrap_or(0)
                        + t["cache_write"].as_u64().unwrap_or(0);
                    assert!(parts <= input, "{name}: cache tokens exceed input");
                    let out = t["output"].as_u64().unwrap_or(0);
                    assert!(
                        t["reasoning"].as_u64().unwrap_or(0) <= out,
                        "{name}: reasoning exceeds output"
                    );
                }
            }
        } else if name.ends_with(".jsonl") {
            for (i, line) in fs::read_to_string(p).expect("read").lines().enumerate() {
                let parsed = serde_json::from_str::<J>(line);
                assert!(parsed.is_ok(), "{name}:{i}: {parsed:?}");
            }
        }
    }
}

#[test]
fn index_covers_all_forty_scenarios() {
    let idx: J = serde_json::from_slice(&fs::read(corpus_dir().join("index.json")).expect("index"))
        .expect("json");
    let fixtures = idx["fixtures"].as_array().expect("fixtures");
    for s in SCENARIOS {
        assert!(
            fixtures
                .iter()
                .any(|f| f["scenario"].as_u64() == Some(u64::from(s.number))),
            "scenario {} missing from index",
            s.number
        );
    }
}
