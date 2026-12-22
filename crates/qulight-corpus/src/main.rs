//! `qulight-corpus`: write the fixture corpus, check it, or generate a volume corpus.

use std::ffi::OsString;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use qulight_corpus::scenarios::{self, DEFAULT_SEED, SCENARIOS};
use qulight_corpus::sources::Source;
use qulight_corpus::volume::{self, Format, VolumeOpts};

const EXIT_USAGE: u8 = 2;
const DEFAULT_FIXTURES: &str = "testdata/corpus";

fn help_text() -> String {
    format!(
        "qulight-corpus {}
Deterministic synthetic AI telemetry (OTLP traces, logs, metrics, hook payloads, files).

Usage:
  qulight-corpus fixtures [--out DIR] [--seed N]
      Write one fixture per scenario (default DIR {DEFAULT_FIXTURES}).
  qulight-corpus check [--dir DIR] [--seed N]
      Exit 1 if the committed fixtures differ from a fresh generation.
  qulight-corpus volume --out DIR (--spans N | --spans-per-month N) [--days D] [--seed N]
                         [--format pb|json|both] [--sources ID,ID] [--text-scale PCT]
                         [--content-percent PCT] [--start-unix SECS]
      Stream a weighted mix of sources. Spans counted as spans plus log records.
      Times start at --start-unix (default 2026-12-01T00:00:00Z).
  qulight-corpus list
      List scenarios and source ids.

Options:
  -h, --help       Print this help
  -V, --version    Print the version
",
        env!("CARGO_PKG_VERSION")
    )
}

struct Args {
    rest: Vec<String>,
}

impl Args {
    fn take(&mut self, flag: &str) -> Result<Option<String>, String> {
        let Some(i) = self.rest.iter().position(|a| a == flag) else {
            return Ok(None);
        };
        if i + 1 >= self.rest.len() {
            return Err(format!("{flag} needs a value"));
        }
        let v = self.rest.remove(i + 1);
        self.rest.remove(i);
        Ok(Some(v))
    }

    fn num(&mut self, flag: &str) -> Result<Option<u64>, String> {
        self.take(flag)?
            .map(|v| {
                v.replace('_', "")
                    .parse::<u64>()
                    .map_err(|_| format!("{flag}: '{v}' is not a whole number"))
            })
            .transpose()
    }

    fn done(&self) -> Result<(), String> {
        self.rest
            .first()
            .map_or(Ok(()), |a| Err(format!("unexpected argument '{a}'")))
    }
}

fn run<I>(args: I, out: &mut impl Write, err: &mut impl Write) -> io::Result<ExitCode>
where
    I: IntoIterator<Item = OsString>,
{
    let mut all: Vec<String> = Vec::new();
    for a in args {
        match a.into_string() {
            Ok(s) => all.push(s),
            Err(_) => return usage(err, "arguments must be valid UTF-8"),
        }
    }
    let Some(cmd) = all.first().cloned() else {
        out.write_all(help_text().as_bytes())?;
        return Ok(ExitCode::SUCCESS);
    };
    let mut a = Args {
        rest: all[1..].to_vec(),
    };
    let result = match cmd.as_str() {
        "-h" | "--help" | "help" => {
            out.write_all(help_text().as_bytes())?;
            return Ok(ExitCode::SUCCESS);
        }
        "-V" | "--version" | "version" => {
            writeln!(out, "qulight-corpus {}", env!("CARGO_PKG_VERSION"))?;
            return Ok(ExitCode::SUCCESS);
        }
        "list" => a.done().map(|()| list(out)),
        "fixtures" => fixtures_cmd(&mut a, out),
        "check" => check_cmd(&mut a, out, err),
        "volume" => volume_cmd(&mut a, out, err),
        other => Err(format!("unknown command '{other}'")),
    };
    match result {
        Ok(r) => r,
        Err(msg) => usage(err, &msg),
    }
}

fn usage(err: &mut impl Write, msg: &str) -> io::Result<ExitCode> {
    writeln!(err, "error: {msg}\n")?;
    err.write_all(help_text().as_bytes())?;
    Ok(ExitCode::from(EXIT_USAGE))
}

fn list(out: &mut impl Write) -> io::Result<ExitCode> {
    writeln!(out, "Scenarios:")?;
    for s in SCENARIOS {
        writeln!(out, "  {:02}  {:<22} {}", s.number, s.slug, s.title)?;
    }
    writeln!(out, "\nSources (* = OTLP, usable in volume mode):")?;
    for s in Source::ALL {
        writeln!(out, "  {} {}", if s.is_otlp() { '*' } else { ' ' }, s.id())?;
    }
    Ok(ExitCode::SUCCESS)
}

fn fixtures_cmd(a: &mut Args, out: &mut impl Write) -> Result<io::Result<ExitCode>, String> {
    let dir = PathBuf::from(
        a.take("--out")?
            .unwrap_or_else(|| DEFAULT_FIXTURES.to_owned()),
    );
    let seed = a.num("--seed")?.unwrap_or(DEFAULT_SEED);
    a.done()?;
    Ok((|| {
        let n = scenarios::write_all(&dir, seed)?;
        writeln!(out, "wrote {n} files to {}", dir.display())?;
        Ok(ExitCode::SUCCESS)
    })())
}

fn check_cmd(
    a: &mut Args,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<io::Result<ExitCode>, String> {
    let dir = PathBuf::from(
        a.take("--dir")?
            .unwrap_or_else(|| DEFAULT_FIXTURES.to_owned()),
    );
    let seed = a.num("--seed")?.unwrap_or(DEFAULT_SEED);
    a.done()?;
    Ok((|| {
        let diffs = scenarios::check(&dir, seed)?;
        if diffs.is_empty() {
            writeln!(out, "fixtures in {} are up to date", dir.display())?;
            return Ok(ExitCode::SUCCESS);
        }
        for d in &diffs {
            writeln!(err, "{d}")?;
        }
        writeln!(
            err,
            "{} differences; run `qulight-corpus fixtures` to regenerate",
            diffs.len()
        )?;
        Ok(ExitCode::FAILURE)
    })())
}

fn volume_cmd(
    a: &mut Args,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<io::Result<ExitCode>, String> {
    let dir = a.take("--out")?.ok_or("volume needs --out DIR")?;
    let days = a.num("--days")?.unwrap_or(30);
    let target = match (a.num("--spans")?, a.num("--spans-per-month")?) {
        (Some(n), None) => n,
        (None, Some(m)) => m.saturating_mul(days) / 30,
        _ => return Err("give exactly one of --spans or --spans-per-month".into()),
    };
    let mut o = VolumeOpts::new(
        a.num("--seed")?.unwrap_or(DEFAULT_SEED),
        target,
        PathBuf::from(dir),
    );
    o.days = days;
    if let Some(secs) = a.num("--start-unix")? {
        o.start_ns = secs
            .checked_mul(1_000_000_000)
            .ok_or("--start-unix is too large")?;
    }
    if let Some(f) = a.take("--format")? {
        o.format = match f.as_str() {
            "pb" => Format::Protobuf,
            "json" => Format::Json,
            "both" => Format::Both,
            _ => return Err(format!("--format: '{f}' is not pb, json or both")),
        };
    }
    if let Some(list) = a.take("--sources")? {
        let mut v = Vec::new();
        for id in list.split(',') {
            let s = Source::from_id(id.trim())
                .ok_or_else(|| format!("unknown source '{id}' (see `list`)"))?;
            if !s.is_otlp() {
                return Err(format!("source '{id}' does not send OTLP"));
            }
            v.push(s);
        }
        o.sources = Some(v);
    }
    if let Some(p) = a.num("--text-scale")? {
        o.text_scale = p.max(1);
    }
    if let Some(p) = a.num("--content-percent")? {
        o.content_percent = p.min(100);
    }
    a.done()?;
    Ok((|| {
        let step = (target / 20).max(1);
        let mut next = step;
        let manifest = volume::run(&o, &mut |n| {
            if n >= next {
                next = n + step;
                // Progress goes to stderr; a failed write must not stop generation.
                let _ = writeln!(err, "{n} / {target}");
            }
        })?;
        writeln!(
            out,
            "wrote {} span equivalents ({} spans, {} log records, {} metric points) to {}",
            manifest["span_equivalents"],
            manifest["totals"]["spans"],
            manifest["totals"]["log_records"],
            manifest["totals"]["metric_points"],
            o.out.display()
        )?;
        Ok(ExitCode::SUCCESS)
    })())
}

fn main() -> ExitCode {
    let stdout = io::stdout();
    let stderr = io::stderr();
    let mut out = stdout.lock();
    let mut err = stderr.lock();
    run(std::env::args_os().skip(1), &mut out, &mut err).unwrap_or(ExitCode::FAILURE)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(args: &[&str]) -> (ExitCode, String, String) {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(args.iter().map(OsString::from), &mut out, &mut err).expect("io");
        (
            code,
            String::from_utf8(out).expect("utf8"),
            String::from_utf8(err).expect("utf8"),
        )
    }

    #[test]
    fn help_and_list() {
        let (c, o, _) = call(&[]);
        assert_eq!(c, ExitCode::SUCCESS);
        assert!(o.contains("Usage"));
        let (_, o, _) = call(&["list"]);
        assert!(o.contains("claude-code-full"));
    }

    #[test]
    fn bad_arguments_are_usage_errors() {
        let (c, _, e) = call(&["volume", "--out", "x"]);
        assert_eq!(c, ExitCode::from(EXIT_USAGE));
        assert!(e.contains("--spans"));
        let (c, _, _) = call(&["nope"]);
        assert_eq!(c, ExitCode::from(EXIT_USAGE));
    }
}
