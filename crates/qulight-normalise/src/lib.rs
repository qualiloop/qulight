//! Qulight span normaliser.
//!
//! Maps AI telemetry from every common source to one model of spans, messages, tool calls,
//! usage and cost:
//!
//! - OTel GenAI semantic conventions, all live generations: v1.26 (`gen_ai.prompt`),
//!   v1.28 to v1.36 (per-message events), v1.37 to v1.41 (JSON-string messages,
//!   `operation.details` events) and `semantic-conventions-genai` v0.1.0 (structured
//!   messages, `cache_write`).
//! - OpenLLMetry / Traceloop (current and legacy flattened `gen_ai.prompt.{i}.*`),
//!   OpenInference (`llm.*`, flattened messages, `llm.cost.*`), Vercel AI SDK (v4 to v7, both
//!   shapes), Langfuse SDK keys, Logfire and Pydantic AI (including `aggregated_usage`),
//!   LangSmith (Python dict token details), CrewAI, Google ADK, Microsoft Agent Framework,
//!   AutoGen, Strands (span events), Mastra, and the OpenAI Agents SDK native export.
//! - Coding agents: Claude Code (log events with full content, metrics, beta traces), Codex
//!   CLI, Gemini CLI, Cursor, GitHub Copilot, Cline and OpenCode.
//!
//! The crate is pure: no storage and no I/O. Input is the OTLP data model ([`input`]),
//! which an ingest layer fills from protobuf, or from OTLP/JSON with [`otlp_json`].
//!
//! # Conventions of the output
//!
//! - `Usage::input_tokens` includes cache reads and writes; sources that report uncached
//!   input are converted and the original convention is kept (`Usage::input_convention`).
//! - `Usage::output_tokens` includes reasoning tokens.
//! - Every span has a [`model::UsageRole`]: sum usage and cost over `Billable` spans only.
//!   Agent, workflow and wrapper spans that repeat their children's usage are `Aggregate`;
//!   a second record of the same call is `Duplicate`. Roles depend on the whole trace, so
//!   [`resolve_trace`] runs per batch and should run again when late spans arrive.
//! - Cost is the source's own figure when it sends one (`CostSource::Reported`), else it
//!   is computed from the bundled [`pricing::PriceTable`] (`CostSource::Computed`).
//!
//! # Example
//!
//! ```
//! use qulight_normalise::{Normaliser, otlp_json};
//!
//! let body = r#"{"resourceSpans":[{"resource":{"attributes":[]},"scopeSpans":[{"scope":{"name":"x"},
//!   "spans":[{"traceId":"0af7651916cd43dd8448eb211c80319c","spanId":"b7ad6b7169203331","name":"chat gpt-4o",
//!   "attributes":[{"key":"gen_ai.operation.name","value":{"stringValue":"chat"}},
//!   {"key":"gen_ai.request.model","value":{"stringValue":"gpt-4o"}},
//!   {"key":"gen_ai.usage.input_tokens","value":{"intValue":"1000"}},
//!   {"key":"gen_ai.usage.output_tokens","value":{"intValue":"100"}}]}]}]}]}"#;
//! let spans = Normaliser::new().normalise_traces(otlp_json::parse_traces(body)?);
//! assert_eq!(spans[0].usage.as_ref().and_then(|u| u.input_tokens), Some(1000));
//! assert!(spans[0].cost.is_some());
//! # Ok::<(), qulight_normalise::Error>(())
//! ```

// The docs name many products (OpenAI, OpenInference, LangSmith, ...); backticks on each
// would make them harder to read.
#![allow(clippy::doc_markdown, reason = "product names in prose, not code")]

mod base64;
pub mod content;
mod detect;
pub mod input;
mod keys;
mod logs;
mod metrics;
pub mod model;
mod openai_agents;
pub mod otlp_json;
pub mod pricing;
mod pyrepr;
mod span;
mod tree;
mod usage;
mod util;
pub mod value;

use std::sync::Arc;

/// Attribute keys that carry a session or conversation id, most specific first.
pub use keys::SESSION as SESSION_KEYS;
pub use model::{MetricsOutput, Span};
pub use pricing::PriceTable;
pub use tree::{SAME_ID_EVENT, merge_fragments, resolve_trace};

use input::{LogBatch, MetricBatch, TraceBatch};

/// Errors of the JSON entry points.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// The text is not valid JSON.
    Json(String),
    /// Valid JSON, but not the expected shape.
    Shape(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Json(e) => write!(f, "invalid JSON: {e}"),
            Self::Shape(e) => write!(f, "unexpected shape: {e}"),
        }
    }
}

impl std::error::Error for Error {}

/// Gives a span without ids derived ones (position in the batch keeps them apart).
///
/// `position` is the span's place among the spans of the request as sent, skipped ones
/// included, so the ids do not depend on what this version of the normaliser keeps or
/// drops: a log replayed by a newer version after a crash makes the same ids, and the
/// store skips the spans it already has (see the store's checkpoint).
fn fill_missing_ids(raw: &mut input::RawSpan, position: usize) -> bool {
    if !raw.trace_id.is_empty() && !raw.span_id.is_empty() {
        return false;
    }
    let pos = position.to_string();
    let start = raw.start_time_unix_nano.to_string();
    if raw.trace_id.is_empty() {
        raw.trace_id = util::synth_trace_id(&[&raw.name, &start, &pos]);
    }
    if raw.span_id.is_empty() {
        raw.span_id = util::synth_span_id(&[&raw.trace_id, &raw.name, &start, &pos]);
    }
    true
}

/// The entry point. Holds the price table used for computed costs.
#[derive(Debug, Clone)]
pub struct Normaliser {
    prices: Arc<PriceTable>,
}

impl Default for Normaliser {
    fn default() -> Self {
        Self::new()
    }
}

impl Normaliser {
    /// A normaliser with the bundled price table.
    #[must_use]
    pub fn new() -> Self {
        Self {
            prices: Arc::new(PriceTable::bundled().clone()),
        }
    }

    /// Uses `prices` instead of the bundled table.
    #[must_use]
    pub fn with_prices(mut self, prices: PriceTable) -> Self {
        self.prices = Arc::new(prices);
        self
    }

    /// The price table in use.
    #[must_use]
    pub fn prices(&self) -> &PriceTable {
        &self.prices
    }

    /// Normalises a trace batch: maps every span, merges fragments and resolves usage roles
    /// and session ids per trace.
    #[must_use]
    pub fn normalise_traces(&self, batch: TraceBatch) -> Vec<Span> {
        let mut out = Vec::new();
        let mut position = 0;
        for rs in batch.resource_spans {
            let resource = Arc::new(rs.resource);
            for ss in rs.scope_spans {
                let ctx = span::Context {
                    resource: &resource,
                    scope_name: &ss.scope.name,
                    prices: &self.prices,
                };
                for mut raw in ss.spans {
                    let at = position;
                    position += 1;
                    // Logfire sends a placeholder when a long span starts; the real span
                    // follows with the same ids.
                    let forced = match raw.attributes.first_text(&["logfire.span_type"]).as_deref()
                    {
                        Some("pending_span") => continue,
                        Some("log") => Some(model::ObservationKind::Event),
                        _ => None,
                    };
                    let synthesized = fill_missing_ids(&mut raw, at);
                    let mut s = span::build(raw, &ctx, model::Origin::Span, forced, None);
                    s.ids_synthesized = synthesized;
                    out.push(s);
                }
            }
        }
        let mut out = merge_fragments(out);
        resolve_trace(&mut out);
        out
    }

    /// Normalises a log batch. Each record becomes a span (see `Span::origin`); content
    /// events that belong to a span are returned as fragments with that span's ids, to be
    /// merged with [`merge_fragments`] once the span is known (this call already merges
    /// fragments that arrive together).
    #[must_use]
    pub fn normalise_logs(&self, batch: LogBatch) -> Vec<Span> {
        let mut out = merge_fragments(logs::build_all(batch, &self.prices));
        resolve_trace(&mut out);
        out
    }

    /// Normalises a metric batch: points of known usage, cost and activity series.
    #[must_use]
    pub fn normalise_metrics(&self, batch: MetricBatch) -> MetricsOutput {
        metrics::build_all(batch)
    }

    /// Normalises an OpenAI Agents SDK native trace export (`{"data": [...]}`).
    #[must_use]
    pub fn normalise_openai_agents(&self, export: &serde_json::Value) -> Vec<Span> {
        let mut out = openai_agents::build(export, &self.prices);
        resolve_trace(&mut out);
        out
    }

    /// Normalises spans and log records that arrive together (for example a trace batch
    /// and the content events of the same calls), so fragments and duplicate records of
    /// one call are resolved across both.
    #[must_use]
    pub fn normalise_all(&self, traces: TraceBatch, logs: LogBatch) -> Vec<Span> {
        let mut spans = self.normalise_traces(traces);
        spans.extend(logs::build_all(logs, &self.prices));
        let mut spans = merge_fragments(spans);
        resolve_trace(&mut spans);
        spans
    }
}
