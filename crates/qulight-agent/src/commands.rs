//! The command table: every `qulight` command, whether an agent may run it through MCP, and
//! its parameters. The command line, its help, the MCP tool list and the docs are all made
//! from this table.

use serde_json::{Map, Value};

use crate::{Ctx, Failure, Output, Surface, init, read, settings};

/// Who may run a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Command line only: not an MCP tool.
    Cli,
    /// Reads only. An MCP tool in every mode.
    Read,
    /// Changes files on this machine. An MCP tool only with `qulight mcp --allow-write`.
    Write,
}

/// A parameter's type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Any text.
    Str,
    /// A whole number.
    Int,
    /// A number.
    Num,
    /// true or false; on the command line a flag without a value.
    Bool,
    /// One of a fixed list.
    OneOf(&'static [&'static str]),
}

/// One parameter of a command.
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent facts about a parameter, read from a const table"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Param {
    /// Name: `snake_case` in MCP, `--kebab-case` on the command line.
    pub name: &'static str,
    /// Type.
    pub kind: Kind,
    /// What it does.
    pub doc: &'static str,
    /// Must be given.
    pub required: bool,
    /// Given without a flag name on the command line, in table order.
    pub positional: bool,
    /// Passed to the query API as a query parameter of the same name.
    pub api: bool,
    /// Setting it makes the command write: refused unless writes are allowed.
    pub writes: bool,
    /// Command line only (a local file path, for example): not offered to agents.
    pub cli_only: bool,
}

impl Param {
    const fn new(name: &'static str, kind: Kind, doc: &'static str) -> Self {
        Self {
            name,
            kind,
            doc,
            required: false,
            positional: false,
            api: false,
            writes: false,
            cli_only: false,
        }
    }

    const fn positional(mut self) -> Self {
        self.required = true;
        self.positional = true;
        self
    }

    const fn writes(mut self) -> Self {
        self.writes = true;
        self
    }

    const fn cli_only(mut self) -> Self {
        self.cli_only = true;
        self
    }

    const fn api(mut self) -> Self {
        self.api = true;
        self
    }

    /// The command line flag, `--name-like-this`.
    #[must_use]
    pub fn flag(&self) -> String {
        format!("--{}", self.name.replace('_', "-"))
    }
}

/// One command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Command {
    /// The words after `qulight`, like `traces list`. The MCP tool name is the same with
    /// `_` for spaces.
    pub words: &'static str,
    /// One line on what it does.
    pub summary: &'static str,
    /// Command line only, read, or write.
    pub access: Access,
    /// More for agents (the MCP tool description) and `--help`.
    pub doc: &'static str,
    /// Query API route whose parameters the command takes (`/api/v1/traces`).
    pub route: Option<&'static str>,
    /// Parameters beyond the route's; one with a route parameter's name replaces it.
    pub params: &'static [Param],
}

const OFFSET: Param = Param::new(
    "offset",
    Kind::Int,
    "Byte offset to start the text at, for reading a long answer in parts: pass the `next_offset` of the previous part.",
);
const MAX_BYTES: Param = Param::new(
    "max_bytes",
    Kind::Int,
    "Most bytes of text to return (MCP default 48000, at most 1000000). Longer answers are cut on a character boundary and say where the next part starts.",
);
const VIEW_FORMAT: Param = Param::new(
    "format",
    Kind::OneOf(&["markdown", "json"]),
    "`markdown` (default): a readable transcript. `json`: spans, content stored once and the rebuilt conversation.",
);
const OUT_FILE: Param = Param::new(
    "out",
    Kind::Str,
    "Write to this file instead of standard output (needed for parquet).",
)
.cli_only();
const CONFIG_FILE: Param = Param::new(
    "config",
    Kind::Str,
    "Server config file (default: QULIGHT_CONFIG, else qulight/qulight.toml in the user config folder).",
)
.cli_only();

const HOOK_AGENT: Param = Param::new(
    "agent",
    Kind::OneOf(&[
        "claude-code",
        "codex",
        "gemini",
        "cursor",
        "copilot",
        "cline",
        "opencode",
    ]),
    "The coding agent.",
)
.positional();
const HOOK_SCOPE: Param = Param::new(
    "scope",
    Kind::OneOf(&["user", "project"]),
    "`user` (default): the user's own agent config. `project`: the config in project_dir.",
);
const HOOK_PROJECT_DIR: Param = Param::new(
    "project_dir",
    Kind::Str,
    "Project folder for scope `project` (default: the current folder).",
);
const HOOK_DRY_RUN: Param = Param::new(
    "dry_run",
    Kind::Bool,
    "Show the files it would write and write nothing.",
);

const SORT: Param = Param::new(
    "sort",
    Kind::OneOf(&[
        "start", "name", "spans", "duration", "tokens", "cost", "errors",
    ]),
    "Sort the rows of this page by a column (the web UI does the same with the rows it loaded). The API lists newest first; sorting a whole range would read all of it, so ask for a bigger `limit` to sort more rows.",
);
const ORDER: Param = Param::new(
    "order",
    Kind::OneOf(&["desc", "asc"]),
    "With `sort`: `desc` (default, biggest or newest first) or `asc`.",
);
/// The quick ranges of the web UI.
pub(crate) const RANGES: &[(&str, u64)] = &[
    ("1h", 3_600_000),
    ("24h", 86_400_000),
    ("7d", 7 * 86_400_000),
    ("30d", 30 * 86_400_000),
];
const RANGE: Param = Param::new(
    "range",
    Kind::OneOf(&["1h", "24h", "7d", "30d"]),
    "The last hour, 24 hours, 7 days or 30 days, like the web UI's range buttons: sets `from` to that long before now. Not together with `from`.",
);
const SESSION_ID: Param = Param::new("session_id", Kind::Str, "Session id.").positional();

/// What `delete` takes: the selectors of `DELETE /api/v1/traces` most deletes need.
const DELETE_PARAMS: &[Param] = &[
    Param::new(
        "trace_id",
        Kind::Str,
        "Trace id (32 hex characters); give it again or comma-separate for several, at most 500.",
    )
    .api(),
    Param::new(
        "session_id",
        Kind::Str,
        "Every trace of this session.",
    )
    .api(),
    Param::new("user", Kind::Str, "Every trace of this user id.").api(),
    Param::new(
        "source",
        Kind::Str,
        "Every trace from this source (`claude-code`, `openinference`, ...).",
    )
    .api(),
    Param::new(
        "service",
        Kind::Str,
        "Every trace from this service (`service.name`).",
    )
    .api(),
    Param::new("model", Kind::Str, "Traces with a call to this model.").api(),
    Param::new(
        "q",
        Kind::Str,
        "Traces whose content holds this text (a leaked secret, for example).",
    )
    .api(),
    Param::new(
        "from",
        Kind::Str,
        "Only traces that start at or after this time (RFC 3339, YYYY-MM-DD or Unix ms). Default: all time.",
    )
    .api(),
    Param::new(
        "to",
        Kind::Str,
        "Only traces that start before this time. Default: all time.",
    )
    .api(),
    Param::new(
        "all",
        Kind::Bool,
        "Delete all of the project's data, every day.",
    )
    .api(),
    Param::new(
        "dry_run",
        Kind::Bool,
        "Only count what would be deleted.",
    )
    .api(),
    Param::new(
        "purge",
        Kind::Bool,
        "Also remove the data from disk now (slower) instead of within the hour.",
    )
    .api(),
    Param::new(
        "yes",
        Kind::Bool,
        "Delete without asking. Without it the command line shows the count and asks, and MCP only counts.",
    ),
];

/// Every command, in help order.
pub const COMMANDS: &[Command] = &[
    Command {
        words: "serve",
        summary: "Run the OTLP ingest server",
        access: Access::Cli,
        doc: "Runs the server until stopped; start it yourself.",
        route: None,
        params: &[],
    },
    Command {
        words: "fake-model",
        summary: "Run a loopback model fixture for offline tests",
        access: Access::Cli,
        doc: "Local test fixture. Only use dummy credentials and stubbed tools.",
        route: None,
        params: &[],
    },
    Command {
        words: "update",
        summary: "Check for a stable release or install it and restart the login service",
        access: Access::Cli,
        doc: "Use qulight update --check to see the latest version without installing it.",
        route: None,
        params: &[],
    },
    Command {
        words: "service",
        summary: "Start the server at login on this computer (install, uninstall, status)",
        access: Access::Cli,
        doc: "Command line only: it changes what this computer starts at login.",
        route: None,
        params: &[],
    },
    Command {
        words:"doctor",
        summary:"Diagnose missing traces without sending data or changing settings",
        access:Access::Read,
        doc:"Check server health, read access, recent traffic, storage pressure and retention. Optional service filter. Does not contact the application.",
        route:None,
        params:&[Param::new("service",Kind::Str,"Look for this service within the last seven days.")],
    },
    Command {
        words: "status",
        summary: "Show whether the server is reachable, its version and the project read",
        access: Access::Read,
        doc: "Checks the server at QULIGHT_ENDPOINT (default http://127.0.0.1:4318): reachable, version, the project the key reads, and whether reads need a key.",
        route: None,
        params: &[],
    },
    Command {
        words: "traces list",
        summary: "List and search traces, newest first",
        access: Access::Read,
        doc: "Traces with totals (tokens, cost, models, errors), newest first. Filters match spans of the trace; `q` searches the content (with `q_match=word`, whole words, much faster over a long range; the answer's `search_path` says whether the word index was used), `q_all`, `q_not` and `q_regex` add more text conditions on the whole trace. Default range: the last 7 days (`range` for another, or `from` and `to`). Pass `next_cursor` back as `cursor` for the next page; with text conditions, keep asking while `partial` is true. `usage` without `group_by` gives the number of traces in a range (`trace_count`).",
        route: Some("/api/v1/traces"),
        params: &[RANGE, SORT, ORDER],
    },
    Command {
        words: "traces show",
        summary: "Read one trace: its conversation and spans",
        access: Access::Read,
        doc: "One trace as a Markdown transcript (summary, conversations, span table) or as JSON. Long answers come in parts: pass `next_offset` as `offset`.",
        route: Some("/api/v1/traces/{trace_id}"),
        params: &[VIEW_FORMAT, OFFSET, MAX_BYTES],
    },
    Command {
        words: "sessions list",
        summary: "List and search sessions, newest first",
        access: Access::Read,
        doc: "Sessions (conversations, coding-agent sessions) with totals over the range, newest first. Same filters, sorting and paging as traces list.",
        route: Some("/api/v1/sessions"),
        params: &[RANGE, SORT, ORDER],
    },
    Command {
        words: "sessions show",
        summary: "Read one session: its full message history",
        access: Access::Read,
        doc: "One session as a Markdown transcript (every trace, the whole message history) or as JSON. Long answers come in parts: pass `next_offset` as `offset`. A session too large for one answer is read in pages, as the web UI does: `limit` (traces per page) or `cursor` give JSON, and `next_cursor` names the next page.",
        route: Some("/api/v1/sessions/{session_id}"),
        params: &[VIEW_FORMAT, OFFSET, MAX_BYTES],
    },
    Command {
        words: "sessions turns",
        summary: "List the turns of a session: prompt, reply, tools, tokens, cost",
        access: Access::Read,
        doc: "The Turns tab of the web UI: the session's traces joined into turns (coding agents split one turn over several trace ids), each with the prompt, the last reply, the tools used and its totals, then a total row. Reads the session in pages, so large sessions work too.",
        route: None,
        params: &[SESSION_ID, MAX_BYTES],
    },
    Command {
        words: "usage",
        summary: "Token and cost totals, grouped",
        access: Access::Read,
        doc: "Billable tokens and cost of the spans the filters select, with the number of spans, as one total (which also counts the traces) or grouped (`group_by=model`, `day,model`, ...; each group counts its traces). The web UI's dashboard reads `day,model` and `service,source`.",
        route: Some("/api/v1/usage"),
        params: &[RANGE],
    },
    Command {
        words: "export",
        summary: "Export spans with their content (JSON Lines, OTLP/JSON, Parquet)",
        access: Access::Read,
        doc: "Every span the filters select with its content. `trace_id` and `session_id` take several ids (comma-separated or given again), as when exporting rows selected in the web UI. Through MCP the text is cut at max_bytes (narrow the filters, or pass `offset`); parquet is command line only.",
        route: Some("/api/v1/export"),
        params: &[RANGE, OFFSET, MAX_BYTES, OUT_FILE],
    },
    Command {
        words: "tail",
        summary: "Show new spans as they are stored (the web UI's Live view)",
        access: Access::Read,
        doc: "New spans of the project as they arrive, filtered by span fields, without content. On the command line it runs until stopped (Ctrl+C) or for `seconds`. Through MCP it waits `seconds` (default 10, at most 60) and returns the spans that came, at most `limit` (default 200).",
        route: Some("/api/v1/tail"),
        params: &[
            Param::new(
                "seconds",
                Kind::Int,
                "How long to wait for spans (MCP: default 10, at most 60; command line: until stopped).",
            ),
            Param::new(
                "limit",
                Kind::Int,
                "Stop after this many spans (MCP: default 200, at most 2000).",
            ),
        ],
    },
    Command {
        words: "storage",
        summary: "Show disk use, the size cap and retention per project (the web UI's Storage view)",
        access: Access::Read,
        doc: "Disk use against the size cap, remote (tiered) bytes, days deleted for size, the write-ahead log, and per project its days, retention and oldest and newest day. Sizes and dates only, never content. With a key it covers the key's project.",
        route: None,
        params: &[],
    },
    Command {
        words: "delete",
        summary: "Delete traces by id, session, user, source, service, text or time, or a whole project",
        access: Access::Write,
        doc: "Deletes whole traces of the project the key belongs to: every trace that matches all the selectors given (over all time unless `from` or `to` is given), or `all`. First counts them and asks: `dry_run` only counts, `yes` skips the question. Through MCP it only counts unless `yes` is true: show the user the count and ask before calling again. Deleted traces disappear from every view, list, usage total and export at once, and from disk within an hour (or at once with `purge`). Cannot be undone. Needs a key with scope admin, or no key on the server's own machine.",
        route: None,
        params: DELETE_PARAMS,
    },
    Command {
        words: "purge",
        summary: "Remove deleted data from disk now (for a leaked secret)",
        access: Access::Write,
        doc: "Writes the days holding deleted traces again now, so their data is gone from disk, instead of within the hour. Only removes what was already deleted. Needs the same key as delete.",
        route: None,
        params: &[Param::new(
            "day",
            Kind::Str,
            "Only this day (YYYY-MM-DD, UTC). Default: every day with deleted data still on disk.",
        )
        .api()],
    },
    Command {
        words: "init",
        summary: "Plan the tracing setup of a project: server, key, SDKs, packages, env vars",
        access: Access::Read,
        doc: "Finds the server, detects the language and LLM SDKs from the project files, and prints a plan: packages to add, a startup snippet and environment settings. The CLI can copy qulight.py on explicit request. Never installs packages. `write` adds the variables to .env (new lines only, other lines kept); `check` verifies server storage only. After running the app, supply `verify_trace` and `after_check` to confirm a fresh application span.",
        route: None,
        params: &[
            Param::new(
                "dir",
                Kind::Str,
                "Project folder (default: the current folder).",
            ),
            Param::new(
                "service",
                Kind::Str,
                "Service name the app reports (default: the folder name).",
            ),
            Param::new(
                "recipe",
                Kind::Str,
                "Use this recipe instead of the one picked for the SDK found (ids in the plan's `alternatives`).",
            ),
            Param::new(
                "write",
                Kind::Bool,
                "Add the variables to the env file (default .env): creates it or appends; existing lines are kept and never printed. On the command line it also makes an ingest key when the server needs one.",
            )
            .writes(),
            Param::new(
                "check",
                Kind::Bool,
                "Check server storage with a synthetic span under a separate service. Application tracing stays pending.",
            )
            .writes(),
            Param::new(
                "install_python",
                Kind::Bool,
                "Copy the bundled dependency-free qulight.py to the project. Never replaces a different file. CLI only.",
            )
            .cli_only(),
            Param::new("update_python", Kind::Bool, "Upgrade an unchanged known copy of qulight.py, saving a local rollback copy.").cli_only(),
            Param::new("rollback_python", Kind::Bool, "Restore the last saved Python module if both files are unchanged.").cli_only(),
            Param::new("expect_span", Kind::Str, "Require this exact operation span name instead of a model or agent span when verifying a trace."),
            Param::new("expect_models", Kind::Int, "Verify this exact number of model calls grouped under one parent operation in the application trace."),
            Param::new("expect_tool", Kind::Str, "Require a tool span with this exact name in the same turn."),
            Param::new("expect_session", Kind::Bool, "Require the turn to have a consistent session ID. The ID is never printed."),
            Param::new("verify_trace", Kind::Str, "Trace ID from the application run. Use with --after-check."),
            Param::new("after_check", Kind::Str, "Server check trace ID from the preceding init --check. Use with --verify-trace."),
            Param::new(
                "env_file",
                Kind::Str,
                "Env file to write (default .env in the project folder).",
            )
            .cli_only(),
        ],
    },
    Command {
        words: "settings show",
        summary: "Show the server settings and where each comes from",
        access: Access::Read,
        doc: "Every `qulight serve` setting with its value and source (config file, environment, default). Secrets are hidden.",
        route: None,
        params: &[CONFIG_FILE],
    },
    Command {
        words: "settings set",
        summary: "Change a server setting in the config file (restart to apply)",
        access: Access::Write,
        doc: "Writes one setting to the server's TOML config file, keeping the other lines, after checking the whole file the way `qulight serve` reads it. The running server is not changed: restart it to apply. auth, the listen addresses, the S3 bucket and endpoint and the S3 keys can only be set on the command line.",
        route: None,
        params: &[
            Param::new("key", Kind::Str, "Setting name, like retention_days.").positional(),
            Param::new("value", Kind::Str, "New value.").positional(),
            CONFIG_FILE,
        ],
    },
    Command {
        words: "key",
        summary: "Create, list and revoke API keys",
        access: Access::Cli,
        doc: "Command line only: a new key is a secret, which must not land in an agent's context, and revoking a key cannot be undone.",
        route: None,
        params: &[],
    },
    Command {
        words: "health",
        summary: "Check a running server (exit 0 if healthy, for container health checks)",
        access: Access::Cli,
        doc: "For container health checks; agents use status.",
        route: None,
        params: &[],
    },
    Command {
        words: "hook",
        summary: "Send coding-agent hook events (the agent runs this); see `qulight hook --help`",
        access: Access::Cli,
        doc: "Run by the coding agent for each hook event.",
        route: None,
        params: &[],
    },
    Command {
        words: "hook install",
        summary: "Add Qulight hooks to a coding agent's config, keeping its other hooks",
        access: Access::Write,
        doc: "Adds the hooks to the agent's config file (a backup is kept). Use dry_run to see the change first.",
        route: None,
        params: &[HOOK_AGENT, HOOK_SCOPE, HOOK_PROJECT_DIR, HOOK_DRY_RUN],
    },
    Command {
        words: "hook uninstall",
        summary: "Remove Qulight hooks from a coding agent's config",
        access: Access::Write,
        doc: "Removes only the Qulight hooks (a backup is kept).",
        route: None,
        params: &[HOOK_AGENT, HOOK_SCOPE, HOOK_PROJECT_DIR, HOOK_DRY_RUN],
    },
    Command {
        words: "hook status",
        summary: "Show the hook settings, spool and last errors",
        access: Access::Read,
        doc: "Endpoint, whether a key is set (never the key), config file, spool and recent hook errors.",
        route: None,
        params: &[],
    },
    Command {
        words: "import",
        summary: "Send coding-agent session files; see `qulight import --help`",
        access: Access::Cli,
        doc: "Reads many local files and sends them; run it yourself.",
        route: None,
        params: &[],
    },
    Command {
        words: "mcp",
        summary: "Run the MCP server on stdio (read-only by default, deletion requires --allow-write --allow-delete)",
        access: Access::Cli,
        doc: "It is the MCP server.",
        route: None,
        params: &[],
    },
];

impl Command {
    #[must_use]
    /// Whether the command permanently removes recorded data.
    pub fn destructive(&self) -> bool {
        matches!(self.words, "delete" | "purge")
    }
    /// The MCP tool name, for commands that are tools.
    #[must_use]
    pub fn tool_name(&self) -> Option<String> {
        (self.access != Access::Cli).then(|| self.words.replace(' ', "_"))
    }

    /// Every parameter: the route's, then the command's own (which replace route
    /// parameters of the same name).
    #[must_use]
    pub fn all_params(&self) -> Vec<Param> {
        let mut out: Vec<Param> = Vec::new();
        if let Some(path) = self.route
            && let Some(route) = qulight_api::ROUTES
                .iter()
                .find(|r| r.method == "GET" && r.path == path)
        {
            for group in route.params {
                for p in *group {
                    let kind = if p.values.is_empty() {
                        match p.ty {
                            "integer" => Kind::Int,
                            "number" => Kind::Num,
                            _ => Kind::Str,
                        }
                    } else {
                        Kind::OneOf(p.values)
                    };
                    let mut param = Param::new(p.name, kind, p.doc);
                    if p.at == qulight_api::routes::In::Path {
                        param = param.positional();
                    } else {
                        param.api = true;
                    }
                    out.push(param);
                }
            }
        }
        for own in self.params {
            if let Some(at) = out.iter().position(|p| p.name == own.name) {
                let api = out[at].api;
                out[at] = *own;
                out[at].api = api;
            } else {
                out.push(*own);
            }
        }
        out
    }

    /// The parameters offered on a surface.
    #[must_use]
    pub fn params_for(&self, surface: Surface, allow_write: bool) -> Vec<Param> {
        let mut params = self.all_params();
        if surface == Surface::Cli
            && matches!(
                self.words.split_whitespace().next(),
                Some(
                    "traces"
                        | "sessions"
                        | "usage"
                        | "status"
                        | "export"
                        | "tail"
                        | "doctor"
                        | "storage"
                )
            )
        {
            params.push(Param::new("project_dir", Kind::Str, "Use this app's local QULIGHT_TRACE_ENDPOINT from .env. QULIGHT_ENDPOINT takes priority.").cli_only());
        }
        params
            .into_iter()
            .filter(|p| match surface {
                Surface::Cli => true,
                Surface::Mcp => !p.cli_only && (allow_write || !p.writes),
            })
            .collect()
    }
}

/// The command a tool name stands for.
#[must_use]
pub fn by_tool(name: &str) -> Option<&'static Command> {
    COMMANDS
        .iter()
        .find(|c| c.tool_name().as_deref() == Some(name))
}

/// The command whose words start `args` (longest match first), and how many words it took.
#[must_use]
pub fn by_words(args: &[String]) -> Option<(&'static Command, usize)> {
    COMMANDS
        .iter()
        .filter_map(|c| {
            let n = c.words.split(' ').count();
            let same =
                args.len() >= n && c.words.split(' ').zip(args).all(|(w, a)| w == a.as_str());
            same.then_some((c, n))
        })
        .max_by_key(|(_, n)| *n)
}

/// Checks arguments against the command's parameters and gives them their types. Numbers
/// and booleans may come as text (the command line gives only text).
///
/// # Errors
/// A message naming the parameter that is unknown, missing or wrong.
pub fn check_args(
    cmd: &Command,
    args: &Map<String, Value>,
    surface: Surface,
    allow_write: bool,
) -> Result<Map<String, Value>, Failure> {
    let all = cmd.all_params();
    let offered = cmd.params_for(surface, allow_write);
    let mut out = Map::new();
    for (name, value) in args {
        let Some(p) = offered.iter().find(|p| p.name == name) else {
            if let Some(p) = all.iter().find(|p| p.name == name) {
                if p.writes {
                    return Err(Failure::usage(format!(
                        "'{name}' writes, and this MCP server runs read-only: ask the user to start it with `qulight mcp --allow-write`, or to run `qulight {} {}` in a terminal",
                        cmd.words,
                        p.flag()
                    )));
                }
                return Err(Failure::usage(format!(
                    "'{name}' is for the command line only (`qulight {}`)",
                    cmd.words
                )));
            }
            let known: Vec<&str> = offered.iter().map(|p| p.name).collect();
            return Err(Failure::usage(format!(
                "unknown parameter '{name}' (known: {})",
                known.join(", ")
            )));
        };
        if value.is_null() {
            continue;
        }
        out.insert(name.clone(), typed(p, value)?);
    }
    for p in &offered {
        if p.required && !out.contains_key(p.name) {
            return Err(Failure::usage(format!("'{}' is required", p.name)));
        }
    }
    Ok(out)
}

fn typed(p: &Param, value: &Value) -> Result<Value, Failure> {
    let text = match value {
        Value::String(s) => s.clone(),
        Value::Number(_) | Value::Bool(_) => value.to_string(),
        _ => {
            return Err(Failure::usage(format!(
                "'{}' must be a {}",
                p.name,
                kind_name(p.kind)
            )));
        }
    };
    let bad = || {
        Failure::usage(format!(
            "'{}' must be {}, not '{text}'",
            p.name,
            kind_name(p.kind)
        ))
    };
    Ok(match p.kind {
        Kind::Str => Value::String(text),
        Kind::Int => Value::from(text.trim().parse::<i64>().map_err(|_| bad())?),
        Kind::Num => {
            let n: f64 = text.trim().parse().map_err(|_| bad())?;
            serde_json::Number::from_f64(n)
                .map(Value::Number)
                .ok_or_else(bad)?
        }
        Kind::Bool => match text.trim() {
            "true" | "1" | "yes" => Value::Bool(true),
            "false" | "0" | "no" => Value::Bool(false),
            _ => return Err(bad()),
        },
        Kind::OneOf(values) => {
            if !values.contains(&text.as_str()) {
                return Err(Failure::usage(format!(
                    "'{}' must be one of {}, not '{text}'",
                    p.name,
                    values.join(", ")
                )));
            }
            Value::String(text)
        }
    })
}

fn kind_name(kind: Kind) -> &'static str {
    match kind {
        Kind::Str => "text",
        Kind::Int => "a whole number",
        Kind::Num => "a number",
        Kind::Bool => "true or false",
        Kind::OneOf(_) => "one of the listed values",
    }
}

/// Runs a command with checked arguments.
///
/// # Errors
/// A [`Failure`] to show the user (or the agent).
pub fn execute(cmd: &Command, args: &Map<String, Value>, ctx: &Ctx<'_>) -> Result<Output, Failure> {
    if cmd.access == Access::Write && !ctx.allow_write {
        return Err(Failure::usage(format!(
            "`{}` writes, and this MCP server runs read-only: ask the user to start it with `qulight mcp --allow-write`, or to run `qulight {}` in a terminal",
            cmd.words, cmd.words
        )));
    }
    match cmd.words {
        "doctor" => read::doctor(args, ctx),
        "status" => read::status(ctx),
        "traces list" | "sessions list" | "usage" | "traces show" | "sessions show" => {
            read::query(cmd, args, ctx)
        }
        "export" => read::export(cmd, args, ctx),
        "sessions turns" => crate::turns::run(args, ctx),
        "tail" => read::tail(cmd, args, ctx),
        "storage" => read::storage(ctx),
        "init" => init::run(args, ctx),
        "settings show" => settings::show(args, ctx),
        "settings set" => settings::set(args, ctx),
        "hook install" | "hook uninstall" | "hook status" => hook(cmd, args),
        // Without a terminal to ask, never deletes without `yes`.
        "delete" => crate::delete::delete(&cmd.all_params(), args, ctx, &mut |_| false),
        "purge" => crate::delete::purge(&cmd.all_params(), args, ctx),
        other => Err(Failure::usage(format!(
            "`qulight {other}` runs on the command line only"
        ))),
    }
}

/// `hook install`, `hook uninstall` and `hook status`, run through `qulight hook` itself.
fn hook(cmd: &Command, args: &Map<String, Value>) -> Result<Output, Failure> {
    let mut words: Vec<std::ffi::OsString> = cmd.words.split(' ').skip(1).map(Into::into).collect();
    let text = |name: &str| args.get(name).and_then(Value::as_str);
    if let Some(agent) = text("agent") {
        words.push(agent.into());
    }
    if let Some(scope) = text("scope") {
        words.push("--scope".into());
        words.push(scope.into());
    }
    if let Some(dir) = text("project_dir") {
        words.push("--project-dir".into());
        words.push(dir.into());
    }
    if let Some(root) = text(crate::mcp::WITHIN) {
        words.push("--within".into());
        words.push(root.into());
    }
    if args.get("dry_run").and_then(Value::as_bool) == Some(true) {
        words.push("--dry-run".into());
    }
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = qulight_hook::run(words, &mut std::io::empty(), false, &mut out, &mut err)
        .map_err(|e| Failure::failed(e.to_string()))?;
    let out = String::from_utf8_lossy(&out).into_owned();
    if code != 0 {
        let err = String::from_utf8_lossy(&err);
        return Err(Failure::failed(format!("{out}{err}").trim().to_owned()));
    }
    Ok(Output::local(
        out.clone(),
        serde_json::json!({ "output": out }),
    ))
}
