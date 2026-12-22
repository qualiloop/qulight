//! End-to-end checks on the built `qulight` binary.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test code fails loudly"
)]

use std::process::Command;

use crate::common;

use common::RunGuarded;

fn qulight(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_qulight"))
        .args(args)
        .run_guarded()
}

#[test]
fn prints_version() {
    let output = qulight(&["--version"]);
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(stdout, format!("qulight {}\n", env!("CARGO_PKG_VERSION")));
}

#[test]
fn prints_help() {
    let output = qulight(&["--help"]);
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.starts_with("Qulight Observability "));
    assert!(stdout.contains("Usage: qulight"));
    assert!(stdout.contains("--version"));
}

#[test]
fn rejects_unknown_arguments() {
    let output = qulight(&["--no-such-flag"]);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(String::from_utf8_lossy(&output.stdout), "");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("unknown argument '--no-such-flag'"));
}

#[test]
fn service_dry_run_prints_the_plan_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().to_str().unwrap();
    for cmd in ["install", "uninstall"] {
        let output = Command::new(env!("CARGO_BIN_EXE_qulight"))
            .args(["service", cmd, "--dry-run"])
            .env("LOCALAPPDATA", home)
            .env("HOME", home)
            .env("XDG_DATA_HOME", home)
            .env("XDG_CONFIG_HOME", home)
            .run_guarded();
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(output.status.success(), "{stdout}");
        assert!(stdout.contains(home), "{stdout}");
        if cmd == "install" {
            // launchd records each argument in a separate plist entry.
            if cfg!(target_os = "macos") {
                let mut lines = stdout.lines().map(str::trim);
                assert!(
                    lines.any(|line| line == "<string>service</string>"),
                    "{stdout}"
                );
                assert_eq!(lines.next(), Some("<string>run</string>"), "{stdout}");
            } else {
                assert!(stdout.contains("service run"), "{stdout}");
            }
        }
    }
    // Nothing was created.
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn update_help_and_unknown_options_are_local() {
    let output = qulight(&["update", "--help"]);
    assert!(output.status.success());
    assert!(
        String::from_utf8(output.stdout)
            .unwrap()
            .contains("--check")
    );
    assert_eq!(qulight(&["update", "--force"]).status.code(), Some(2));
    assert_eq!(
        qulight(&["update", "--check", "other"]).status.code(),
        Some(2)
    );
}

#[test]
fn service_help() {
    let output = qulight(&["service", "--help"]);
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("qulight service install"));
    let output = qulight(&["service", "nope"]);
    assert_eq!(output.status.code(), Some(2));
}
