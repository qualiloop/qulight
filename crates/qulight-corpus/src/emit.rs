//! Rendered output: OTLP requests, JSON documents, JSON lines, text and raw bytes.

use std::fs;
use std::io;
use std::path::Path;

use prost::Message as _;
use serde_json::Value as J;

use crate::otlp::{
    ExportLogsServiceRequest, ExportMetricsServiceRequest, ExportTraceServiceRequest, MetricData,
    json,
};

/// One payload a source sends or writes.
#[derive(Debug, Clone)]
pub enum Payload {
    /// OTLP `/v1/traces` request.
    Traces(ExportTraceServiceRequest),
    /// OTLP `/v1/logs` request.
    Logs(ExportLogsServiceRequest),
    /// OTLP `/v1/metrics` request.
    Metrics(ExportMetricsServiceRequest),
    /// A JSON document (hook stdin, proprietary export body, task file).
    Json(J),
    /// A JSON Lines file (transcripts, rollouts, analytics logs).
    JsonLines(Vec<J>),
    /// A text file (chat history markdown).
    Text(String),
    /// Raw bytes (malformed or compressed bodies).
    Raw(Vec<u8>),
}

/// A named payload. The name is a relative path without extension for OTLP and JSON
/// payloads, and with extension for text and raw payloads.
#[derive(Debug, Clone)]
pub struct Item {
    /// Relative name.
    pub name: String,
    /// Payload.
    pub payload: Payload,
}

/// Everything one rendering produced, in arrival order.
#[derive(Debug, Clone, Default)]
pub struct Bundle {
    /// Items in the order a receiver would get them.
    pub items: Vec<Item>,
}

/// Record counts per signal.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    /// Spans.
    pub spans: u64,
    /// Log records.
    pub log_records: u64,
    /// Metric data points.
    pub metric_points: u64,
    /// Non-OTLP records (hook payloads, JSON lines, documents).
    pub other_records: u64,
}

impl Counts {
    /// Field-wise sum.
    pub fn add(&mut self, o: &Self) {
        self.spans += o.spans;
        self.log_records += o.log_records;
        self.metric_points += o.metric_points;
        self.other_records += o.other_records;
    }
}

impl Bundle {
    /// Add an item.
    pub fn push(&mut self, name: impl Into<String>, payload: Payload) {
        self.items.push(Item {
            name: name.into(),
            payload,
        });
    }

    /// Record counts.
    #[must_use]
    pub fn counts(&self) -> Counts {
        let mut c = Counts::default();
        for it in &self.items {
            c.add(&payload_counts(&it.payload));
        }
        c
    }

    /// Write the bundle as fixture files under `dir`: OTLP payloads as pretty OTLP/JSON
    /// (`.json`) and protobuf (`.pb`), JSON as pretty `.json`, JSON lines as `.jsonl`.
    ///
    /// # Errors
    ///
    /// Any file system error.
    pub fn write_fixture(&self, dir: &Path) -> io::Result<Vec<String>> {
        let mut written = Vec::new();
        for (rel, bytes) in self.files()? {
            let path = dir.join(&rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&path, bytes)?;
            written.push(rel);
        }
        Ok(written)
    }

    /// The files [`Self::write_fixture`] would write, as relative path and bytes.
    ///
    /// # Errors
    ///
    /// A JSON encoding error.
    pub fn files(&self) -> io::Result<Vec<(String, Vec<u8>)>> {
        let mut out = Vec::new();
        for it in &self.items {
            out.extend(fixture_files(it)?);
        }
        Ok(out)
    }
}

/// Counts of one payload.
#[must_use]
pub fn payload_counts(p: &Payload) -> Counts {
    let mut c = Counts::default();
    match p {
        Payload::Traces(r) => {
            c.spans = r
                .resource_spans
                .iter()
                .flat_map(|x| &x.scope_spans)
                .map(|s| s.spans.len() as u64)
                .sum();
        }
        Payload::Logs(r) => {
            c.log_records = r
                .resource_logs
                .iter()
                .flat_map(|x| &x.scope_logs)
                .map(|s| s.log_records.len() as u64)
                .sum();
        }
        Payload::Metrics(r) => {
            c.metric_points = r
                .resource_metrics
                .iter()
                .flat_map(|x| &x.scope_metrics)
                .flat_map(|s| &s.metrics)
                .map(|m| match &m.data {
                    Some(MetricData::Gauge(g)) => g.data_points.len() as u64,
                    Some(MetricData::Sum(s)) => s.data_points.len() as u64,
                    Some(MetricData::Histogram(h)) => h.data_points.len() as u64,
                    None => 0,
                })
                .sum();
        }
        Payload::JsonLines(l) => c.other_records = l.len() as u64,
        Payload::Json(_) | Payload::Text(_) | Payload::Raw(_) => c.other_records = 1,
    }
    c
}

/// Pretty JSON text with a trailing newline.
#[must_use]
pub fn pretty(v: &J) -> Vec<u8> {
    let mut s = serde_json::to_string_pretty(v).unwrap_or_default();
    s.push('\n');
    s.into_bytes()
}

fn fixture_files(it: &Item) -> io::Result<Vec<(String, Vec<u8>)>> {
    let n = &it.name;
    Ok(match &it.payload {
        Payload::Traces(r) => vec![
            (format!("{n}.json"), pretty(&json::traces(r))),
            (format!("{n}.pb"), r.encode_to_vec()),
        ],
        Payload::Logs(r) => vec![
            (format!("{n}.json"), pretty(&json::logs(r))),
            (format!("{n}.pb"), r.encode_to_vec()),
        ],
        Payload::Metrics(r) => vec![
            (format!("{n}.json"), pretty(&json::metrics(r))),
            (format!("{n}.pb"), r.encode_to_vec()),
        ],
        Payload::Json(v) => vec![(format!("{n}.json"), pretty(v))],
        Payload::JsonLines(lines) => {
            let mut out = Vec::new();
            for l in lines {
                out.extend(serde_json::to_vec(l).map_err(io::Error::other)?);
                out.push(b'\n');
            }
            vec![(format!("{n}.jsonl"), out)]
        }
        Payload::Text(t) => vec![(n.clone(), t.clone().into_bytes())],
        Payload::Raw(b) => vec![(n.clone(), b.clone())],
    })
}
