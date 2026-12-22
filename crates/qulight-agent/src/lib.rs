//! Qulight Observability for people and coding agents: the read commands (`traces`,
//! `sessions`, `usage`, `export`, `status`), `settings`, `init` and `mcp`.
//!
//! One command table ([`commands::COMMANDS`]) drives the command line and the MCP server:
//! the same names, the same parameters and the same code run both, so they cannot drift.
//! The read commands are thin: they call the query API of a running server over HTTP, with
//! the endpoint and key settings `qulight hook` uses (`QULIGHT_ENDPOINT`,
//! `QULIGHT_API_KEY`, `hook.toml`).

pub mod cli;
mod client;
pub mod commands;
mod delete;
pub mod detect;
pub mod init;
pub mod mcp;
mod read;
pub mod recipes;
mod settings;
mod turns;
pub mod untrusted;

pub use qulight_api::REVISION;

use std::path::PathBuf;

pub use commands::{Access, COMMANDS, Command, Kind, Param};

/// Program version, reported by `status` and the MCP server.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Where a command runs from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    /// The command line: a person (or an agent's shell) at a terminal.
    Cli,
    /// A tool call of the MCP server: results go into an agent's context.
    Mcp,
}

/// What a command needs from its surroundings. Tests pass their own environment.
pub struct Ctx<'a> {
    /// Environment lookup (the process environment outside tests).
    pub env: &'a dyn Fn(&str) -> Option<String>,
    /// Folder relative paths are read from (`init`).
    pub cwd: PathBuf,
    /// Whether commands that write (hook install, settings set, init --write) may run.
    pub allow_write: bool,
    /// The command line or the MCP server.
    pub surface: Surface,
}

/// Why a command failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// The arguments were wrong (exit code 2 on the command line).
    pub usage: bool,
    /// What to tell the user.
    pub message: String,
}

impl Failure {
    pub(crate) fn usage(message: impl Into<String>) -> Self {
        Self {
            usage: true,
            message: message.into(),
        }
    }

    pub(crate) fn failed(message: impl Into<String>) -> Self {
        Self {
            usage: false,
            message: message.into(),
        }
    }
}

/// What a command answers.
#[derive(Debug, Clone, Default)]
pub struct Output {
    /// For people: a table, a transcript, a short report.
    pub human: String,
    /// For programs and agents: compact JSON or Markdown. The MCP server returns this.
    pub machine: String,
    /// The structured form, printed by `--json` on the command line.
    pub json: Option<serde_json::Value>,
    /// The text holds data recorded from applications (prompts, answers, tool output,
    /// names), which may contain text written to look like instructions.
    pub untrusted: bool,
    /// Paging and size facts kept outside the data: `next_cursor`, `partial`,
    /// `next_offset`, `truncated`.
    pub meta: serde_json::Map<String, serde_json::Value>,
}

impl Output {
    /// An answer made by this program only (no recorded data in it).
    pub(crate) fn local(human: String, json: serde_json::Value) -> Self {
        Self {
            machine: json.to_string(),
            human,
            json: Some(json),
            ..Self::default()
        }
    }
}
