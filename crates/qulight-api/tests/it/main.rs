//! Integration tests of the query API, in one test binary (see CONTRIBUTING.md, "Tests").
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

mod api;
mod bench;
mod delete;
mod digest;
mod errors;
mod expanded_views;
mod just_sent;
mod leftovers;
mod limits;
mod search_time;
mod session_pages;
mod stall;
mod tail;
mod token_overflow;
mod view_bound;
