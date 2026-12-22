//! Qulight Observability test corpus generator.
//!
//! Builds realistic, deterministic OTLP traces, logs and metrics (plus hook payloads and
//! local session files) for the following sources:
//! OpenTelemetry GenAI semconv generations, OpenLLMetry, OpenInference, Vercel AI SDK,
//! Langfuse, Logfire and Pydantic AI, agent frameworks and coding agents.
//!
//! Two uses:
//!
//! - **Fixtures** ([`scenarios`]): one small, committed bundle per scenario, with the
//!   values a correct normaliser must extract (`expected.json`). Used by normaliser tests.
//! - **Volume** ([`volume`]): a stream of sessions from a weighted mix of sources and
//!   workloads at a chosen span count (up to 10M spans a month and beyond), for the storage
//!   bake-off.
//!
//! All records are synthetic. Output
//! depends only on the seed and the generator version.

#![allow(
    clippy::doc_markdown,
    reason = "docs quote many vendor attribute keys and product names that are not code"
)]
#![allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "render options are passed by reference so they can grow without API churn"
)]

pub mod emit;
pub mod expected;
pub mod model;
pub mod otlp;
pub mod price;
pub mod rng;
pub mod scenarios;
pub mod sources;
pub mod text;
pub mod time;
pub mod volume;
pub mod workload;
