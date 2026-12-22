//! Integration tests of the write-ahead log, in one test binary (see CONTRIBUTING.md, "Tests").
//!
//! Each file next to this one is a module of this binary: add `mod name;` here for a
//! new test file, so the crate keeps one test binary (one link step).

mod faults;
mod limit_change;
mod rotation;
mod wal;
