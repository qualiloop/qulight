//! Integration tests of the ingest server, in one test binary (see CONTRIBUTING.md, "Tests").
//!
//! Each file next to this one is a module of this binary: add `mod name;` here for a
//! new test file, so the crate keeps one test binary (one link step).

mod frames;
mod query_api;
mod server;
mod storage;
mod tls;
mod wal_pressure;
#[cfg(feature = "ui")]
mod web_ui;
