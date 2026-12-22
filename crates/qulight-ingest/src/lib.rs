//! OTLP ingest for Qulight Observability: `qulight serve` and `qulight key`.
//!
//! Accepts OTLP traces, logs and metrics over HTTP (protobuf and JSON, gzip and zstd) and
//! gRPC, authenticates each request against the project API keys in the catalog, checks it
//! (answering with OTLP partial success where items are rejected), and appends the raw
//! request to the write-ahead log, synced to disk before the response.

pub mod cli;
pub mod config;
pub mod health;
pub mod server;

mod body;
mod cost;
mod fast;
mod grpc;
mod heap;
mod idle;
mod log;
mod otlp;
mod pressure;
mod split;
mod storage_api;
mod tiering;

#[cfg(test)]
mod decoder_props;

pub use config::{AuthMode, BacklogLimit, Config, SettingDoc, settings};
pub use server::{Running, StartError, start, start_with_faults};
