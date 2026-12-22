//! `qulight-demo`: a Qulight Observability server with made-up data, for development and
//! screenshots. See the library docs.

use std::io::{self, Write as _};
use std::process::ExitCode;

fn main() -> ExitCode {
    let Ok(args) = std::env::args_os()
        .skip(1)
        .map(std::ffi::OsString::into_string)
        .collect::<Result<Vec<String>, _>>()
    else {
        let _ = io::stderr().write_all(b"error: arguments must be valid UTF-8\n");
        return ExitCode::from(2);
    };
    // Unlocked: the server logs from its own threads, which would wait forever on a
    // standard error lock held here for the whole run.
    qulight_demo::run(&args, &mut io::stdout(), &mut io::stderr())
}
