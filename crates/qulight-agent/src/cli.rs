//! The command line side: `qulight status`, `traces`, `sessions`, `usage`, `export`,
//! `settings`, `init` and `mcp`. Flags and help are made from the command table.

use std::fmt::Write as _;
use std::io::{BufRead, Write};

use serde_json::{Map, Value};

use crate::commands::{self, COMMANDS, Command, Kind};
use crate::{Ctx, Surface, mcp, read};

/// Exit code for a command line that cannot be understood.
const EXIT_USAGE: u8 = 2;

/// First words this crate handles.
pub const WORDS: &[&str] = &[
    "doctor", "status", "traces", "sessions", "usage", "export", "tail", "storage", "settings",
    "init", "mcp", "delete", "purge",
];

/// The `Commands:` part of `qulight --help`, from the table.
#[must_use]
pub fn commands_help() -> String {
    let mut out = String::new();
    for c in COMMANDS {
        let _ = writeln!(out, "  {:<17}{}", c.words, c.summary);
    }
    out
}

/// Help for one command.
#[must_use]
pub fn command_help(cmd: &Command) -> String {
    let params = cmd.params_for(Surface::Cli, true);
    let mut usage = format!("qulight {}", cmd.words);
    for p in params.iter().filter(|p| p.positional) {
        let _ = write!(usage, " <{}>", p.name.to_ascii_uppercase());
    }
    usage.push_str(" [OPTIONS]");
    let mut out = format!(
        "{}.\n\n{}\n\nUsage: {usage}\n\nOptions:\n",
        cmd.summary, cmd.doc
    );
    for p in params.iter().filter(|p| !p.positional) {
        let value = match p.kind {
            Kind::Bool => String::new(),
            Kind::OneOf(v) => format!(" <{}>", v.join("|")),
            Kind::Int | Kind::Num => " <N>".to_owned(),
            Kind::Str => " <TEXT>".to_owned(),
        };
        let _ = writeln!(out, "  {}{value}\n      {}", p.flag(), p.doc);
    }
    out.push_str(
        "  --json\n      Print JSON instead of text.\n  -h, --help\n      Print this help.\n",
    );
    if cmd.route.is_some() || matches!(cmd.words, "sessions turns" | "storage") {
        out.push_str("\nQULIGHT_ENDPOINT overrides the server in hook.toml (default http://127.0.0.1:4318).\nSet QULIGHT_API_KEY for a read or full key.\n");
        if params.iter().any(|p| p.name == "project_dir") {
            out.push_str("Without QULIGHT_ENDPOINT, read commands prefer the local QULIGHT_TRACE_ENDPOINT\nfrom the environment or the project's .env. A changed destination gets no saved key.\n");
        }
    }
    if let Some(tool) = cmd.tool_name() {
        let _ = writeln!(out, "\nMCP tool: {tool}");
    }
    out
}

fn group_help(word: &str) -> String {
    let mut out = format!("Usage: qulight {word} <COMMAND> [OPTIONS]\n\nCommands:\n");
    for c in COMMANDS
        .iter()
        .filter(|c| c.words.starts_with(&format!("{word} ")))
    {
        let _ = writeln!(out, "  {:<17}{}", c.words, c.summary);
    }
    let _ = writeln!(
        out,
        "\nRun 'qulight {word} <COMMAND> --help' for its options."
    );
    out
}

fn mcp_help() -> String {
    format!(
        "Run the MCP server on standard input and output.

Usage: qulight mcp [--metadata-only | --allow-write [--allow-delete]] [--root DIR]

Model Context Protocol {proto} (stateless, server/discover), and {legacy} and earlier for
clients that send initialize. Its tools are the commands below; each answers like the
command of the same name. Recorded data comes back between random markers with a note that
it is untrusted data, cleaned of control characters, in pages and parts of at most
max_bytes (default 48000).

Options:
  --metadata-only Limit tools to status, storage and aggregate usage without text filters.
  --allow-write   Enable hook changes, settings and init writes or checks.
  --allow-delete  With --allow-write, add delete and purge. Preview before confirming.
  --root DIR      Folders the tools may name (init's dir, the hook tools' project_dir)
                  must be DIR or below it. Default: the folder the server runs in.
                  Symlinks and .. are followed before the check; others are refused.
  -h, --help      Print this help.

Never a tool: key creation (a key is a secret that must not land in an agent's context).
The user runs that in a terminal.

Tools:
{tools}
Add it to a client, for example Claude Code:
  claude mcp add qulight -- qulight mcp
",
        proto = mcp::PROTOCOL,
        legacy = mcp::LEGACY[0],
        tools = COMMANDS
            .iter()
            .filter_map(|c| c.tool_name().map(|t| (t, c)))
            .fold(String::new(), |mut s, (t, c)| {
                let _ = writeln!(
                    s,
                    "  {t:<17}{}{}",
                    c.summary,
                    if c.destructive() {
                        " (--allow-write --allow-delete)"
                    } else if c.access == commands::Access::Write {
                        " (--allow-write)"
                    } else {
                        ""
                    }
                );
                s
            }),
    )
}

/// Parses `--flag value`, `--flag=value`, bare boolean flags and positionals.
fn parse(cmd: &Command, args: &[String]) -> Result<(Map<String, Value>, bool, bool), String> {
    let params = cmd.params_for(Surface::Cli, true);
    let mut map = Map::new();
    let (mut json, mut help) = (false, false);
    let mut positionals = params.iter().filter(|p| p.positional);
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--json" => {
                json = true;
                continue;
            }
            "-h" | "--help" => {
                help = true;
                continue;
            }
            _ => {}
        }
        if let Some(flag) = arg.strip_prefix("--") {
            let (name, inline) = match flag.split_once('=') {
                Some((n, v)) => (n, Some(v.to_owned())),
                None => (flag, None),
            };
            let key = name.replace('-', "_");
            let Some(p) = params.iter().find(|p| p.name == key && !p.positional) else {
                return Err(format!("unknown option '--{name}'"));
            };
            let value = match (p.kind, inline) {
                (_, Some(v)) => v,
                (Kind::Bool, None) => "true".to_owned(),
                (_, None) => it
                    .next()
                    .cloned()
                    .ok_or_else(|| format!("--{name} needs a value"))?,
            };
            // A filter given twice matches either value, as in the API.
            let value = match map.get(p.name).and_then(Value::as_str) {
                Some(old) if p.api => format!("{old},{value}"),
                _ => value,
            };
            map.insert(p.name.to_owned(), Value::String(value));
        } else {
            let Some(p) = positionals.next() else {
                return Err(format!("unexpected argument '{arg}'"));
            };
            map.insert(p.name.to_owned(), Value::String(arg.clone()));
        }
    }
    Ok((map, json, help))
}

fn project_dir(ctx: &mut Ctx<'_>, args: &mut Map<String, Value>) -> bool {
    if let Some(Value::String(dir)) = args.remove("project_dir") {
        ctx.cwd = ctx.cwd.join(dir);
        return ctx.cwd.is_dir();
    }
    true
}

/// Runs `qulight <args>` for the words in [`WORDS`]. Returns the exit code.
pub fn run(
    args: &[String],
    env: &dyn Fn(&str) -> Option<String>,
    stdin: &mut dyn BufRead,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    let cwd = std::env::current_dir().unwrap_or_default();
    let mut ctx = Ctx {
        env,
        cwd,
        allow_write: true,
        surface: Surface::Cli,
    };
    let first = args.first().map_or("", String::as_str);
    if first == "mcp" {
        return run_mcp(&args[1..], ctx, stdin, out, err);
    }
    let Some((cmd, used)) = commands::by_words(args) else {
        let rest = args.get(1).map_or("", String::as_str);
        if matches!(rest, "" | "-h" | "--help" | "help") {
            let _ = out.write_all(group_help(first).as_bytes());
            return if rest.is_empty() { EXIT_USAGE } else { 0 };
        }
        let _ = writeln!(err, "error: unknown command 'qulight {first} {rest}'\n");
        let _ = err.write_all(group_help(first).as_bytes());
        return EXIT_USAGE;
    };
    let (map, json, help) = match parse(cmd, &args[used..]) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(
                err,
                "error: {e}\n\nRun 'qulight {} --help' for usage.",
                cmd.words
            );
            return EXIT_USAGE;
        }
    };
    if help {
        let _ = out.write_all(command_help(cmd).as_bytes());
        return 0;
    }
    let mut checked = match commands::check_args(cmd, &map, Surface::Cli, true) {
        Ok(a) => a,
        Err(f) => {
            let _ = writeln!(
                err,
                "error: {}\n\nRun 'qulight {} --help' for usage.",
                f.message, cmd.words
            );
            return EXIT_USAGE;
        }
    };
    if !project_dir(&mut ctx, &mut checked) {
        let _ = writeln!(err, "error: --project-dir must name an existing directory");
        return EXIT_USAGE;
    }
    if cmd.words == "export"
        && !checked.contains_key("max_bytes")
        && !checked.contains_key("offset")
    {
        return run_export(cmd, &checked, &ctx, out, err);
    }
    if cmd.words == "tail" {
        return run_tail(cmd, &checked, &ctx, json, out, err);
    }
    let result = if cmd.words == "delete" {
        // Asks on standard error and reads the answer from standard input.
        let mut confirm = |question: &str| {
            let _ = err.write_all(question.as_bytes());
            let _ = err.flush();
            let mut line = String::new();
            stdin.read_line(&mut line).is_ok() && line.trim().eq_ignore_ascii_case("yes")
        };
        crate::delete::delete(&cmd.all_params(), &checked, &ctx, &mut confirm)
    } else {
        commands::execute(cmd, &checked, &ctx)
    };
    match result {
        Ok(output) => {
            let text = match (&output.json, json) {
                (Some(v), true) => serde_json::to_string_pretty(v).unwrap_or_default(),
                (None, true) => output.machine.clone(),
                (_, false) => output.human.clone(),
            };
            let _ = out.write_all(text.as_bytes());
            if !text.ends_with('\n') {
                let _ = out.write_all(b"\n");
            }
            if let Some(n) = output.meta.get("next_offset") {
                let _ = writeln!(
                    err,
                    "(cut at --max-bytes; the next part starts at --offset {n})"
                );
            }
            // A list prints its next page in its table; a session page says it here.
            if cmd.words.ends_with(" show")
                && let Some(c) = output.meta.get("next_cursor").and_then(Value::as_str)
            {
                let _ = writeln!(err, "(next page: --cursor {c})");
            }
            0
        }
        Err(f) => {
            let _ = writeln!(err, "error: {}", f.message);
            if f.usage { EXIT_USAGE } else { 1 }
        }
    }
}

fn run_export(
    cmd: &Command,
    args: &Map<String, Value>,
    ctx: &Ctx<'_>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    let path = args.get("out").and_then(Value::as_str);
    let parquet = args.get("format").and_then(Value::as_str) == Some("parquet");
    if parquet && path.is_none() {
        let _ = writeln!(err, "error: parquet is binary: pass --out <FILE>");
        return EXIT_USAGE;
    }
    let result = match path {
        Some(p) => {
            let path = ctx.cwd.join(p);
            let tmp = path.with_extension("part");
            let written = std::fs::File::create(&tmp)
                .map_err(|e| crate::Failure::failed(format!("{}: {e}", tmp.display())))
                .and_then(|mut f| {
                    let n = read::export_stream(cmd, args, ctx, &mut f)?;
                    f.flush()
                        .and_then(|()| f.sync_all())
                        .map_err(|e| crate::Failure::failed(format!("{}: {e}", tmp.display())))?;
                    Ok(n)
                })
                .and_then(|n| {
                    std::fs::rename(&tmp, &path)
                        .map_err(|e| crate::Failure::failed(format!("{}: {e}", path.display())))?;
                    Ok(n)
                });
            if written.is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
            written.map(|n| {
                let _ = writeln!(err, "Wrote {n} bytes to {}", path.display());
            })
        }
        None => read::export_stream(cmd, args, ctx, out).map(|_| ()),
    };
    match result {
        Ok(()) => 0,
        Err(f) => {
            let _ = writeln!(err, "error: {}", f.message);
            1
        }
    }
}

/// `qulight tail`: prints spans as they arrive, a table row each (a JSON line with
/// `--json`), until stopped, `--seconds` or `--limit`.
fn run_tail(
    cmd: &Command,
    args: &Map<String, Value>,
    ctx: &Ctx<'_>,
    json: bool,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    let num = |k: &str| {
        args.get(k)
            .and_then(Value::as_i64)
            .map(|n| u64::try_from(n.max(1)).unwrap_or(1))
    };
    let seconds = num("seconds");
    let limit = num("limit").unwrap_or(u64::MAX);
    let mut shown = 0u64;
    let mut header = !json;
    let _ = writeln!(
        err,
        "Waiting for new spans{}.",
        seconds.map_or_else(|| " (Ctrl+C to stop)".to_owned(), |s| format!(" for {s} s"))
    );
    let result = read::tail_each(cmd, args, ctx, seconds, &mut |batch, lost| {
        if lost > 0 {
            let _ = writeln!(err, "{lost} spans dropped: the reader was too slow.");
        }
        for s in batch {
            if shown >= limit {
                break;
            }
            if header {
                let _ = writeln!(out, "{}", read::tail_header());
                header = false;
            }
            let line = if json {
                crate::untrusted::clean(&s.to_string())
            } else {
                read::tail_row(s)
            };
            let _ = writeln!(out, "{line}");
            shown += 1;
        }
        let _ = out.flush();
        shown < limit
    });
    match result {
        Ok(()) => 0,
        Err(f) => {
            let _ = writeln!(err, "error: {}", f.message);
            if f.usage { EXIT_USAGE } else { 1 }
        }
    }
}

fn run_mcp(
    args: &[String],
    ctx: Ctx<'_>,
    stdin: &mut dyn BufRead,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    let mut opts = mcp::Options::default();
    let mut root: Option<String> = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--allow-delete" => opts.allow_delete = true,
            "--metadata-only" => opts.metadata_only = true,
            "--allow-write" => opts.allow_write = true,
            "--root" => {
                let Some(dir) = it.next() else {
                    let _ = writeln!(err, "error: --root needs a folder\n\n{}", mcp_help());
                    return EXIT_USAGE;
                };
                root = Some(dir.clone());
            }
            r if r.starts_with("--root=") => root = Some(r["--root=".len()..].to_owned()),
            "-h" | "--help" => {
                let _ = out.write_all(mcp_help().as_bytes());
                return 0;
            }
            other => {
                let _ = writeln!(err, "error: unknown argument '{other}'\n\n{}", mcp_help());
                return EXIT_USAGE;
            }
        }
    }
    if (opts.allow_delete && !opts.allow_write) || (opts.metadata_only && opts.allow_write) {
        let _ = writeln!(
            err,
            "Use --allow-delete only with --allow-write. --metadata-only excludes both."
        );
        return EXIT_USAGE;
    }
    let mut server = mcp::Server::new(opts, ctx);
    if let Some(dir) = root {
        server = match server.with_root(std::path::Path::new(&dir)) {
            Ok(s) => s,
            Err(e) => {
                let _ = writeln!(err, "error: --root {dir}: {e}");
                return EXIT_USAGE;
            }
        };
    }
    match server.serve(stdin, out) {
        Ok(()) => 0,
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => 0,
        Err(e) => {
            let _ = writeln!(err, "qulight mcp: {e}");
            1
        }
    }
}
