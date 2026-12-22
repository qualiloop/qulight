//! Integration tests of the storage engine, in one test binary (see CONTRIBUTING.md, "Tests").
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

mod backup;
mod bad_day;
mod calls_twice;
mod crash;
mod delete;
mod drop_race;
mod drop_race_log;
mod engine;
mod follow_ups;
mod format_v1;
mod late_spans;
mod leftovers;
mod past_retention;
mod props;
mod remote_hashes;
mod replay_upgrade;
mod scan;
mod size_cap;
mod text_search;
mod tier;
