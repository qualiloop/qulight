//! A small client for S3-compatible object stores (Amazon S3, Cloudflare R2, MinIO and
//! others), made for tiering sealed day files: put a file, check it, read byte ranges,
//! delete. Requests are signed with SigV4 ([`sigv4`]), written by hand over `ureq` and
//! `ring`, which the binary already links, instead of a cloud SDK.
#![allow(clippy::doc_markdown, reason = "product names in prose, not code")]
//!
//! Credentials are only used to sign: the secret is never sent, logged or shown by
//! `Debug`. Error messages carry the status, the S3 error code and the object key, never
//! request headers.

pub mod sigv4;

use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ring::digest;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

pub use sigv4::Credentials;

/// Where and how to reach the bucket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// `https://host[:port]` or `http://host[:port]`, no path. For AWS:
    /// `https://s3.<region>.amazonaws.com`; R2: `https://<account>.r2.cloudflarestorage.com`.
    pub endpoint: String,
    /// Bucket name.
    pub bucket: String,
    /// Signing region (`us-east-1` for MinIO, `auto` for R2).
    pub region: String,
    /// Path-style URLs (`endpoint/bucket/key`), as MinIO and R2 accept; otherwise
    /// virtual-hosted (`bucket.endpoint/key`). A bucket name with dots over https always
    /// uses path style: its host name would not match the store's certificate.
    pub path_style: bool,
    /// Access key pair.
    pub credentials: Credentials,
}

/// A failed request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The store answered with an error status.
    Status {
        /// HTTP status.
        status: u16,
        /// S3 error code from the body (`NoSuchKey`, `SignatureDoesNotMatch`, ...).
        code: String,
        /// What was asked.
        what: String,
    },
    /// Network, TLS or timeout.
    Transport(String),
    /// Reading a local file.
    Io(String),
    /// Bad settings or an answer that does not fit the request.
    Invalid(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Status { status, code, what } if code.is_empty() => {
                write!(f, "object store: {what}: HTTP {status}")
            }
            Self::Status { status, code, what } => {
                write!(f, "object store: {what}: HTTP {status} {code}")
            }
            Self::Transport(m) | Self::Io(m) | Self::Invalid(m) => write!(f, "object store: {m}"),
        }
    }
}

impl std::error::Error for Error {}

/// Result of this crate.
pub type Result<T> = std::result::Result<T, Error>;

/// A connection pool to one bucket. Cheap to share; all methods take `&self`.
#[derive(Clone)]
pub struct Client {
    inner: Arc<Inner>,
}

struct Inner {
    cfg: Config,
    agent: ureq::Agent,
    /// `scheme://authority` requests go to.
    base: String,
    /// The `Host` header (and signed host).
    host: String,
    /// Path before the key: `/bucket/` or `/`.
    prefix: String,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("endpoint", &self.inner.cfg.endpoint)
            .field("bucket", &self.inner.cfg.bucket)
            .finish_non_exhaustive()
    }
}

/// What [`Client::put_file`] stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Put {
    /// Bytes sent.
    pub size: u64,
    /// Hex SHA-256 of the bytes; the store checked the body against it.
    pub sha256: String,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn valid_bucket(b: &str) -> bool {
    (3..=63).contains(&b.len())
        && b.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'.')
}

impl Client {
    /// A client for `cfg`.
    ///
    /// # Errors
    ///
    /// [`Error::Invalid`] for an endpoint that is not `http(s)://host[:port]` or a bucket
    /// name S3 would refuse.
    pub fn new(cfg: Config) -> Result<Self> {
        let (scheme, authority) = cfg
            .endpoint
            .trim_end_matches('/')
            .split_once("://")
            .ok_or_else(|| {
                Error::Invalid(format!(
                    "endpoint '{}' needs http:// or https://",
                    cfg.endpoint
                ))
            })?;
        if !matches!(scheme, "http" | "https") {
            return Err(Error::Invalid(format!(
                "endpoint '{}' must use http or https",
                cfg.endpoint
            )));
        }
        if authority.is_empty() || authority.contains(['/', '@', '?', '#']) {
            return Err(Error::Invalid(format!(
                "endpoint '{}' must be scheme://host[:port] with no path or user",
                cfg.endpoint
            )));
        }
        if !valid_bucket(&cfg.bucket) {
            return Err(Error::Invalid(format!(
                "bucket name '{}' must be 3 to 63 of a-z, 0-9, '-' or '.'",
                cfg.bucket
            )));
        }
        // A bucket name with dots as a host name does not match the store's wildcard
        // certificate (`*.s3.amazonaws.com` covers one label), so over https such buckets
        // go in the path, as the AWS SDKs do.
        let path_style = cfg.path_style || (scheme == "https" && cfg.bucket.contains('.'));
        let (host, prefix) = if path_style {
            (authority.to_owned(), format!("/{}/", cfg.bucket))
        } else {
            (format!("{}.{authority}", cfg.bucket), "/".to_owned())
        };
        let provider = qulight_tls::provider();
        let tls = TlsConfig::builder()
            .provider(TlsProvider::Rustls)
            .root_certs(RootCerts::PlatformVerifier)
            .unversioned_rustls_crypto_provider(provider)
            .build();
        let agent = ureq::Agent::config_builder()
            .tls_config(tls)
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_recv_response(Some(Duration::from_secs(60)))
            .timeout_recv_body(Some(Duration::from_secs(120)))
            .user_agent(format!("qulight/{}", env!("CARGO_PKG_VERSION")))
            .build()
            .new_agent();
        Ok(Self {
            inner: Arc::new(Inner {
                base: format!("{scheme}://{host}"),
                host,
                prefix,
                agent,
                cfg,
            }),
        })
    }

    /// The bucket this client talks to.
    #[must_use]
    pub fn bucket(&self) -> &str {
        &self.inner.cfg.bucket
    }

    fn path(&self, key: &str) -> String {
        sigv4::encode_path(&format!("{}{key}", self.inner.prefix))
    }

    /// Signed headers for a request (host, date, payload hash, authorization).
    fn sign(&self, method: &str, path: &str, payload: &str) -> Vec<(&'static str, String)> {
        let i = &self.inner;
        let date = sigv4::amz_date(now_secs());
        let signed = [
            ("host", i.host.as_str()),
            ("x-amz-content-sha256", payload),
            ("x-amz-date", date.as_str()),
        ];
        let auth = sigv4::authorization(
            &i.cfg.credentials,
            &sigv4::Signable {
                method,
                canonical_uri: path,
                query: &[],
                headers: &signed,
                payload_sha256: payload,
            },
            &date,
            &i.cfg.region,
            "s3",
        );
        vec![
            ("host", i.host.clone()),
            ("x-amz-content-sha256", payload.to_owned()),
            ("x-amz-date", date),
            ("authorization", auth),
        ]
    }

    fn fail(what: String, mut resp: ureq::http::Response<ureq::Body>) -> Error {
        let status = resp.status().as_u16();
        let body = resp
            .body_mut()
            .with_config()
            .limit(8 * 1024)
            .read_to_string()
            .unwrap_or_default();
        let code = body
            .split_once("<Code>")
            .and_then(|(_, r)| r.split_once("</Code>"))
            .map_or_else(String::new, |(c, _)| c.chars().take(64).collect());
        Error::Status { status, code, what }
    }

    /// Calls a body-less request, retrying once on a network error or a 5xx answer.
    fn call(
        &self,
        method: &str,
        key: &str,
        extra: &[(&str, String)],
    ) -> Result<ureq::http::Response<ureq::Body>> {
        let path = self.path(key);
        let url = format!("{}{path}", self.inner.base);
        let empty = sigv4::sha256_hex(b"");
        let mut last = None;
        for _ in 0..2 {
            let req = match method {
                "GET" => self.inner.agent.get(&url),
                "HEAD" => self.inner.agent.head(&url),
                "DELETE" => self.inner.agent.delete(&url),
                _ => return Err(Error::Invalid(format!("unsupported method {method}"))),
            };
            let mut req = req;
            for (k, v) in self.sign(method, &path, &empty) {
                req = req.header(k, v);
            }
            for (k, v) in extra {
                req = req.header(*k, v);
            }
            match req.call() {
                Ok(r) if r.status().is_server_error() => {
                    last = Some(Self::fail(format!("{method} {key}"), r));
                }
                Ok(r) => return Ok(r),
                Err(e) => last = Some(Error::Transport(format!("{method} {key}: {e}"))),
            }
        }
        Err(last.unwrap_or_else(|| Error::Transport(format!("{method} {key} failed"))))
    }

    /// Uploads a local file under `key`. The SHA-256 of the file is sent in the signed
    /// `x-amz-content-sha256` header, so the store refuses a body that does not match it.
    ///
    /// # Errors
    ///
    /// When the file cannot be read or the store refuses or cannot be reached.
    pub fn put_file(&self, key: &str, file: &Path) -> Result<Put> {
        let io_err = |e: io::Error| Error::Io(format!("reading {}: {e}", file.display()));
        let mut f = File::open(file).map_err(io_err)?;
        let mut ctx = digest::Context::new(&digest::SHA256);
        let mut buf = vec![0u8; 64 * 1024];
        let mut size = 0u64;
        loop {
            let n = f.read(&mut buf).map_err(io_err)?;
            if n == 0 {
                break;
            }
            ctx.update(&buf[..n]);
            size += n as u64;
        }
        drop(buf);
        let sha = sigv4::hex(ctx.finish().as_ref());
        let f = File::open(file).map_err(io_err)?;
        self.put(
            key,
            ureq::SendBody::from_owned_reader(f.take(size)),
            size,
            &sha,
        )?;
        Ok(Put { size, sha256: sha })
    }

    /// Uploads `body` under `key`.
    ///
    /// # Errors
    ///
    /// When the store refuses or cannot be reached.
    pub fn put_bytes(&self, key: &str, body: &[u8]) -> Result<()> {
        let sha = sigv4::sha256_hex(body);
        self.put(
            key,
            ureq::SendBody::from_owned_reader(io::Cursor::new(body.to_vec())),
            body.len() as u64,
            &sha,
        )
    }

    fn put(&self, key: &str, body: ureq::SendBody<'_>, size: u64, sha: &str) -> Result<()> {
        let path = self.path(key);
        let url = format!("{}{path}", self.inner.base);
        let mut req = self.inner.agent.put(&url);
        for (k, v) in self.sign("PUT", &path, sha) {
            req = req.header(k, v);
        }
        // At least 256 KiB/s, never under a minute.
        let secs = (size / (256 * 1024)).max(60);
        let resp = req
            .header("content-length", size.to_string())
            .header("content-type", "application/octet-stream")
            .config()
            .timeout_send_body(Some(Duration::from_secs(secs)))
            .build()
            .send(body)
            .map_err(|e| Error::Transport(format!("PUT {key}: {e}")))?;
        if resp.status().is_success() {
            Ok(())
        } else {
            Err(Self::fail(format!("PUT {key}"), resp))
        }
    }

    /// Size of the object, `None` when it does not exist.
    ///
    /// # Errors
    ///
    /// When the store refuses or cannot be reached.
    pub fn head(&self, key: &str) -> Result<Option<u64>> {
        let resp = self.call("HEAD", key, &[])?;
        match resp.status().as_u16() {
            200 => resp
                .headers()
                .get("content-length")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse().ok())
                .map(Some)
                .ok_or_else(|| Error::Invalid(format!("HEAD {key}: no content-length"))),
            404 => Ok(None),
            _ => Err(Self::fail(format!("HEAD {key}"), resp)),
        }
    }

    /// Reads `len` bytes at `offset` with a range request.
    ///
    /// # Errors
    ///
    /// When the store refuses, cannot be reached, or returns a different length.
    pub fn get_range(&self, key: &str, offset: u64, len: usize) -> Result<Vec<u8>> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let end = u64::try_from(len)
            .ok()
            .and_then(|n| offset.checked_add(n - 1))
            .ok_or_else(|| Error::Invalid(format!("GET {key}: range at {offset} is too far")))?;
        let mut resp = self.call("GET", key, &[("range", format!("bytes={offset}-{end}"))])?;
        let status = resp.status().as_u16();
        if status != 206 && !(status == 200 && offset == 0) {
            return Err(Self::fail(format!("GET {key} bytes {offset}-{end}"), resp));
        }
        // A part of the object must be the part asked for: a store or proxy that sends
        // another range of the same length would otherwise be taken as these bytes.
        if status == 206 {
            let got = resp
                .headers()
                .get("content-range")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().strip_prefix("bytes "))
                .and_then(|v| v.split_once('/'))
                .and_then(|(r, _)| r.split_once('-'))
                .and_then(|(a, b)| {
                    Some((a.trim().parse::<u64>().ok()?, b.trim().parse::<u64>().ok()?))
                });
            if got != Some((offset, end)) {
                return Err(Error::Invalid(format!(
                    "GET {key} bytes {offset}-{end}: the store sent another range"
                )));
            }
        }
        let body = resp
            .body_mut()
            .with_config()
            .limit(len as u64 + 1)
            .read_to_vec()
            .map_err(|e| Error::Transport(format!("GET {key}: {e}")))?;
        if body.len() != len {
            return Err(Error::Invalid(format!(
                "GET {key} bytes {offset}-{end}: got {} bytes",
                body.len()
            )));
        }
        Ok(body)
    }

    /// Deletes the object; a missing object counts as deleted.
    ///
    /// # Errors
    ///
    /// When the store refuses or cannot be reached.
    pub fn delete(&self, key: &str) -> Result<()> {
        let resp = self.call("DELETE", key, &[])?;
        match resp.status().as_u16() {
            200 | 204 | 404 => Ok(()),
            _ => Err(Self::fail(format!("DELETE {key}"), resp)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(endpoint: &str, bucket: &str) -> Config {
        Config {
            endpoint: endpoint.to_owned(),
            bucket: bucket.to_owned(),
            region: "us-east-1".to_owned(),
            path_style: true,
            credentials: Credentials::new("id", "secret"),
        }
    }

    #[test]
    fn settings_are_checked() {
        assert!(Client::new(cfg("http://127.0.0.1:9000", "qulight")).is_ok());
        assert!(Client::new(cfg("https://s3.us-east-1.amazonaws.com/", "my.bucket-1")).is_ok());
        for bad in [
            "127.0.0.1:9000",
            "ftp://x",
            "http://u:p@x",
            "http://x/path",
            "http://",
        ] {
            assert!(Client::new(cfg(bad, "qulight")).is_err(), "{bad}");
        }
        for bad in ["ab", "Upper", "under_score"] {
            assert!(Client::new(cfg("http://x", bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn urls_by_style() {
        let c = Client::new(cfg("http://127.0.0.1:9000", "qulight"))
            .unwrap_or_else(|e| unreachable!("{e}"));
        assert_eq!(c.inner.host, "127.0.0.1:9000");
        assert_eq!(
            c.path("p1/20261204/seal-1.pls"),
            "/qulight/p1/20261204/seal-1.pls"
        );
        let mut v = cfg("https://s3.eu-west-1.amazonaws.com", "qulight");
        v.path_style = false;
        let c = Client::new(v).unwrap_or_else(|e| unreachable!("{e}"));
        assert_eq!(c.inner.host, "qulight.s3.eu-west-1.amazonaws.com");
        assert_eq!(c.inner.base, "https://qulight.s3.eu-west-1.amazonaws.com");
        assert_eq!(c.path("a b"), "/a%20b");
        assert!(!format!("{c:?}").contains("secret"));
    }

    #[test]
    fn dotted_bucket_over_https_uses_path_style() {
        // `my.bucket.s3.amazonaws.com` does not match the `*.s3.amazonaws.com`
        // certificate, so such buckets go in the path, as the AWS SDKs do.
        let mut v = cfg("https://s3.eu-west-1.amazonaws.com", "my.bucket");
        v.path_style = false;
        let c = Client::new(v).unwrap_or_else(|e| unreachable!("{e}"));
        assert_eq!(c.inner.host, "s3.eu-west-1.amazonaws.com");
        assert_eq!(c.path("k"), "/my.bucket/k");
        // Plain http has no certificate to match: virtual-hosted as asked.
        let mut v = cfg("http://minio.local:9000", "my.bucket");
        v.path_style = false;
        let c = Client::new(v).unwrap_or_else(|e| unreachable!("{e}"));
        assert_eq!(c.inner.host, "my.bucket.minio.local:9000");
    }

    #[test]
    fn range_offset_overflow_is_an_error() {
        let c = Client::new(cfg("http://127.0.0.1:9", "qulight"))
            .unwrap_or_else(|e| unreachable!("{e}"));
        assert!(matches!(
            c.get_range("k", u64::MAX, 2),
            Err(Error::Invalid(_))
        ));
    }

    /// Answers one request with `reply` on a local port.
    fn one_reply(reply: &'static str) -> String {
        use std::io::Write;
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap_or_else(|e| unreachable!("{e}"));
        let addr = l.local_addr().unwrap_or_else(|e| unreachable!("{e}"));
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = l.accept() {
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf);
                let _ = s.write_all(reply.as_bytes());
            }
        });
        format!("http://{addr}")
    }

    #[test]
    fn partial_reply_must_be_the_range_asked_for() {
        // Same length, other bytes: 100-104 instead of 0-4.
        let wrong = one_reply(
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 100-104/1000\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello",
        );
        let c = Client::new(cfg(&wrong, "qulight")).unwrap_or_else(|e| unreachable!("{e}"));
        assert!(
            matches!(c.get_range("k", 0, 5), Err(Error::Invalid(_))),
            "a reply for another range was taken as data"
        );
        let right = one_reply(
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-4/1000\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello",
        );
        let c = Client::new(cfg(&right, "qulight")).unwrap_or_else(|e| unreachable!("{e}"));
        assert_eq!(c.get_range("k", 0, 5).as_deref(), Ok(&b"hello"[..]));
    }

    /// Runs against a real S3-compatible store when `QULIGHT_TEST_S3_ENDPOINT`,
    /// `QULIGHT_TEST_S3_BUCKET` (existing), `QULIGHT_TEST_S3_ACCESS_KEY_ID` and
    /// `QULIGHT_TEST_S3_SECRET_ACCESS_KEY` are set (for example a local MinIO).
    #[test]
    fn live_round_trip() {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let (Some(endpoint), Some(bucket), Some(id), Some(secret)) = (
            var("QULIGHT_TEST_S3_ENDPOINT"),
            var("QULIGHT_TEST_S3_BUCKET"),
            var("QULIGHT_TEST_S3_ACCESS_KEY_ID"),
            var("QULIGHT_TEST_S3_SECRET_ACCESS_KEY"),
        ) else {
            return;
        };
        let mut c = cfg(&endpoint, &bucket);
        c.credentials = Credentials::new(id, secret.clone());
        let client = Client::new(c.clone()).unwrap_or_else(|e| unreachable!("{e}"));
        let key = "qulight-test/live round trip.bin";
        let data: Vec<u8> = (0..300_000u32).map(|i| (i * 7 % 251) as u8).collect();
        let dir = tempfile::tempdir().unwrap_or_else(|e| unreachable!("{e}"));
        let file = dir.path().join("f");
        std::fs::write(&file, &data).unwrap_or_else(|e| unreachable!("{e}"));
        let put = client
            .put_file(key, &file)
            .unwrap_or_else(|e| unreachable!("{e}"));
        assert_eq!(put.size, data.len() as u64);
        assert_eq!(client.head(key), Ok(Some(data.len() as u64)));
        assert_eq!(
            client.get_range(key, 1000, 5000).as_deref(),
            Ok(&data[1000..6000])
        );
        assert_eq!(
            client.get_range(key, 299_960, 40).as_deref(),
            Ok(&data[299_960..])
        );
        client
            .put_bytes("qulight-test/small", b"hello")
            .unwrap_or_else(|e| unreachable!("{e}"));
        assert_eq!(
            client.get_range("qulight-test/small", 0, 5).as_deref(),
            Ok(&b"hello"[..])
        );
        // Past the end, a missing key, and a wrong secret are errors, not data.
        assert!(client.get_range(key, 299_990, 40).is_err());
        assert!(client.get_range("qulight-test/none", 0, 4).is_err());
        assert_eq!(client.head("qulight-test/none"), Ok(None));
        c.credentials = Credentials::new(c.credentials.access_key_id.clone(), "wrong");
        let bad = Client::new(c).unwrap_or_else(|e| unreachable!("{e}"));
        let e = bad
            .head(key)
            .err()
            .map_or_else(String::new, |e| e.to_string());
        assert!(e.contains("403"), "{e}");
        let e = bad
            .put_bytes("qulight-test/x", b"x")
            .err()
            .map_or_else(String::new, |e| e.to_string());
        assert!(
            e.contains("SignatureDoesNotMatch") && !e.contains(&secret),
            "{e}"
        );
        client.delete(key).unwrap_or_else(|e| unreachable!("{e}"));
        client
            .delete("qulight-test/small")
            .unwrap_or_else(|e| unreachable!("{e}"));
        client.delete(key).unwrap_or_else(|e| unreachable!("{e}"));
        assert_eq!(client.head(key), Ok(None));
    }
}
