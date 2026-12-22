//! Sending OTLP/HTTP JSON to the Qulight server, with a local spool for when it is down.
//!
//! Rules, so a hook never slows or breaks the agent:
//! - one network budget per hook run (`timeout_ms`, default 2 s) shared by all requests;
//! - a failed send writes the request to the spool folder and sets a short back-off, during
//!   which later hook runs skip the network and spool straight away;
//! - after a successful send, spooled requests are sent with whatever budget is left;
//! - the spool has a byte cap; past it new requests are dropped and the drop is logged.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

use crate::config::Config;
use crate::private;

/// How long hook runs skip the network after a failed send.
const BACKOFF: Duration = Duration::from_secs(30);

/// A spool file being sent by another hook run is reclaimed after this long.
const STALE_CLAIM: Duration = Duration::from_secs(120);

/// The hook log is cut back when it grows past this.
const LOG_MAX_BYTES: u64 = 256 * 1024;

/// Nanoseconds since the Unix epoch.
#[must_use]
pub fn now_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

/// Why a send failed.
#[derive(Debug, PartialEq, Eq)]
pub enum SendError {
    /// Worth retrying later: network error, timeout, 408, 429 or 5xx.
    Retry(String),
    /// The server refused the data (other 4xx); retrying would not help.
    Rejected(String),
}

/// Sends requests within one deadline.
pub struct Sender<'a> {
    config: &'a Config,
    deadline: Instant,
    agent: ureq::Agent,
}

impl<'a> Sender<'a> {
    /// A sender whose budget, `config.timeout_ms`, starts now and covers every request
    /// it makes.
    #[must_use]
    pub fn new(config: &'a Config) -> Self {
        let agent = http_agent(&format!("qulight-hook/{}", crate::VERSION));
        Self {
            config,
            deadline: Instant::now() + Duration::from_millis(config.timeout_ms),
            agent,
        }
    }

    fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    /// True while there is budget left for another request.
    #[must_use]
    pub fn has_time(&self) -> bool {
        self.remaining() > Duration::from_millis(20)
    }

    /// POSTs one OTLP JSON body to the signal's endpoint.
    ///
    /// # Errors
    /// [`SendError::Retry`] when the server cannot be reached, timed out or is busy;
    /// [`SendError::Rejected`] when it refused the request.
    pub fn post(&self, signal: &str, body: &[u8]) -> Result<(), SendError> {
        let remaining = self.remaining();
        if remaining.is_zero() {
            return Err(SendError::Retry("no time left in this hook run".to_owned()));
        }
        if let Some(why) = self.config.insecure_endpoint() {
            // Kept in the spool, so nothing is lost once the endpoint is fixed.
            return Err(SendError::Retry(why));
        }
        let url = self.config.signal_url(signal);
        let shown = without_userinfo(&url);
        let mut request = self
            .agent
            .post(&url)
            .header("Content-Type", "application/json");
        if let Some(key) = &self.config.api_key {
            request = request.header("Authorization", &format!("Bearer {key}"));
        }
        let response = request
            .config()
            .timeout_global(Some(remaining))
            .timeout_connect(Some(remaining.min(Duration::from_secs(1))))
            .build()
            .send(body)
            .map_err(|e| SendError::Retry(format!("{shown}: {e}")))?;
        let status = response.status().as_u16();
        match status {
            200..=299 => Ok(()),
            300..=399 => {
                let to = response
                    .headers()
                    .get("location")
                    .and_then(|v| v.to_str().ok())
                    .map_or_else(String::new, |l| format!(" to {}", without_userinfo(l)));
                Err(SendError::Retry(format!(
                    "{shown}: HTTP {status} redirect{to}; set the endpoint to the final URL"
                )))
            }
            408 | 429 | 500..=599 => Err(SendError::Retry(format!("{shown}: HTTP {status}"))),
            _ => Err(SendError::Rejected(format!("{shown}: HTTP {status}"))),
        }
    }
}

/// The HTTP client `qulight hook`, `qulight import` and the read commands share: rustls
/// with the OS trust store and the hybrid post-quantum provider, HTTP errors returned as
/// responses, and no redirects. A redirect turns a POST into a body-less GET whose 200 would
/// read as delivered (and drop the data); it is reported instead, so the endpoint gets fixed.
#[must_use]
pub fn http_agent(user_agent: &str) -> ureq::Agent {
    let tls = TlsConfig::builder()
        .provider(TlsProvider::Rustls)
        .root_certs(RootCerts::PlatformVerifier)
        .unversioned_rustls_crypto_provider(qulight_tls::provider())
        .build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        .http_status_as_error(false)
        .max_redirects(0)
        .user_agent(user_agent)
        .build()
        .new_agent()
}

/// A URL with any `user:password@` part taken out, for logs and messages.
#[must_use]
pub fn without_userinfo(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_owned();
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    match rest[..authority_end].rfind('@') {
        Some(at) => format!("{scheme}://{}", &rest[at + 1..]),
        None => url.to_owned(),
    }
}

// ---------------------------------------------------------------------------------------
// Spool.

fn spool_dir(dir: &Path) -> PathBuf {
    dir.join("spool")
}

/// Writes one request to the spool. Returns false when it was dropped because the spool
/// is full.
pub(crate) fn spool(config: &Config, signal: &str, body: &[u8]) -> io::Result<bool> {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = spool_dir(&config.dir);
    private::create_dir_all(&dir)?;
    let used = spool_stats(&config.dir).1;
    if used + body.len() as u64 > config.spool_max_bytes {
        return Ok(false);
    }
    let name = format!(
        "{:020}-{}-{}.{signal}.json",
        now_ns(),
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let tmp = dir.join(format!("{name}.tmp"));
    private::write(&tmp, body)?;
    fs::rename(&tmp, dir.join(name))?;
    Ok(true)
}

/// Spooled requests ready to send, oldest first, as (path, signal).
fn spooled(dir: &Path) -> Vec<(PathBuf, String)> {
    let Ok(entries) = fs::read_dir(spool_dir(dir)) else {
        return Vec::new();
    };
    let mut files: Vec<(PathBuf, String)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let name = path.file_name()?.to_str()?.to_owned();
            // A claim left behind by a crashed run goes back in the queue.
            if let Some(original) = name.strip_suffix(".sending") {
                let stale = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age > STALE_CLAIM);
                if !stale {
                    return None;
                }
                let back = path.with_file_name(original);
                fs::rename(&path, &back).ok()?;
                return signal_of(original).map(|s| (back, s));
            }
            signal_of(&name).map(|s| (path, s))
        })
        .collect();
    files.sort();
    files
}

fn signal_of(name: &str) -> Option<String> {
    let stem = name.strip_suffix(".json")?;
    let (_, signal) = stem.rsplit_once('.')?;
    matches!(signal, "traces" | "logs").then(|| signal.to_owned())
}

/// Number of spooled requests and their total bytes.
pub(crate) fn spool_stats(dir: &Path) -> (usize, u64) {
    let Ok(entries) = fs::read_dir(spool_dir(dir)) else {
        return (0, 0);
    };
    entries
        .flatten()
        .filter_map(|e| e.metadata().ok().filter(fs::Metadata::is_file))
        .fold((0, 0), |(n, bytes), m| (n + 1, bytes + m.len()))
}

/// Claims a spooled file for sending by renaming it to `<name>.sending`. A rename keeps
/// the modification time, and staleness is judged by it: the claim is stamped with the
/// current time, or a file spooled more than [`STALE_CLAIM`] ago would look abandoned the
/// moment it is claimed and another run would send it too.
fn claim(path: &Path) -> Option<PathBuf> {
    let mut claimed = path.to_path_buf().into_os_string();
    claimed.push(".sending");
    let claimed = PathBuf::from(claimed);
    fs::rename(path, &claimed).ok()?;
    let stamped = fs::OpenOptions::new()
        .write(true)
        .open(&claimed)
        .and_then(|f| f.set_modified(SystemTime::now()));
    if stamped.is_err() {
        // Not stamped: put it back rather than risk a second send.
        let _ = fs::rename(&claimed, path);
        return None;
    }
    Some(claimed)
}

/// Result of a spool flush.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Flushed {
    pub(crate) sent: usize,
    pub(crate) rejected: usize,
    /// The first retryable error, after which flushing stopped.
    pub(crate) error: Option<String>,
}

/// Sends spooled requests, oldest first, while the budget lasts. Each file is claimed by a
/// rename first, so two hook runs never send the same file.
pub(crate) fn flush(config: &Config, sender: &Sender<'_>) -> Flushed {
    let mut result = Flushed::default();
    for (path, signal) in spooled(&config.dir) {
        if !sender.has_time() {
            break;
        }
        let Some(claimed) = claim(&path) else {
            continue; // another run took it
        };
        let Ok(body) = fs::read(&claimed) else {
            let _ = fs::remove_file(&claimed);
            continue;
        };
        match sender.post(&signal, &body) {
            Ok(()) => {
                result.sent += 1;
                let _ = fs::remove_file(&claimed);
            }
            Err(SendError::Rejected(e)) => {
                result.rejected += 1;
                log_line(&config.dir, &format!("spooled request dropped: {e}"));
                let _ = fs::remove_file(&claimed);
            }
            Err(SendError::Retry(e)) => {
                let _ = fs::rename(&claimed, &path);
                result.error = Some(e);
                break;
            }
        }
    }
    result
}

// ---------------------------------------------------------------------------------------
// Back-off.

fn backoff_path(dir: &Path) -> PathBuf {
    dir.join("backoff")
}

/// Time left in the back-off, if one is active.
pub(crate) fn backoff_left(dir: &Path) -> Option<Duration> {
    let until: u64 = fs::read_to_string(backoff_path(dir))
        .ok()?
        .trim()
        .parse()
        .ok()?;
    let now = now_ns();
    (until > now).then(|| Duration::from_nanos(until - now))
}

pub(crate) fn set_backoff(dir: &Path) {
    let until = now_ns().saturating_add(u64::try_from(BACKOFF.as_nanos()).unwrap_or(u64::MAX));
    let _ = private::create_dir_all(dir);
    let _ = private::write(&backoff_path(dir), until.to_string());
}

pub(crate) fn clear_backoff(dir: &Path) {
    let _ = fs::remove_file(backoff_path(dir));
}

// ---------------------------------------------------------------------------------------
// Hook log: the only place a hook run can report problems, since it must stay silent.

pub(crate) fn log_path(dir: &Path) -> PathBuf {
    dir.join("hook.log")
}

/// Appends one line to the hook log. Failures are ignored.
pub(crate) fn log_line(dir: &Path, message: &str) {
    let path = log_path(dir);
    if fs::metadata(&path).is_ok_and(|m| m.len() > LOG_MAX_BYTES) {
        let _ = fs::rename(&path, dir.join("hook.log.old"));
    }
    let _ = private::create_dir_all(dir);
    if let Ok(mut file) = private::options().create(true).append(true).open(&path) {
        let secs = now_ns() / 1_000_000_000;
        let _ = writeln!(file, "{secs} {message}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_config(name: &str) -> Config {
        let dir = std::env::temp_dir().join(format!("qulight-hook-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut c = Config::with_dir(dir);
        // Nothing listens on port 9 (discard) on test machines; connections fail fast.
        c.endpoint = "http://127.0.0.1:9".to_owned();
        c.timeout_ms = 300;
        c
    }

    #[test]
    fn spool_names_and_cap() {
        let mut c = temp_config("spool");
        assert!(spool(&c, "traces", b"{}").unwrap());
        assert!(spool(&c, "logs", b"{}").unwrap());
        let files = spooled(&c.dir);
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].1, "traces");
        assert_eq!(files[1].1, "logs");
        assert_eq!(spool_stats(&c.dir), (2, 4));
        c.spool_max_bytes = 5;
        assert!(
            !spool(&c, "logs", b"{}").unwrap(),
            "over the cap is dropped"
        );
        fs::remove_dir_all(&c.dir).unwrap();
    }

    #[test]
    fn failed_flush_keeps_files() {
        let c = temp_config("flush");
        spool(&c, "traces", b"{}").unwrap();
        let sender = Sender::new(&c);
        let r = flush(&c, &sender);
        assert_eq!(r.sent, 0);
        assert!(r.error.is_some());
        assert_eq!(spooled(&c.dir).len(), 1, "file is back in the queue");
        fs::remove_dir_all(&c.dir).unwrap();
    }

    #[test]
    fn backoff_round_trip() {
        let c = temp_config("backoff");
        assert!(backoff_left(&c.dir).is_none());
        set_backoff(&c.dir);
        assert!(backoff_left(&c.dir).is_some_and(|d| d <= BACKOFF));
        clear_backoff(&c.dir);
        assert!(backoff_left(&c.dir).is_none());
        let _ = fs::remove_dir_all(&c.dir);
    }

    #[test]
    fn userinfo_is_hidden() {
        assert_eq!(
            without_userinfo("https://u:secret@h.example:4318/v1/traces?a=b@c"),
            "https://h.example:4318/v1/traces?a=b@c"
        );
        assert_eq!(
            without_userinfo("http://127.0.0.1:4318"),
            "http://127.0.0.1:4318"
        );
        assert_eq!(without_userinfo("not a url"), "not a url");
    }

    /// A redirect is not followed: following it would turn the POST into a GET without a
    /// body whose 200 reads as delivered.
    #[test]
    fn redirects_are_reported_not_followed() {
        use std::io::{BufRead, BufReader, Read};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let mut requests = 0;
            listener.set_nonblocking(false).unwrap();
            if let Ok((stream, _)) = listener.accept() {
                requests += 1;
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                let mut length = 0;
                while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                    if let Some((name, value)) = line.split_once(':')
                        && name.eq_ignore_ascii_case("content-length")
                    {
                        length = value.trim().parse().unwrap();
                    }
                    line.clear();
                }
                // Read the body before answering: closing a socket with unread data makes
                // Windows reset the connection (os error 10053 on the client).
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                assert_eq!(body, b"{}");
                let mut stream = stream;
                let _ = stream.write_all(
                    b"HTTP/1.1 301 Moved Permanently\r\nLocation: https://u:p@elsewhere.example/v1/traces\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
            requests
        });
        let mut config = temp_config("redirect");
        config.endpoint = format!("http://{addr}");
        config.timeout_ms = 5000;
        let err = Sender::new(&config).post("traces", b"{}").unwrap_err();
        let message = match err {
            SendError::Retry(m) => m,
            SendError::Rejected(m) => format!("{m} (want a retryable error)"),
        };
        assert!(!message.ends_with("(want a retryable error)"), "{message}");
        assert!(
            message.contains("301 redirect to https://elsewhere.example"),
            "{message}"
        );
        assert_eq!(server.join().unwrap(), 1);
    }

    #[test]
    fn signal_names() {
        assert_eq!(signal_of("1-2-3.traces.json").as_deref(), Some("traces"));
        assert_eq!(signal_of("1-2-3.logs.json").as_deref(), Some("logs"));
        assert_eq!(signal_of("1-2-3.logs.json.tmp"), None);
        assert_eq!(signal_of("x.metrics.json"), None);
    }
}

#[cfg(test)]
mod claim_tests {
    #![allow(clippy::unwrap_used, reason = "test code fails loudly")]

    use super::*;

    #[test]
    fn an_old_file_just_claimed_is_not_taken_again() {
        let dir = std::env::temp_dir().join(format!("qulight-claim-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let spool = spool_dir(&dir);
        fs::create_dir_all(&spool).unwrap();
        let path = spool.join("00000000000000000001-1-0.traces.json");
        fs::write(&path, b"{}").unwrap();
        let ten_minutes_ago = SystemTime::now() - Duration::from_secs(600);
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(ten_minutes_ago)
            .unwrap();
        let claimed = claim(&path).unwrap();
        // A second run looking at the spool now must leave the fresh claim alone.
        let again = spooled(&dir);
        let still_claimed = claimed.exists();
        let _ = fs::remove_dir_all(&dir);
        assert!(again.is_empty(), "{again:?}");
        assert!(still_claimed);
    }
}
