//! `qulight`: the Qulight Observability command line.
//!
//! Subcommands live in their own crates; this file only dispatches to them: `serve`, `key` and
//! `health` (see the `qulight-ingest` crate), `hook` (coding-agent hooks, see the
//! `qulight-hook` crate), `import`, the read commands, `settings`, `init` and `mcp` (see the
//! `qulight-agent` crate, whose command table also makes the command list below), version
//! and help. `service` (start the server at login) lives in this crate, in `service.rs`.

mod fake_model;
mod service;
mod update;

use std::ffi::OsString;
use std::io::{self, IsTerminal, Write};
use std::process::ExitCode;

const NAME: &str = env!("CARGO_PKG_NAME");
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Exit code for a command line the program does not understand (same as most Unix tools).
const EXIT_USAGE: u8 = 2;

fn help_text() -> String {
    format!(
        "Qulight Observability {VERSION}
Lightweight tracing for LLM calls and AI agents.

Usage: {NAME} [OPTIONS]
       {NAME} <COMMAND> [ARGS]

Commands:
{commands}
Options:
  -h, --help       Print this help
  -V, --version    Print the version

Run '{NAME} <COMMAND> --help' for the options of a command.
",
        commands = qulight_agent::cli::commands_help()
    )
}

/// What the command line asks for.
#[derive(Debug, PartialEq, Eq)]
enum Action {
    Help,
    Version,
    Serve(Vec<String>),
    FakeModel(Vec<String>),
    Key(Vec<String>),
    Health(Vec<String>),
    /// `qulight hook ...`, with the arguments after `hook`.
    Hook(Vec<OsString>),
    /// `qulight import ...`, with the arguments after `import`.
    Import(Vec<String>),
    /// `qulight service ...`, with the arguments after `service`.
    Service(Vec<String>),
    Update(Vec<String>),
    /// `qulight status|traces|sessions|usage|export|settings|init|mcp ...`, the whole line.
    Agent(Vec<String>),
    Usage(String),
}

fn parse<I>(args: I) -> Action
where
    I: IntoIterator<Item = OsString>,
{
    let mut args = args.into_iter();
    let Some(first) = args.next() else {
        return Action::Help;
    };
    let action = match first.to_str() {
        Some(
            cmd @ ("serve" | "fake-model" | "key" | "health" | "import" | "service" | "update"),
        ) => {
            let rest: Result<Vec<String>, OsString> = args.map(OsString::into_string).collect();
            return match (cmd, rest) {
                ("serve", Ok(rest)) => Action::Serve(rest),
                ("fake-model", Ok(rest)) => Action::FakeModel(rest),
                ("health", Ok(rest)) => Action::Health(rest),
                ("import", Ok(rest)) => Action::Import(rest),
                ("service", Ok(rest)) => Action::Service(rest),
                ("update", Ok(rest)) => Action::Update(rest),
                (_, Ok(rest)) => Action::Key(rest),
                (_, Err(_)) => Action::Usage("arguments must be valid UTF-8".to_owned()),
            };
        }
        Some("-h" | "--help" | "help") => Action::Help,
        Some("-V" | "--version" | "version") => Action::Version,
        Some("hook") => return Action::Hook(args.collect()),
        Some(word) if qulight_agent::cli::WORDS.contains(&word) => {
            let rest: Result<Vec<String>, OsString> = std::iter::once(first.clone())
                .chain(args)
                .map(OsString::into_string)
                .collect();
            return match rest {
                Ok(all) => Action::Agent(all),
                Err(_) => Action::Usage("arguments must be valid UTF-8".to_owned()),
            };
        }
        Some(other) => return Action::Usage(format!("unknown argument '{other}'")),
        None => return Action::Usage("arguments must be valid UTF-8".to_owned()),
    };
    match args.next() {
        None => action,
        Some(extra) => Action::Usage(format!("unexpected argument '{}'", extra.to_string_lossy())),
    }
}

fn run<I>(args: I, out: &mut impl Write, err: &mut impl Write) -> io::Result<ExitCode>
where
    I: IntoIterator<Item = OsString>,
{
    match parse(args) {
        Action::Help => {
            out.write_all(help_text().as_bytes())?;
            Ok(ExitCode::SUCCESS)
        }
        Action::Version => {
            writeln!(out, "{NAME} {VERSION}")?;
            // Existing signed updaters validate stdout byte for byte.
            writeln!(err, "Revision {}", qulight_agent::REVISION)?;
            Ok(ExitCode::SUCCESS)
        }
        Action::Update(args) => Ok(update::run(&args, out, err)),
        Action::FakeModel(args) => fake_model::run(&args, out, err),
        Action::Serve(args) => Ok(qulight_ingest::cli::serve_with(
            &args,
            out,
            err,
            |running, mode| update::watch(running, mode, false),
        )),
        Action::Key(args) => Ok(qulight_ingest::cli::key(&args, out, err)),
        Action::Health(args) => Ok(qulight_ingest::health::health(
            &args,
            |name| std::env::var(name).ok(),
            out,
            err,
        )),
        Action::Hook(rest) => {
            let stdin = io::stdin();
            let is_terminal = stdin.is_terminal();
            let code = qulight_hook::run(rest, &mut stdin.lock(), is_terminal, out, err)?;
            Ok(ExitCode::from(code))
        }
        Action::Import(args) => Ok(ExitCode::from(qulight_import::run(&args, out, err)?)),
        Action::Service(args) => Ok(service::run(&args, out, err)),
        Action::Agent(args) => {
            let env = |name: &str| std::env::var(name).ok();
            let stdin = io::stdin();
            Ok(ExitCode::from(qulight_agent::cli::run(
                &args,
                &env,
                &mut stdin.lock(),
                out,
                err,
            )))
        }
        Action::Usage(message) => {
            writeln!(err, "error: {message}\n")?;
            err.write_all(help_text().as_bytes())?;
            Ok(ExitCode::from(EXIT_USAGE))
        }
    }
}

fn main() -> ExitCode {
    // Standard error stays unlocked: `serve` logs from other threads (sealing, tiering, the
    // runtime's workers), and each log line takes the lock. Holding it here for the whole
    // run would make such a line wait forever.
    let stdout = io::stdout();
    let result = run(
        std::env::args_os().skip(1),
        &mut stdout.lock(),
        &mut io::stderr(),
    );
    match result {
        Ok(code) => code,
        // A closed stdout (for example `qulight --help | head -1`) is not an error.
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    fn run_with(list: &[&str]) -> (ExitCode, String, String) {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(args(list), &mut out, &mut err).unwrap();
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn no_arguments_prints_help() {
        assert_eq!(parse(args(&[])), Action::Help);
    }

    #[test]
    fn help_flags() {
        for flag in ["-h", "--help", "help"] {
            assert_eq!(parse(args(&[flag])), Action::Help, "{flag}");
        }
    }

    #[test]
    fn version_flags() {
        for flag in ["-V", "--version", "version"] {
            assert_eq!(parse(args(&[flag])), Action::Version, "{flag}");
        }
    }

    #[test]
    fn commands_take_the_rest_of_the_line() {
        assert_eq!(
            parse(args(&["serve", "--data-dir", "x"])),
            Action::Serve(vec!["--data-dir".to_owned(), "x".to_owned()])
        );
        assert_eq!(
            parse(args(&["key", "list"])),
            Action::Key(vec!["list".to_owned()])
        );
        assert_eq!(
            parse(args(&["import", "codex", "--dry-run"])),
            Action::Import(vec!["codex".to_owned(), "--dry-run".to_owned()])
        );
        assert_eq!(
            parse(args(&["service", "status"])),
            Action::Service(vec!["status".to_owned()])
        );
    }

    #[test]
    fn unknown_argument_is_a_usage_error() {
        assert!(matches!(parse(args(&["--nope"])), Action::Usage(_)));
        assert!(matches!(
            parse(args(&["--version", "extra"])),
            Action::Usage(_)
        ));
    }

    #[test]
    fn version_output() {
        let (code, out, err) = run_with(&["--version"]);
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(out, format!("qulight {VERSION}\n"));
        assert_eq!(err, format!("Revision {}\n", qulight_agent::REVISION));
    }

    #[test]
    fn demo_is_not_a_command() {
        // The demo is a development tool (crate `qulight-demo`), not part of this binary.
        let (code, out, err) = run_with(&["demo"]);
        assert_eq!(code, ExitCode::from(EXIT_USAGE));
        assert_eq!(out, "");
        assert!(err.starts_with("error: unknown argument 'demo'"), "{err}");
        assert!(!help_text().contains("demo"));
    }

    #[test]
    fn main_does_not_hold_the_stderr_lock() {
        // Holding the standard error lock for the whole run made any log line from another
        // thread in `serve` wait forever. The pattern is split so this test does not match
        // itself.
        let source = include_str!("main.rs");
        let main_fn =
            &source[source.find("fn main()").unwrap()..source.find("#[cfg(test)]").unwrap()];
        assert!(!main_fn.contains(concat!("stderr", ".lock()")), "{main_fn}");
        assert!(
            !main_fn.contains(concat!("stderr()", ".lock()")),
            "{main_fn}"
        );
    }

    #[test]
    fn usage_error_goes_to_stderr() {
        let (code, out, err) = run_with(&["--nope"]);
        assert_eq!(code, ExitCode::from(EXIT_USAGE));
        assert_eq!(out, "");
        assert!(err.starts_with("error: unknown argument '--nope'"));
        assert!(err.contains("Usage: qulight"));
    }
}
