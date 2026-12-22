//! End-to-end tests of the `qulight` binary, in one test binary (see CONTRIBUTING.md, "Tests").
//!
//! Each file next to this one is a module of this binary: add `mod name;` here for a
//! new test file, so the crate keeps one test binary (one link step).

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "test code fails loudly and uses small numbers; the shared helpers in common/"
)]

#[path = "../common/mod.rs"]
mod common;

mod agents;
mod cli;
mod hook;
mod import;
mod serve;
mod service;
