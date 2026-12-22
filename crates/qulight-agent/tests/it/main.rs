//! Tests of `qulight-agent`: the command table, the read commands, settings, init and the
//! MCP server, against a fake server (one test binary, see CONTRIBUTING.md, "Tests").

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    reason = "test code fails loudly"
)]

#[path = "../common/mod.rs"]
mod common;

mod commands;
mod delete;
mod init;
mod mcp;
mod read;
mod settings;
