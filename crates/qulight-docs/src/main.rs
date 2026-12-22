//! `qulight-docs`: builds the docs site, writes the configuration reference and tests the
//! snippets in the docs.

use std::io::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use qulight_docs::{config_doc, fake_model, repo_root, site, snippets};

const HELP: &str = "qulight-docs: the Qulight Observability docs site

Usage:
  qulight-docs build [--out DIR]          Build the site (default: target/site)
  qulight-docs config [--write]           Print docs/configuration.md, or write it and the
                                           generated parts of agents.md and send-data.md
  qulight-docs test --bin PATH [--page P]... [--require-all] [--keep] [--work DIR]
                    [--timeout SECS]
                                           Run the code blocks marked `test` against the
                                           qulight binary at PATH. --require-all fails
                                           pages that would be skipped for a missing tool.
                                           --timeout limits each page (default 900).
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("build") => build(&args[1..]),
        Some("config") => config(&args[1..]),
        Some("test") => test(&args[1..]),
        Some("-h" | "--help" | "help") | None => {
            let _ = std::io::stdout().write_all(HELP.as_bytes());
            Ok(())
        }
        Some(other) => Err(format!("unknown command '{other}'\n\n{HELP}")),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let _ = writeln!(std::io::stderr(), "error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn value(args: &[String], i: &mut usize, name: &str) -> Result<String, String> {
    *i += 1;
    args.get(*i)
        .cloned()
        .ok_or_else(|| format!("{name} needs a value"))
}

fn build(args: &[String]) -> Result<(), String> {
    let repo = repo_root();
    let mut out = repo.join("target").join("site");
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--out" => out = PathBuf::from(value(args, &mut i, "--out")?),
            other => return Err(format!("unknown argument '{other}'")),
        }
        i += 1;
    }
    let start = Instant::now();
    let report = site::build(&repo, &out)?;
    let took = start.elapsed();
    let (total, total_gz) = report.total();
    let (page, weight, weight_gz) = report.largest_page();
    let mut so = std::io::stdout();
    let _ = writeln!(
        so,
        "built {} files into {}",
        report.files.len(),
        out.display()
    );
    let _ = writeln!(so, "total size: {total} bytes ({total_gz} gzipped)");
    let _ = writeln!(
        so,
        "largest page: {page}, {weight} bytes with style, script and icon ({weight_gz} gzipped)"
    );
    let _ = writeln!(so, "build time: {:.1} ms", took.as_secs_f64() * 1000.0);
    for f in &report.files {
        let _ = writeln!(so, "  {:>8} {:>7} gz  {}", f.bytes, f.gzip, f.path);
    }
    Ok(())
}

fn config(args: &[String]) -> Result<(), String> {
    let text = config_doc::render();
    if args.iter().any(|a| a == "--write") {
        let path = repo_root().join(config_doc::PATH);
        std::fs::write(&path, text).map_err(|e| format!("{}: {e}", path.display()))?;
        let _ = writeln!(std::io::stdout(), "wrote {}", path.display());
        qulight_docs::generated::write_all(&repo_root())?;
        for (page, name, _) in qulight_docs::generated::PARTS {
            let _ = writeln!(std::io::stdout(), "wrote the {name} part of {page}");
        }
    } else {
        let _ = std::io::stdout().write_all(text.as_bytes());
    }
    Ok(())
}

fn test(args: &[String]) -> Result<(), String> {
    let mut bin = None;
    let mut pages = Vec::new();
    let mut require_all = false;
    let mut keep = false;
    let mut limit = std::time::Duration::from_mins(15);
    let mut work = std::env::temp_dir().join(format!("qulight-docs-test-{}", std::process::id()));
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--bin" => bin = Some(PathBuf::from(value(args, &mut i, "--bin")?)),
            "--page" => pages.push(value(args, &mut i, "--page")?),
            "--work" => work = PathBuf::from(value(args, &mut i, "--work")?),
            "--require-all" => require_all = true,
            "--keep" => keep = true,
            "--timeout" => {
                let secs = value(args, &mut i, "--timeout")?;
                limit = std::time::Duration::from_secs(
                    secs.parse()
                        .map_err(|_| format!("--timeout '{secs}' is not seconds"))?,
                );
            }
            other => return Err(format!("unknown argument '{other}'")),
        }
        i += 1;
    }
    let bin = bin.ok_or("--bin PATH is required")?;
    let bin = bin
        .canonicalize()
        .map_err(|e| format!("{}: {e}", bin.display()))?;
    let bin_dir = bin.parent().ok_or("--bin has no folder")?.to_path_buf();
    let repo = repo_root();
    let built = site::render_all(&repo)?;
    if snippets::port_open() {
        return Err(
            "127.0.0.1:4318 is in use: the snippets start their own server there".to_owned(),
        );
    }
    let model = fake_model::start().map_err(|e| format!("stand-in model server: {e}"))?;
    let mut so = std::io::stdout();
    let (mut passed, mut skipped, mut failed) = (0, 0, 0);
    for plan in snippets::plans(&built) {
        if !pages.is_empty() && !pages.contains(&plan.page) {
            continue;
        }
        let dir = snippets::work_dir(&work, &plan.page);
        let (outcome, took) = snippets::run(&plan, &bin_dir, &dir, &model.url, keep, limit)?;
        match outcome {
            snippets::Outcome::Passed => {
                passed += 1;
                let _ = writeln!(so, "ok      {} ({:.1} s)", plan.page, took.as_secs_f64());
            }
            snippets::Outcome::Skipped(why) => {
                if require_all {
                    failed += 1;
                    let _ = writeln!(so, "FAILED  {}: {why}", plan.page);
                } else {
                    skipped += 1;
                    let _ = writeln!(so, "skipped {}: {why}", plan.page);
                }
            }
            snippets::Outcome::Failed(tail) => {
                failed += 1;
                let _ = writeln!(
                    so,
                    "FAILED  {} ({:.1} s), work folder {}\n{tail}",
                    plan.page,
                    took.as_secs_f64(),
                    dir.display()
                );
            }
        }
    }
    let served = model.served.load(std::sync::atomic::Ordering::Relaxed);
    let _ = writeln!(
        so,
        "{passed} passed, {skipped} skipped, {failed} failed; stand-in model answered {served} requests (no real model calls)"
    );
    if failed == 0 {
        if !keep {
            let _ = std::fs::remove_dir_all(&work);
        }
        Ok(())
    } else {
        Err(format!("{failed} page(s) failed"))
    }
}
