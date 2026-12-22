//! Minimal logging to stderr. One line per event; the service manager adds timestamps.

use std::fmt;
use std::io::Write;

fn write(level: &str, args: fmt::Arguments<'_>) {
    let mut err = std::io::stderr().lock();
    let _ = writeln!(err, "qulight {level}: {args}");
}

/// Something the operator should know about.
pub(crate) fn info(args: fmt::Arguments<'_>) {
    write("info", args);
}

/// Something that needs attention.
pub(crate) fn warn(args: fmt::Arguments<'_>) {
    write("warn", args);
}

/// Something failed.
pub(crate) fn error(args: fmt::Arguments<'_>) {
    write("error", args);
}
