//! The `serve` and `key` commands.

use std::io::Write;
use std::process::ExitCode;

use qulight_catalog::{Catalog, Scope};

use crate::config::{Config, options_help};
use crate::log;
use crate::server::{self, CATALOG_FILE, DEFAULT_PROJECT};

/// Exit code for a command line the program does not understand.
const EXIT_USAGE: u8 = 2;

/// Help for `qulight serve`.
#[must_use]
pub fn serve_help() -> String {
    format!(
        "Run the OTLP ingest server.

Usage: qulight serve [OPTIONS]

Accepts OTLP traces, logs and metrics over HTTP (POST /v1/traces, /v1/logs,
/v1/metrics; protobuf or JSON; gzip or zstd) and gRPC. Each request is written
to the write-ahead log and synced to disk before it is acknowledged, then stored
as spans per project and day (content stored once, each day compressed when it
is over).

Options:
{}
With no options it listens on 127.0.0.1:4318 (HTTP) and 127.0.0.1:4317 (gRPC),
keeps data in ./data (per-user storage for a new store in a Git checkout),
and accepts requests without a key into the '{DEFAULT_PROJECT}'
project because it only listens on loopback. On any other address it needs keys:
see 'qulight key --help'.

With --tls-cert and --tls-key, both listeners take TLS only (https and gRPC over
TLS), with the post-quantum key exchange X25519MLKEM768 for clients that support it.
Changed files are picked up without a restart.
",
        options_help()
    )
}

/// Help for `qulight key`.
#[must_use]
pub fn key_help() -> String {
    "Manage API keys.

Usage:
  qulight key create <PROJECT> [--label TEXT] [--scope SCOPE]
                                   Create a key (and the project if new)
  qulight key list                List keys (never the secrets)
  qulight key revoke <ID>         Revoke a key

Scopes: ingest (default: send data only), read (query and export API only), full (both),
admin (full, and may delete data: 'qulight delete', DELETE /api/v1/traces).

All take --data-dir <DIR> and --config <FILE> to find the catalog, like serve.
Exporters send the key as 'Authorization: Bearer <key>' or 'x-api-key: <key>'.
"
    .to_owned()
}

fn usage(err: &mut impl Write, message: &str, help_cmd: &str) -> ExitCode {
    let _ = writeln!(
        err,
        "error: {message}\n\nRun 'qulight {help_cmd} --help' for usage."
    );
    ExitCode::from(EXIT_USAGE)
}

pub(crate) fn env_var(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// `qulight serve [OPTIONS]`. Runs until Ctrl-C (or SIGTERM on Unix).
pub fn serve(args: &[String], out: &mut impl Write, err: &mut impl Write) -> ExitCode {
    serve_with(args, out, err, |_, _| {})
}

/// [`serve`] that calls `on_listening` once, when the server has its ports.
pub fn serve_with(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
    on_listening: impl FnOnce(&crate::Running, &'static str),
) -> ExitCode {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        let _ = out.write_all(serve_help().as_bytes());
        return ExitCode::SUCCESS;
    }
    let started = std::time::Instant::now();
    let config = match Config::load(args, env_var) {
        Ok(c) => c,
        Err(e) => return usage(err, &e, "serve"),
    };
    if let Ok(path) = std::path::absolute(&config.data_dir)
        && crate::config::in_checkout(&path)
    {
        log::warn(format_args!(
            "Trace storage is inside a Git checkout. Keep trace data out of source control. Use --data-dir to select a private folder."
        ));
    }
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            log::error(format_args!("cannot start the async runtime: {e}"));
            return ExitCode::FAILURE;
        }
    };
    runtime.block_on(async move {
        let data_dir = config.data_dir.clone();
        let prices_file = config.prices.clone();
        let updates = config.updates;
        let ui = config.ui && cfg!(feature = "ui");
        let running = match server::start(config).await {
            Ok(r) => r,
            Err(e) => {
                log::error(format_args!("{e}"));
                return ExitCode::FAILURE;
            }
        };
        on_listening(&running, updates);
        let rec = running.recovery();
        if rec.truncated_bytes > 0 {
            log::warn(format_args!(
                "write-ahead log: cut {} damaged bytes from the end of segment {} ({})",
                rec.truncated_bytes,
                rec.active_segment,
                rec.truncated_reason.as_deref().unwrap_or("torn write")
            ));
        }
        log::info(format_args!(
            "data folder {}, ready in {} ms",
            data_dir.display(),
            started.elapsed().as_millis()
        ));
        log_store_open(&running, started);
        log_listeners(&running, ui);
        if let Some(path) = &prices_file {
            log::info(format_args!(
                "prices: {} entries, overrides from {}",
                running.prices().entries().len(),
                path.display()
            ));
        }
        if running.anonymous_allowed() {
            log::info(format_args!(
                "requests without a key go to project '{DEFAULT_PROJECT}'"
            ));
        } else {
            log::info(format_args!(
                "API key required ('qulight key create <project>')"
            ));
        }
        let parent_gone = parent_gone_watch(env_var("QULIGHT_EXIT_ON_STDIN_EOF").is_some());
        tokio::select! {
            () = wait_for_stop() => {}
            () = parent_gone => log::info(format_args!("standard input closed")),
        }
        log::info(format_args!("stopping"));
        let (cancelled, busy) = running.api().query_counts();
        if cancelled + busy > 0 {
            log::info(format_args!(
                "queries: {cancelled} stopped because the client went away, {busy} refused as busy"
            ));
        }
        running.shutdown().await;
        ExitCode::SUCCESS
    })
}

/// The store opens its day folders on its own thread: reports what it found once they are
/// open. Logged from the runtime thread, which holds standard error for the whole run.
fn log_store_open(running: &crate::Running, started: std::time::Instant) {
    let store = std::sync::Arc::clone(running.store());
    tokio::spawn(async move {
        let Ok(srec) = tokio::task::spawn_blocking(move || store.recovery()).await else {
            return;
        };
        for path in &srec.damaged {
            log::warn(format_args!(
                "span store: damaged file set aside as {}",
                path.display()
            ));
        }
        if srec.uncommitted_parts_deleted + srec.temp_files_deleted > 0 {
            log::info(format_args!(
                "span store: cleaned up {} unfinished files after an unclean stop; spans are read again from the write-ahead log",
                srec.uncommitted_parts_deleted + srec.temp_files_deleted
            ));
        }
        log::info(format_args!(
            "span store open after {} ms",
            started.elapsed().as_millis()
        ));
    });
}

/// Resolves when standard input reaches end of file, if `enabled`; never resolves otherwise.
///
/// A parent that starts the server with a piped stdin (the test harness does) loses that pipe
/// when it dies for any reason, so the server stops instead of running on as an orphan.
/// Set `QULIGHT_EXIT_ON_STDIN_EOF` to turn it on.
pub(crate) async fn parent_gone_watch(enabled: bool) {
    if !enabled {
        return std::future::pending().await;
    }
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    std::thread::spawn(move || {
        let mut sink = [0u8; 256];
        let mut stdin = std::io::stdin().lock();
        while matches!(std::io::Read::read(&mut stdin, &mut sink), Ok(n) if n > 0) {}
        let _ = tx.send(());
    });
    let _ = rx.await;
}

/// Logs where the server listens and whether TLS is on; starts the `SIGHUP` reload with TLS.
fn log_listeners(running: &crate::Running, ui: bool) {
    let scheme = if let Some(files) = running.tls() {
        log::info(format_args!(
            "TLS on with post-quantum key exchange X25519MLKEM768; certificate {}, key {}",
            files.cert_path().display(),
            files.key_path().display()
        ));
        reload_on_hangup(std::sync::Arc::clone(files));
        "https"
    } else {
        "http"
    };
    if let Some(addr) = running.http_addr() {
        log::info(format_args!(
            "OTLP/HTTP on {scheme}://{addr}/v1/traces, /v1/logs, /v1/metrics"
        ));
    }
    if let Some(addr) = running.grpc_addr() {
        let tls = if running.tls().is_some() {
            " (TLS)"
        } else {
            ""
        };
        log::info(format_args!("OTLP/gRPC on {addr}{tls}"));
    }
    match running.http_addr() {
        Some(addr) if ui => log::info(format_args!("web UI on {scheme}://{addr}/")),
        _ if !ui => log::info(format_args!("web UI off")),
        _ => {}
    }
}

/// On Unix, reads the TLS certificate and key again on every `SIGHUP` (the files are also
/// checked for changes on new connections, at most once a minute). Does nothing elsewhere.
fn reload_on_hangup(files: std::sync::Arc<qulight_tls::server::CertFiles>) {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::hangup()) {
            Ok(mut hup) => {
                tokio::spawn(async move {
                    while hup.recv().await.is_some() {
                        // The result is logged by the reload itself.
                        let _ = files.reload();
                    }
                });
            }
            Err(e) => log::warn(format_args!("cannot watch for SIGHUP: {e}")),
        }
    }
    #[cfg(not(unix))]
    drop(files);
}

pub(crate) async fn wait_for_stop() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

/// `qulight key <create|list|revoke> ...`.
#[allow(
    clippy::too_many_lines,
    reason = "one flat match over the subcommands reads best"
)]
pub fn key(args: &[String], out: &mut impl Write, err: &mut impl Write) -> ExitCode {
    let Some((sub, rest)) = args.split_first() else {
        let _ = out.write_all(key_help().as_bytes());
        return ExitCode::SUCCESS;
    };
    if matches!(sub.as_str(), "-h" | "--help" | "help") {
        let _ = out.write_all(key_help().as_bytes());
        return ExitCode::SUCCESS;
    }
    // Split positionals and --label from the settings flags (--data-dir, --config, ...).
    let mut positional = Vec::new();
    let mut label = String::new();
    let mut scope = Scope::Ingest;
    let mut settings = Vec::new();
    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        let scope_value = if arg == "--scope" {
            match it.next() {
                Some(v) => Some(v.as_str()),
                None => return usage(err, "--scope needs a value", "key"),
            }
        } else {
            arg.strip_prefix("--scope=")
        };
        if let Some(v) = scope_value {
            match Scope::parse(v) {
                Some(s) => scope = s,
                None => {
                    return usage(
                        err,
                        &format!("--scope must be ingest, read, full or admin, not '{v}'"),
                        "key",
                    );
                }
            }
        } else if arg == "--label" {
            match it.next() {
                Some(v) => label.clone_from(v),
                None => return usage(err, "--label needs a value", "key"),
            }
        } else if let Some(v) = arg.strip_prefix("--label=") {
            v.clone_into(&mut label);
        } else if arg.starts_with("--") {
            settings.push(arg.clone());
            if !arg.contains('=')
                && let Some(v) = it.next()
            {
                settings.push(v.clone());
            }
        } else {
            positional.push(arg.as_str());
        }
    }
    let config = match Config::load(&settings, env_var) {
        Ok(c) => c,
        Err(e) => return usage(err, &e, "key"),
    };
    let open = || -> Result<Catalog, String> {
        qulight_wal::create_private_dir_all(&config.data_dir).map_err(|e| {
            format!(
                "cannot create data folder {}: {e}",
                config.data_dir.display()
            )
        })?;
        Catalog::open(&config.data_dir.join(CATALOG_FILE)).map_err(|e| e.to_string())
    };
    let result = match (sub.as_str(), positional.as_slice()) {
        ("create", [project]) => open().and_then(|cat| {
            let key = cat
                .create_scoped_key(project, &label, scope)
                .map_err(|e| e.to_string())?;
            let hint = if scope.can_ingest() {
                format!(
                    "Exporters send it as a header, for example:\n  OTEL_EXPORTER_OTLP_HEADERS=\"x-api-key={}\"\n",
                    key.secret
                )
            } else {
                format!(
                    "Read with it, for example:\n  curl -H \"Authorization: Bearer {}\" http://localhost:4318/api/v1/traces\n",
                    key.secret
                )
            };
            let _ = write!(
                out,
                "Created {scope} key {id} for project '{project}'. Copy it now; it is not shown again:\n\n  {secret}\n\n{hint}",
                scope = scope.as_str(),
                id = key.id,
                project = key.project.name,
                secret = key.secret
            );
            Ok(())
        }),
        ("list", []) => open().and_then(|cat| {
            let keys = cat.keys().map_err(|e| e.to_string())?;
            if keys.is_empty() {
                let _ = writeln!(out, "No keys. Create one with 'qulight key create <project>'.");
                return Ok(());
            }
            let _ = writeln!(out, "{:<6} {:<20} {:<12} {:<11} {:<8} {:<7} LABEL", "ID", "PROJECT", "KEY", "CREATED", "STATUS", "SCOPE");
            for k in keys {
                let status = if k.revoked_at.is_some() { "revoked" } else { "active" };
                let _ = writeln!(
                    out,
                    "{:<6} {:<20} {:<12} {:<11} {:<8} {:<7} {}",
                    k.id,
                    k.project,
                    format!("{}...", k.prefix),
                    unix_date(k.created_at),
                    status,
                    k.scope.as_str(),
                    k.label
                );
            }
            Ok(())
        }),
        ("revoke", [id]) => match id.parse::<i64>() {
            Ok(id) => open().and_then(|cat| {
                if cat.revoke_key(id).map_err(|e| e.to_string())? {
                    let _ = writeln!(out, "Revoked key {id}.");
                    Ok(())
                } else {
                    Err(format!("no active key with id {id}"))
                }
            }),
            Err(_) => return usage(err, &format!("'{id}' is not a key id"), "key"),
        },
        ("create" | "list" | "revoke", _) => {
            return usage(err, "wrong number of arguments", "key");
        }
        (other, _) => return usage(err, &format!("unknown key command '{other}'"), "key"),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let _ = writeln!(err, "error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// `YYYY-MM-DD` (UTC) for Unix seconds.
fn unix_date(secs: i64) -> String {
    // Civil-from-days, after Howard Hinnant's public domain algorithm.
    let z = secs.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code fails loudly")]
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(unix_date(0), "1970-01-01");
        assert_eq!(unix_date(951_782_400), "2000-02-29");
        assert_eq!(unix_date(1_796_342_400), "2026-12-04");
    }

    fn run_key(args: &[&str]) -> (ExitCode, String, String) {
        let args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = key(&args, &mut out, &mut err);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn key_commands() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_str().unwrap();
        let (code, out, _) = run_key(&["create", "app", "--label", "ci", "--data-dir", dir]);
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(
            out.contains("Created ingest key 1 for project 'app'"),
            "{out}"
        );
        assert!(out.contains("x-api-key=ql_"), "{out}");
        let (code, out, _) = run_key(&["create", "app", "--scope", "read", "--data-dir", dir]);
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(out.contains("Created read key 2"), "{out}");
        assert!(out.contains("Authorization: Bearer ql_"), "{out}");
        let (code, _, err) = run_key(&["create", "app", "--scope=root", "--data-dir", dir]);
        assert_eq!(code, ExitCode::from(2), "{err}");
        assert!(err.contains("ingest, read, full or admin"), "{err}");
        let (code, _, _) = run_key(&["revoke", "2", "--data-dir", dir]);
        assert_eq!(code, ExitCode::SUCCESS);

        let (code, out, _) = run_key(&["list", &format!("--data-dir={dir}")]);
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(out.contains("app"), "{out}");
        assert!(out.contains("active"), "{out}");
        assert!(out.contains("ci"), "{out}");

        let (code, out, _) = run_key(&["revoke", "1", "--data-dir", dir]);
        assert_eq!(code, ExitCode::SUCCESS, "{out}");
        let (code, _, err) = run_key(&["revoke", "1", "--data-dir", dir]);
        assert_eq!(code, ExitCode::FAILURE);
        assert!(err.contains("no active key"), "{err}");

        let (code, _, err) = run_key(&["create", "Bad Name", "--data-dir", dir]);
        assert_eq!(code, ExitCode::FAILURE);
        assert!(err.contains("not allowed"), "{err}");

        let (code, _, err) = run_key(&["frobnicate"]);
        assert_eq!(code, ExitCode::from(EXIT_USAGE));
        assert!(err.contains("unknown key command"), "{err}");
        let (code, _, _) = run_key(&["create"]);
        assert_eq!(code, ExitCode::from(EXIT_USAGE));
    }
}
