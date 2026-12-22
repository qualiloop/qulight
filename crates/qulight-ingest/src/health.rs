//! `qulight health`: ask a running server for `/health` and exit 0 or 1.
//!
//! Made for container and service health checks in an image with no shell and no curl. It
//! uses plain blocking `std` sockets (no async runtime), with rustls on top for an
//! `https://` server. The probe has a two-second timeout.
//! Over TLS it skips certificate verification. It sends nothing
//! secret and reads only the status, and it usually reaches the server by an address the
//! certificate does not name (127.0.0.1).

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConnection, StreamOwned};

/// A connection the check can talk over: a plain socket or a TLS stream on one.
trait Connection: Read + Write {
    /// The socket underneath, for time limits. (On Windows a time limit set through a
    /// cloned handle does not apply to the original, so it must be this one.)
    fn socket(&self) -> &TcpStream;
}

impl Connection for TcpStream {
    fn socket(&self) -> &TcpStream {
        self
    }
}

impl Connection for StreamOwned<ClientConnection, TcpStream> {
    fn socket(&self) -> &TcpStream {
        &self.sock
    }
}

/// Longest the whole check may take.
const TIMEOUT: Duration = Duration::from_secs(2);
/// Exit code for a command line the program does not understand.
const EXIT_USAGE: u8 = 2;
/// Address used when `QULIGHT_HTTP_LISTEN` is not set.
const DEFAULT_ADDR: &str = "127.0.0.1:4318";

/// Help for `qulight health`.
#[must_use]
pub fn health_help() -> String {
    "Check that a running server is healthy.

Usage: qulight health [--url URL] [--verbose]

Sends GET /health and exits 0 if the server answers 200, 1 if it does not answer in time
or answers anything else. Meant for Docker, Compose and systemd health checks.

The server answers 503 while its write-ahead log is stopped (a full disk); it retries by
itself. On success nothing is printed, except one line when the log is over its size
limit and the server answers 429 to new data ('wal_state: backpressure').

Options:
  --url URL    Server address, like http://127.0.0.1:4318 or a full .../health URL.
               With https:// the certificate is not checked (nothing secret is sent).
               [default: the address in QULIGHT_HTTP_LISTEN, else 127.0.0.1:4318;
               https when QULIGHT_TLS_CERT is set, else http]
  -v, --verbose
               Print the server's answer: the log's state (ok, backpressure,
               stopped-disk-full, stopped-error), its size, its size limit and the free
               disk space, in bytes
  -h, --help   Print this help
"
    .to_owned()
}

/// A parsed target: where to connect and what to put in the request.
#[derive(Debug, PartialEq, Eq)]
struct Target {
    /// `https://`: talk TLS.
    tls: bool,
    authority: String,
    path: String,
}

impl Target {
    fn url(&self) -> String {
        let scheme = if self.tls { "https" } else { "http" };
        format!("{scheme}://{}{}", self.authority, self.path)
    }
}

fn parse_url(url: &str) -> Result<Target, String> {
    let (tls, rest) = if let Some(rest) = url.strip_prefix("http://") {
        (false, rest)
    } else if let Some(rest) = url.strip_prefix("https://") {
        (true, rest)
    } else {
        return Err(format!("'{url}' must start with http:// or https://"));
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    if authority.is_empty() || authority.contains('@') {
        return Err(format!("'{url}' has no usable host"));
    }
    let path = if path.is_empty() || path == "/" {
        "/health"
    } else {
        path
    };
    let has_port = authority.rsplit_once(':').is_some_and(|(host, port)| {
        !host.ends_with(':') && port.bytes().all(|b| b.is_ascii_digit())
    });
    let authority = if has_port {
        authority.to_owned()
    } else if tls {
        format!("{authority}:443")
    } else {
        format!("{authority}:80")
    };
    Ok(Target {
        tls,
        authority,
        path: path.to_owned(),
    })
}

/// The address from `QULIGHT_HTTP_LISTEN` as something to connect to: a wildcard listen
/// address becomes loopback. `https` when the server is given a certificate
/// (`QULIGHT_TLS_CERT`).
fn default_url(listen: Option<String>, tls: bool) -> Result<String, String> {
    let listen = listen.unwrap_or_else(|| DEFAULT_ADDR.to_owned());
    if listen == "off" {
        return Err("QULIGHT_HTTP_LISTEN is off, so there is no HTTP server to check".to_owned());
    }
    let addr = match listen.parse::<SocketAddr>() {
        Ok(a) if a.ip().is_unspecified() => {
            let host = if a.is_ipv6() { "[::1]" } else { "127.0.0.1" };
            format!("{host}:{}", a.port())
        }
        _ => listen,
    };
    let scheme = if tls { "https" } else { "http" };
    Ok(format!("{scheme}://{addr}"))
}

/// Most of an answer that is read; `/health` answers a few lines.
const MAX_ANSWER: usize = 4096;

/// Confirms that the updated process can read the store and is the expected version.
/// Ordinary health also succeeds before asynchronous store opening has finished.
#[must_use]
pub fn ready(url: &str, version: &str) -> bool {
    let Ok(mut target) = parse_url(url) else {
        return false;
    };
    "/health?ready".clone_into(&mut target.path);
    fetch_status(&target)
        .is_ok_and(|(code, body)| code == 200 && body.trim() == format!("ready {version}"))
}

/// Connects, sends the request and returns the HTTP status code and the body (cut at
/// [`MAX_ANSWER`] bytes of answer).
fn fetch_status(target: &Target) -> Result<(u16, String), String> {
    let deadline = Instant::now() + TIMEOUT;
    let remaining = || {
        deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or_else(|| "timed out".to_owned())
    };
    let addrs = target
        .authority
        .to_socket_addrs()
        .map_err(|e| format!("cannot resolve {}: {e}", target.authority))?;
    let mut last = format!("cannot resolve {}", target.authority);
    let mut stream = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, remaining()?) {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(e) => last = format!("cannot connect to {addr}: {e}"),
        }
    }
    let mut stream = stream.ok_or(last)?;
    let io = |e: std::io::Error| e.to_string();
    stream.set_write_timeout(Some(remaining()?)).map_err(io)?;
    stream.set_read_timeout(Some(remaining()?)).map_err(io)?;
    if !target.tls {
        return exchange(&mut stream, target, remaining);
    }
    let config = qulight_tls::health_check_client().map_err(|e| e.to_string())?;
    let host = target
        .authority
        .rsplit_once(':')
        .map_or(target.authority.as_str(), |(host, _)| host)
        .trim_start_matches('[')
        .trim_end_matches(']');
    let name = ServerName::try_from(host.to_owned())
        .map_err(|e| format!("'{host}' is not a usable TLS server name: {e}"))?;
    let conn = ClientConnection::new(config, name).map_err(|e| e.to_string())?;
    let mut tls = StreamOwned::new(conn, stream);
    exchange(&mut tls, target, remaining)
}

/// Sends the request on an open connection (plain or TLS) and reads the answer.
fn exchange(
    stream: &mut impl Connection,
    target: &Target,
    remaining: impl Fn() -> Result<Duration, String>,
) -> Result<(u16, String), String> {
    let io = |e: std::io::Error| e.to_string();
    let request = format!(
        "GET {} HTTP/1.0\r\nHost: {}\r\nUser-Agent: qulight-health\r\nConnection: close\r\n\r\n",
        target.path, target.authority
    );
    stream.write_all(request.as_bytes()).map_err(io)?;
    stream.flush().map_err(io)?;
    // HTTP/1.0 with Connection: close: the server closes after the answer.
    let mut answer = vec![0u8; MAX_ANSWER];
    let mut got = 0;
    while got < answer.len() {
        stream
            .socket()
            .set_read_timeout(Some(remaining()?))
            .map_err(io)?;
        match stream.read(&mut answer[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            // The status line is what counts: a slow or cut body is not a failure.
            Err(_) if answer[..got].contains(&b'\n') => break,
            Err(e) => return Err(format!("no answer: {e}")),
        }
    }
    let text = String::from_utf8_lossy(&answer[..got]);
    let line = text.lines().next().unwrap_or("");
    let code = line
        .strip_prefix("HTTP/1.")
        .and_then(|r| r.get(2..5))
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| format!("not an HTTP answer: {:?}", line.trim_end()))?;
    let body = text
        .split_once("\r\n\r\n")
        .map_or("", |(_, b)| b)
        .to_owned();
    Ok((code, body))
}

/// Whether the server at `authority` (`127.0.0.1:4318`) is a Qulight server, healthy or
/// not, with or without TLS.
#[must_use]
pub fn is_qulight(authority: &str) -> bool {
    [false, true].into_iter().any(|tls| {
        fetch_status(&Target {
            tls,
            authority: authority.to_owned(),
            path: "/health".to_owned(),
        })
        .is_ok_and(|(_, body)| body.lines().any(|l| l.starts_with("wal_state: ")))
    })
}

/// `qulight health [--url URL]`. `env` looks up an environment variable.
pub fn health(
    args: &[String],
    env: impl Fn(&str) -> Option<String>,
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut url = None;
    let mut verbose = false;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                let _ = out.write_all(health_help().as_bytes());
                return ExitCode::SUCCESS;
            }
            "-v" | "--verbose" => verbose = true,
            "--url" => match it.next() {
                Some(v) => url = Some(v.clone()),
                None => return usage(err, "--url needs a value"),
            },
            other => match other.strip_prefix("--url=") {
                Some(v) => url = Some(v.to_owned()),
                None => return usage(err, &format!("unknown argument '{other}'")),
            },
        }
    }
    let url = match url {
        Some(u) => Ok(u),
        None => default_url(
            env("QULIGHT_HTTP_LISTEN"),
            env("QULIGHT_TLS_CERT").is_some_and(|c| !c.trim().is_empty()),
        ),
    };
    let target = match url.and_then(|u| parse_url(&u)) {
        Ok(t) => t,
        Err(e) => return usage(err, &e),
    };
    match fetch_status(&target) {
        Ok((200, body)) => {
            if verbose {
                let _ = out.write_all(body.as_bytes());
            } else if let Some(line) = body
                .lines()
                .find(|l| l.starts_with("wal_state: ") && *l != "wal_state: ok")
            {
                let _ = writeln!(out, "{line}");
            }
            ExitCode::SUCCESS
        }
        Ok((code, body)) => {
            let _ = writeln!(err, "unhealthy: {} answered {code}", target.url());
            let _ = err.write_all(body.as_bytes());
            ExitCode::FAILURE
        }
        Err(e) => {
            let _ = writeln!(err, "unhealthy: {e}");
            ExitCode::FAILURE
        }
    }
}

fn usage(err: &mut impl Write, message: &str) -> ExitCode {
    let _ = writeln!(
        err,
        "error: {message}\n\nRun 'qulight health --help' for usage."
    );
    ExitCode::from(EXIT_USAGE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn t(authority: &str, path: &str) -> Target {
        Target {
            tls: false,
            authority: authority.to_owned(),
            path: path.to_owned(),
        }
    }

    #[test]
    fn urls() {
        assert_eq!(
            parse_url("http://127.0.0.1:4318"),
            Ok(t("127.0.0.1:4318", "/health"))
        );
        assert_eq!(parse_url("http://host/"), Ok(t("host:80", "/health")));
        assert_eq!(
            parse_url("http://[::1]:9/health"),
            Ok(t("[::1]:9", "/health"))
        );
        assert_eq!(parse_url("http://[::1]"), Ok(t("[::1]:80", "/health")));
        let https = parse_url("https://x").unwrap();
        assert!(https.tls);
        assert_eq!(https.url(), "https://x:443/health");
        assert!(parse_url("https://[::1]:9").unwrap().tls);
        assert!(parse_url("ftp://x").is_err());
        assert!(parse_url("http://").is_err());
        assert!(parse_url("localhost:4318").is_err());
    }

    #[test]
    fn default_urls() {
        assert_eq!(default_url(None, false).unwrap(), "http://127.0.0.1:4318");
        assert_eq!(
            default_url(Some("0.0.0.0:4318".into()), false).unwrap(),
            "http://127.0.0.1:4318"
        );
        assert_eq!(
            default_url(Some("[::]:9".into()), false).unwrap(),
            "http://[::1]:9"
        );
        assert_eq!(
            default_url(Some("10.0.0.5:80".into()), false).unwrap(),
            "http://10.0.0.5:80"
        );
        assert_eq!(
            default_url(Some("0.0.0.0:4318".into()), true).unwrap(),
            "https://127.0.0.1:4318"
        );
        assert!(default_url(Some("off".into()), false).is_err());
    }

    /// Serves one canned reply on a free port; returns the port.
    fn one_shot(reply: &'static str) -> (u16, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 512];
            let n = s.read(&mut buf).unwrap();
            assert!(buf[..n].starts_with(b"GET /health HTTP/1.0\r\n"));
            s.write_all(reply.as_bytes()).unwrap();
        });
        (port, handle)
    }

    fn run(args: &[&str]) -> (ExitCode, String) {
        let (code, _, err) = run_out(args);
        (code, err)
    }

    fn run_out(args: &[&str]) -> (ExitCode, String, String) {
        let args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = health(&args, |_| None, &mut out, &mut err);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn wal_state_is_shown() {
        let ok = "HTTP/1.1 200 OK\r\n\r\nok\nwal_state: ok\nwal_backlog_bytes: 16\n";
        let (port, h) = one_shot(ok);
        let (code, out, _) = run_out(&["--url", &format!("http://127.0.0.1:{port}")]);
        h.join().unwrap();
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(out, "", "quiet when all is well");

        let (port, h) = one_shot(ok);
        let (_, out, _) = run_out(&["-v", "--url", &format!("http://127.0.0.1:{port}")]);
        h.join().unwrap();
        assert!(out.contains("wal_backlog_bytes: 16"), "{out}");

        let (port, h) = one_shot("HTTP/1.1 200 OK\r\n\r\nok\nwal_state: backpressure\n");
        let (code, out, _) = run_out(&["--url", &format!("http://127.0.0.1:{port}")]);
        h.join().unwrap();
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(out, "wal_state: backpressure\n");

        let (port, h) = one_shot(
            "HTTP/1.1 503 Service Unavailable\r\n\r\nstopped\nwal_state: stopped-disk-full\n",
        );
        let (code, _, err) = run_out(&["--url", &format!("http://127.0.0.1:{port}")]);
        h.join().unwrap();
        assert_eq!(code, ExitCode::FAILURE);
        assert!(err.contains("stopped-disk-full"), "{err}");
    }

    #[test]
    fn healthy_and_unhealthy() {
        let (port, h) = one_shot("HTTP/1.1 200 OK\r\ncontent-length: 3\r\n\r\nok\n");
        let (code, err) = run(&["--url", &format!("http://127.0.0.1:{port}")]);
        h.join().unwrap();
        assert_eq!(code, ExitCode::SUCCESS, "{err}");

        let (port, h) = one_shot("HTTP/1.1 503 Service Unavailable\r\n\r\n");
        let (code, err) = run(&[&format!("--url=http://127.0.0.1:{port}")]);
        h.join().unwrap();
        assert_eq!(code, ExitCode::FAILURE);
        assert!(err.contains("answered 503"), "{err}");
    }

    #[test]
    fn nothing_listening_fails() {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let (code, err) = run(&["--url", &format!("http://127.0.0.1:{port}")]);
        assert_eq!(code, ExitCode::FAILURE);
        assert!(err.starts_with("unhealthy:"), "{err}");
    }

    #[test]
    fn silent_server_times_out() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let started = Instant::now();
        let (code, _) = run(&["--url", &format!("http://127.0.0.1:{port}")]);
        assert_eq!(code, ExitCode::FAILURE);
        assert!(started.elapsed() < Duration::from_secs(4));
        // A TLS handshake that gets no answer is bounded the same way.
        let started = Instant::now();
        let (code, _) = run(&["--url", &format!("https://127.0.0.1:{port}")]);
        assert_eq!(code, ExitCode::FAILURE);
        assert!(started.elapsed() < Duration::from_secs(4));
    }

    #[test]
    fn bad_arguments_are_usage_errors() {
        assert_eq!(run(&["--nope"]).0, ExitCode::from(EXIT_USAGE));
        assert_eq!(run(&["--url"]).0, ExitCode::from(EXIT_USAGE));
        assert_eq!(run(&["--url", "ftp://x"]).0, ExitCode::from(EXIT_USAGE));
    }
}
