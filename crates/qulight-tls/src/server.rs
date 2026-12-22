//! TLS for `qulight serve`: the same provider as the clients (X25519MLKEM768 first), a
//! certificate and key read from PEM files, and a reload when those files change.
//!
//! The rustls server takes the first group in the client's list that it supports, so a
//! client that prefers X25519MLKEM768 (Qulight's own clients do) gets it.
//!
//! Reloading costs nothing while the server is idle: there is no timer and no file watcher.
//! A new handshake reads the two files at most once per configured check interval and
//! loads them only when their contents changed: size and modification time can both stay
//! the same when a file is replaced. Between checks only a SHA-256 of each file is kept,
//! and the buffer the key was read into is wiped. A reload that fails (a half-written file,
//! a key that does not match) keeps the certificate in use. [`CertFiles::reload`] forces a
//! reload at once, for `SIGHUP`.

use std::fs::File;
use std::io::{self, ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use ring::digest::{SHA256, SHA256_OUTPUT_LEN, digest};
use rustls::pki_types::pem::{self, PemObject};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls::{ServerConfig, SupportedProtocolVersion, version};
use zeroize::Zeroizing;

use crate::provider;

/// The oldest TLS version the server accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MinVersion {
    /// TLS 1.2 and 1.3. TLS 1.2 has no post-quantum key exchange: such a connection uses
    /// X25519, P-256 or P-384.
    Tls12,
    /// TLS 1.3 only (the default). Every connection can use X25519MLKEM768.
    #[default]
    Tls13,
}

/// How often a handshake may look at the files for a change, by default.
pub const DEFAULT_CHECK_EVERY: Duration = Duration::from_secs(60);

/// Called after a reload: `Ok` with a short note, or `Err` with why the files were not
/// used (the previous certificate stays).
pub type ReloadReport = Box<dyn Fn(Result<String, String>) + Send + Sync>;

/// Most bytes read from the certificate file. A chain is a few KiB.
const MAX_CERT_FILE: usize = 1024 * 1024;

/// Most bytes read from the key file. The PEM of an RSA 8192 key is about 6 KiB.
const MAX_KEY_FILE: usize = 64 * 1024;

/// What one file held, to notice a change: the SHA-256 of its contents, or why it could
/// not be read.
type Fingerprint = Result<[u8; SHA256_OUTPUT_LEN], ErrorKind>;

/// The two files as read once, so what is compared is also what is loaded.
struct Contents {
    cert: io::Result<Vec<u8>>,
    /// Wiped when dropped.
    key: io::Result<Zeroizing<Vec<u8>>>,
}

impl Contents {
    fn read(cert: &Path, key: &Path) -> Self {
        let mut cert_pem = Vec::new();
        // Room for the largest file from the start: a buffer that grows would leave
        // unwiped copies of the key behind.
        let mut key_pem = Zeroizing::new(Vec::with_capacity(MAX_KEY_FILE + 1));
        Self {
            cert: read_bounded(cert, MAX_CERT_FILE, &mut cert_pem).map(|()| cert_pem),
            key: read_bounded(key, MAX_KEY_FILE, &mut key_pem).map(|()| key_pem),
        }
    }

    fn fingerprints(&self) -> (Fingerprint, Fingerprint) {
        fn of(file: Result<&[u8], &io::Error>) -> Fingerprint {
            let mut hash = [0; SHA256_OUTPUT_LEN];
            hash.copy_from_slice(digest(&SHA256, file.map_err(io::Error::kind)?).as_ref());
            Ok(hash)
        }
        (
            of(self.cert.as_ref().map(Vec::as_slice)),
            of(self.key.as_ref().map(|key| key.as_slice())),
        )
    }
}

/// Reads a whole file of at most `max` bytes into the empty `buf`, which does not grow if
/// it has room for `max + 1`.
fn read_bounded(path: &Path, max: usize, buf: &mut Vec<u8>) -> io::Result<()> {
    File::open(path)?.take(max as u64 + 1).read_to_end(buf)?;
    if buf.len() > max {
        return Err(io::Error::new(
            ErrorKind::FileTooLarge,
            format!("larger than {} KiB", max / 1024),
        ));
    }
    Ok(())
}

struct Current {
    key: Arc<CertifiedKey>,
    /// Fingerprints of the files last tried, whether that load worked or not, so a bad file
    /// is reported once and tried again only after it changes.
    tried: (Fingerprint, Fingerprint),
    checked: Instant,
}

/// A certificate chain and private key from two PEM files, reloaded when they change.
pub struct CertFiles {
    cert: PathBuf,
    key: PathBuf,
    check_every: Duration,
    current: Mutex<Current>,
    report: ReloadReport,
}

impl std::fmt::Debug for CertFiles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CertFiles")
            .field("cert", &self.cert)
            .field("key", &self.key)
            .field("check_every", &self.check_every)
            .finish_non_exhaustive()
    }
}

impl CertFiles {
    /// Reads the certificate chain (PEM, leaf first) and its private key (PEM: PKCS#8,
    /// PKCS#1 RSA or SEC1 EC) and checks that they belong together.
    ///
    /// # Errors
    ///
    /// A message naming the file: unreadable, no certificate or key in it, a key type that
    /// is not supported, or a key that does not match the certificate.
    pub fn load(
        cert: &Path,
        key: &Path,
        check_every: Duration,
        report: ReloadReport,
    ) -> Result<Self, String> {
        let contents = Contents::read(cert, key);
        let certified = load_pair(cert, key, &contents)?;
        Ok(Self {
            cert: cert.to_owned(),
            key: key.to_owned(),
            check_every,
            current: Mutex::new(Current {
                key: Arc::new(certified),
                tried: contents.fingerprints(),
                checked: Instant::now(),
            }),
            report,
        })
    }

    /// The certificate path.
    #[must_use]
    pub fn cert_path(&self) -> &Path {
        &self.cert
    }

    /// The private key path.
    #[must_use]
    pub fn key_path(&self) -> &Path {
        &self.key
    }

    /// Reads both files again now and uses them if they are valid. Reports the result.
    ///
    /// # Errors
    ///
    /// Why the files were not used; the previous certificate stays.
    pub fn reload(&self) -> Result<(), String> {
        let mut current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        self.reload_locked(&mut current, true)
    }

    fn reload_locked(&self, current: &mut Current, forced: bool) -> Result<(), String> {
        current.checked = Instant::now();
        // Opening a named pipe could wait forever, with every new connection behind it.
        if !forced && (is_special(&self.cert) || is_special(&self.key)) {
            return Ok(());
        }
        let contents = Contents::read(&self.cert, &self.key);
        let found = contents.fingerprints();
        if !forced && found == current.tried {
            return Ok(());
        }
        current.tried = found;
        match load_pair(&self.cert, &self.key, &contents) {
            Ok(certified) => {
                current.key = Arc::new(certified);
                (self.report)(Ok(format!(
                    "TLS certificate reloaded from {}",
                    self.cert.display()
                )));
                Ok(())
            }
            Err(e) => {
                (self.report)(Err(format!(
                    "TLS certificate not reloaded, the previous one stays: {e}"
                )));
                Err(e)
            }
        }
    }

    /// The certificate to present now, after a change check when one is due.
    fn current(&self) -> Arc<CertifiedKey> {
        let mut current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        if current.checked.elapsed() >= self.check_every {
            let _ = self.reload_locked(&mut current, false);
        }
        Arc::clone(&current.key)
    }
}

impl ResolvesServerCert for CertFiles {
    fn resolve(&self, _hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.current())
    }
}

/// Whether the path is something other than a file or a folder, such as a named pipe.
fn is_special(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| !m.is_file() && !m.is_dir())
}

/// What is wrong with a PEM file, in words only. The error's own text can quote the line it
/// stopped at, and in a key file that lost its line breaks that line is the key.
fn pem_problem(e: &pem::Error) -> &'static str {
    match e {
        pem::Error::MissingSectionEnd { .. } => "a section has no END line",
        pem::Error::IllegalSectionStart { .. } => "a BEGIN line is malformed",
        pem::Error::Base64Decode(_) => "the base64 text is not valid",
        pem::Error::NoItemsFound => "nothing found",
        _ => "not valid PEM",
    }
}

/// Parses a PEM certificate chain and private key and checks that they match. The paths are
/// for the messages.
fn load_pair(cert: &Path, key: &Path, contents: &Contents) -> Result<CertifiedKey, String> {
    let cert_pem = contents
        .cert
        .as_ref()
        .map_err(|e| format!("cannot read TLS certificate {}: {e}", cert.display()))?;
    let chain = CertificateDer::pem_slice_iter(cert_pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| {
            format!(
                "TLS certificate {}: not valid PEM: {}",
                cert.display(),
                pem_problem(&e)
            )
        })?;
    if chain.is_empty() {
        return Err(format!(
            "TLS certificate {}: no certificate found (expected PEM with 'BEGIN CERTIFICATE')",
            cert.display()
        ));
    }
    let key_pem = contents
        .key
        .as_ref()
        .map_err(|e| format!("cannot read TLS key {}: {e}", key.display()))?;
    let private = PrivateKeyDer::from_pem_slice(key_pem).map_err(|e| {
        format!(
            "TLS key {}: no usable private key found (expected PEM with 'BEGIN PRIVATE KEY', 'BEGIN EC PRIVATE KEY' or 'BEGIN RSA PRIVATE KEY'): {}",
            key.display(),
            pem_problem(&e)
        )
    })?;
    CertifiedKey::from_der(chain, private, &provider()).map_err(|e| match e {
        rustls::Error::InconsistentKeys(_) => format!(
            "TLS key {} does not match the certificate {}",
            key.display(),
            cert.display()
        ),
        other => format!(
            "TLS certificate {} or key {}: {other}",
            cert.display(),
            key.display()
        ),
    })
}

/// The server configuration: [`provider`] (X25519MLKEM768 first), the given TLS
/// versions, no client certificates, and ALPN `h2` then `http/1.1`, which gRPC clients
/// need over TLS.
///
/// # Errors
///
/// When rustls refuses the version and provider combination (not expected).
pub fn server_config(
    certs: Arc<CertFiles>,
    min_version: MinVersion,
) -> Result<Arc<ServerConfig>, String> {
    static TLS13: &[&SupportedProtocolVersion] = &[&version::TLS13];
    static TLS12: &[&SupportedProtocolVersion] = &[&version::TLS13, &version::TLS12];
    let versions = match min_version {
        MinVersion::Tls13 => TLS13,
        MinVersion::Tls12 => TLS12,
    };
    let mut config = ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(versions)
        .map_err(|e| format!("TLS settings: {e}"))?
        .with_no_client_auth()
        .with_cert_resolver(certs);
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code fails loudly")]
    use std::time::SystemTime;

    use super::*;

    fn testdata(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("testdata")
            .join(name)
    }

    fn quiet() -> ReloadReport {
        Box::new(|_| {})
    }

    #[test]
    fn loads_a_matching_pair() {
        let c = CertFiles::load(
            &testdata("localhost.cert.pem"),
            &testdata("localhost.key.pem"),
            DEFAULT_CHECK_EVERY,
            quiet(),
        )
        .unwrap();
        assert_eq!(c.current().cert.len(), 1);
    }

    #[test]
    fn wrong_key_is_refused() {
        let e = CertFiles::load(
            &testdata("localhost.cert.pem"),
            &testdata("second.key.pem"),
            DEFAULT_CHECK_EVERY,
            quiet(),
        )
        .unwrap_err();
        assert!(e.contains("does not match the certificate"), "{e}");
    }

    #[test]
    fn bad_files_are_refused_with_a_clear_message() {
        let dir = std::env::temp_dir().join(format!("qulight-tls-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let garbage = dir.join("garbage.pem");
        std::fs::write(&garbage, b"not a certificate\n").unwrap();
        let broken = dir.join("broken.pem");
        std::fs::write(
            &broken,
            b"-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        let key = testdata("localhost.key.pem");
        let cert = testdata("localhost.cert.pem");
        let load = |c: &Path, k: &Path| CertFiles::load(c, k, DEFAULT_CHECK_EVERY, quiet());

        let e = load(&garbage, &key).unwrap_err();
        assert!(e.contains("no certificate found"), "{e}");
        let e = load(&broken, &key).unwrap_err();
        assert!(e.contains("broken.pem"), "{e}");
        let e = load(&cert, &garbage).unwrap_err();
        assert!(e.contains("no usable private key"), "{e}");
        // A certificate given as the key.
        let e = load(&cert, &cert).unwrap_err();
        assert!(e.contains("no usable private key"), "{e}");
        let e = load(&dir.join("missing.pem"), &key).unwrap_err();
        assert!(e.contains("cannot read TLS certificate"), "{e}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn changed_files_are_picked_up_and_bad_ones_skipped() {
        let dir = std::env::temp_dir().join(format!("qulight-tls-reload-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (cert, key) = (dir.join("cert.pem"), dir.join("key.pem"));
        std::fs::copy(testdata("localhost.cert.pem"), &cert).unwrap();
        std::fs::copy(testdata("localhost.key.pem"), &key).unwrap();
        let reports = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&reports);
        let files = CertFiles::load(
            &cert,
            &key,
            Duration::ZERO,
            Box::new(move |r| sink.lock().unwrap().push(r.is_ok())),
        )
        .unwrap();
        let first = files.current().cert[0].clone();
        assert_eq!(files.current().cert[0], first, "unchanged files: same cert");
        assert!(reports.lock().unwrap().is_empty());

        // Only the certificate replaced so far (key not yet): refused, old one stays.
        std::fs::copy(testdata("second.cert.pem"), &cert).unwrap();
        assert_eq!(files.current().cert[0], first);
        assert_eq!(*reports.lock().unwrap(), [false]);
        // Asked again with nothing changed: not reported twice.
        assert_eq!(files.current().cert[0], first);
        assert_eq!(reports.lock().unwrap().len(), 1);

        std::fs::copy(testdata("second.key.pem"), &key).unwrap();
        let second = files.current().cert[0].clone();
        assert_ne!(second, first);
        assert_eq!(*reports.lock().unwrap(), [false, true]);

        // A forced reload of the same files works too.
        files.reload().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Copies a test file and gives the copy a fixed write time.
    fn copy_with_time(from: &str, to: &Path, time: SystemTime) {
        std::fs::copy(testdata(from), to).unwrap();
        let file = File::options().write(true).open(to).unwrap();
        file.set_modified(time).unwrap();
    }

    #[test]
    fn same_size_and_write_time_is_still_a_change() {
        let dir = std::env::temp_dir().join(format!("qulight-tls-same-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (cert, key) = (dir.join("cert.pem"), dir.join("key.pem"));
        let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let stamp = |p: &Path| {
            let meta = std::fs::metadata(p).unwrap();
            (meta.len(), meta.modified().unwrap())
        };
        copy_with_time("localhost.cert.pem", &cert, time);
        copy_with_time("localhost.key.pem", &key, time);
        let before = (stamp(&cert), stamp(&key));
        let reports = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&reports);
        let files = CertFiles::load(
            &cert,
            &key,
            Duration::ZERO,
            Box::new(move |r| sink.lock().unwrap().push(r.is_ok())),
        )
        .unwrap();
        let first = files.current().cert[0].clone();

        // The certificate alone does not match the key: reported once, the old one stays.
        copy_with_time("second.cert.pem", &cert, time);
        assert_eq!(files.current().cert[0], first);
        assert_eq!(files.current().cert[0], first);
        assert_eq!(*reports.lock().unwrap(), [false]);

        copy_with_time("second.key.pem", &key, time);
        assert_eq!(
            (stamp(&cert), stamp(&key)),
            before,
            "the point of this test"
        );
        let second = files.current().cert[0].clone();
        assert_ne!(second, first);
        assert_eq!(*reports.lock().unwrap(), [false, true]);

        // A new write time with the same contents is not a change.
        copy_with_time("second.cert.pem", &cert, time + Duration::from_secs(5));
        assert_eq!(files.current().cert[0], second);
        assert_eq!(reports.lock().unwrap().len(), 2);

        // A missing file is reported once too, and its return is a change.
        std::fs::remove_file(&key).unwrap();
        assert_eq!(files.current().cert[0], second);
        assert_eq!(files.current().cert[0], second);
        assert_eq!(*reports.lock().unwrap(), [false, true, false]);
        copy_with_time("second.key.pem", &key, time);
        assert_eq!(files.current().cert[0], second);
        assert_eq!(*reports.lock().unwrap(), [false, true, false, true]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn oversized_files_are_refused() {
        let dir = std::env::temp_dir().join(format!("qulight-tls-large-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let padded = |name: &str, to: &str, len: usize| {
            let mut pem = std::fs::read(testdata(name)).unwrap();
            pem.resize(len, b'\n');
            let path = dir.join(to);
            std::fs::write(&path, pem).unwrap();
            path
        };
        let load = |c: &Path, k: &Path| CertFiles::load(c, k, DEFAULT_CHECK_EVERY, quiet());
        let cert = padded("localhost.cert.pem", "cert.pem", MAX_CERT_FILE);
        let key = padded("localhost.key.pem", "key.pem", MAX_KEY_FILE);
        load(&cert, &key).unwrap();

        let large = padded("localhost.cert.pem", "large.cert.pem", MAX_CERT_FILE + 1);
        let e = load(&large, &key).unwrap_err();
        assert!(e.contains("large.cert.pem: larger than 1024 KiB"), "{e}");
        let large = padded("localhost.key.pem", "large.key.pem", MAX_KEY_FILE + 1);
        let e = load(&cert, &large).unwrap_err();
        assert!(e.contains("large.key.pem: larger than 64 KiB"), "{e}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn messages_never_quote_the_key() {
        let dir = std::env::temp_dir().join(format!("qulight-tls-quote-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let key = dir.join("one-line.pem");
        // The line breaks and the closing dashes are lost, so the BEGIN line is the key.
        let pem = std::fs::read_to_string(testdata("localhost.key.pem")).unwrap();
        let line = pem.replace('\n', "").replace("KEY-----", "KEY");
        std::fs::write(&key, &line).unwrap();
        let cert = testdata("localhost.cert.pem");
        // As the key, and as the certificate when the two settings are swapped.
        for (c, k) in [(&cert, &key), (&key, &cert)] {
            let e = CertFiles::load(c, k, DEFAULT_CHECK_EVERY, quiet()).unwrap_err();
            assert!(e.contains("a BEGIN line is malformed"), "{e}");
            // The bytes of "-----BEGIN" as a debug print shows them.
            assert!(
                !e.contains("45, 45, 45") && !e.contains(&line[40..60]),
                "{e}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_check_before_the_interval() {
        let dir = std::env::temp_dir().join(format!("qulight-tls-lazy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (cert, key) = (dir.join("cert.pem"), dir.join("key.pem"));
        std::fs::copy(testdata("localhost.cert.pem"), &cert).unwrap();
        std::fs::copy(testdata("localhost.key.pem"), &key).unwrap();
        let files = CertFiles::load(&cert, &key, Duration::from_secs(3600), quiet()).unwrap();
        let first = files.current().cert[0].clone();
        std::fs::copy(testdata("second.cert.pem"), &cert).unwrap();
        std::fs::copy(testdata("second.key.pem"), &key).unwrap();
        assert_eq!(files.current().cert[0], first);
        files.reload().unwrap();
        assert_ne!(files.current().cert[0], first);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
