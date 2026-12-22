//! Server settings: defaults, then a TOML file, then `QULIGHT_*` environment variables,
//! then command line flags (each later source wins).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use qulight_normalise::PriceTable;
use qulight_store::SizeCap;

/// Name of the file read from the user's config folder when no `--config` flag or
/// `QULIGHT_CONFIG` variable is given, if it exists. The working folder is never searched:
/// anyone who can write there could otherwise change the settings (`auth = "none"`).
pub const DEFAULT_CONFIG_FILE: &str = "qulight.toml";

/// The config file looked for when none is named: `qulight/qulight.toml` in `%APPDATA%` on
/// Windows, else in `$XDG_CONFIG_HOME` (when absolute) or `~/.config`. `None` when no such
/// folder is known.
#[must_use]
pub fn default_config_path(env: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let non_empty = |name: &str| env(name).filter(|v| !v.is_empty());
    let base = if cfg!(windows) {
        non_empty("APPDATA").map(PathBuf::from).or_else(|| {
            non_empty("USERPROFILE").map(|h| PathBuf::from(h).join("AppData").join("Roaming"))
        })
    } else {
        non_empty("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| non_empty("HOME").map(|h| PathBuf::from(h).join(".config")))
    };
    base.filter(|p| p.is_absolute())
        .map(|b| b.join("qulight").join(DEFAULT_CONFIG_FILE))
}

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;
const GIB: u64 = 1024 * MIB;

/// The same per-user storage location used by a login service.
pub fn user_data_dir(env: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let absolute = |key| env(key).map(PathBuf::from).filter(|p| p.is_absolute());
    let home = if cfg!(windows) {
        absolute("LOCALAPPDATA")
            .or_else(|| absolute("USERPROFILE").map(|p| p.join("AppData/Local")))
    } else if cfg!(target_os = "macos") {
        absolute("HOME").map(|p| p.join("Library/Application Support"))
    } else {
        absolute("XDG_DATA_HOME").or_else(|| absolute("HOME").map(|p| p.join(".local/share")))
    };
    home.map(|p| p.join("qulight").join("data"))
}

pub(crate) fn in_checkout(path: &Path) -> bool {
    path.ancestors().any(|p| p.join(".git").exists())
}

fn implicit_data_dir(cwd: &Path, env: impl Fn(&str) -> Option<String>) -> PathBuf {
    // Preserve a pre-existing store, including a WAL awaiting recovery.
    let legacy = cwd.join("data");
    if in_checkout(cwd)
        && !legacy.join("catalog.db").exists()
        && !legacy.join("wal").exists()
        && let Some(location) = user_data_dir(env)
    {
        return location;
    }
    PathBuf::from("data")
}

/// Who may send data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthMode {
    /// Keys are required, except that when every listener is on a loopback address a
    /// request without a key is accepted into the `default` project. A request that does
    /// carry a key must always carry a valid one.
    Auto,
    /// Every request needs a valid key.
    Required,
    /// No key needed on any address; requests without a key go to the `default` project.
    None,
}

impl AuthMode {
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "auto" => Ok(Self::Auto),
            "required" => Ok(Self::Required),
            "none" => Ok(Self::None),
            other => Err(format!(
                "auth must be auto, required or none, not '{other}'"
            )),
        }
    }

    /// The name used in config files.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Required => "required",
            Self::None => "none",
        }
    }
}

/// The oldest TLS version `qulight serve` accepts when TLS is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsMinVersion {
    /// TLS 1.2 and 1.3, for old clients. A TLS 1.2 connection has no post-quantum key
    /// exchange.
    Tls12,
    /// TLS 1.3 only: every connection can use X25519MLKEM768.
    Tls13,
}

impl TlsMinVersion {
    fn parse(value: &str) -> Result<Self, String> {
        match value.trim() {
            "1.2" => Ok(Self::Tls12),
            "1.3" => Ok(Self::Tls13),
            other => Err(format!("tls_min_version must be 1.2 or 1.3, not '{other}'")),
        }
    }
}

/// How large the write-ahead log may grow before ingest pushes back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BacklogLimit {
    /// Half of what the log could use on its disk (free space plus the log itself),
    /// re-read every second, between two segments and 1 GiB.
    Auto,
    /// A fixed size in bytes.
    Bytes(u64),
    /// No limit: the log may fill the disk (it then stops and retries by itself).
    Off,
}

impl BacklogLimit {
    fn parse(value: &str) -> Result<Self, String> {
        let v = value.trim();
        if v.eq_ignore_ascii_case("auto") {
            Ok(Self::Auto)
        } else if v.eq_ignore_ascii_case("off") {
            Ok(Self::Off)
        } else {
            parse_size(v).map(Self::Bytes)
        }
    }
}

/// Settings for `qulight serve`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Folder for the catalog, the write-ahead log and the span store.
    pub data_dir: PathBuf,
    /// OTLP/HTTP listener (also accepts gRPC). `None` turns it off.
    pub http_listen: Option<SocketAddr>,
    /// OTLP/gRPC listener (also accepts HTTP). `None` turns it off.
    pub grpc_listen: Option<SocketAddr>,
    /// Who may send data.
    pub auth: AuthMode,
    /// Largest request body as sent (compressed), in bytes.
    pub max_body_bytes: u64,
    /// Largest request body after decompression, in bytes.
    pub max_decoded_bytes: u64,
    /// Bytes of request data held in memory at once, over all requests: bodies as sent,
    /// decompressed, and decoded for checking. Above it the server answers 429 (HTTP) or
    /// UNAVAILABLE (gRPC) and the client retries; a request that could not fit even alone
    /// gets 413 (`RESOURCE_EXHAUSTED` in gRPC).
    pub max_inflight_bytes: u64,
    /// Open connections per listener.
    pub max_connections: usize,
    /// Time allowed to receive one request body.
    pub request_timeout: Duration,
    /// Size at which the write-ahead log starts a new segment file.
    pub wal_segment_bytes: u64,
    /// Size of the write-ahead log (data the store has not taken in yet) above which
    /// requests get 429 (HTTP) or `RESOURCE_EXHAUSTED` with retry info (gRPC).
    pub wal_max_backlog: BacklogLimit,
    /// JSON file with price overrides, applied on top of the bundled price table. `None`
    /// uses the bundled table as it is.
    pub prices: Option<PathBuf>,
    /// Stored days older than this many days are deleted, a whole day at a time. 0 keeps
    /// everything.
    pub retention_days: u32,
    /// Retention per project name, over `retention_days` (0 keeps everything).
    pub project_retention_days: BTreeMap<String, u32>,
    /// Most bytes the store keeps on local disk; past it the oldest whole days are
    /// deleted, never the current UTC day.
    pub retention_max_bytes: SizeCap,
    /// Most local bytes per project name, checked as well as `retention_max_bytes`.
    pub project_retention_max_bytes: BTreeMap<String, u64>,
    /// A UTC day is sealed (recompressed into one file) this long after it ended ...
    pub seal_after: Duration,
    /// ... and once it got no new span for this long.
    pub seal_idle: Duration,
    /// ... or, when late spans keep coming, once the oldest one waited this long.
    pub seal_max_wait: Duration,
    /// Remote storage for sealed days; off (everything local) while no bucket is set.
    pub s3: S3Config,
    /// Serve the built-in web UI at `/` (when the build includes it). Off: its paths
    /// answer 404 and no asset is sent; the query API stays on.
    pub ui: bool,
    /// Release checks and automatic installation. No network requests by default.
    pub updates: &'static str,
    /// PEM certificate chain (leaf first) for TLS on both listeners. TLS is on when this
    /// and `tls_key` are set, off (plain HTTP and gRPC) when neither is.
    pub tls_cert: Option<PathBuf>,
    /// PEM private key that belongs to `tls_cert`.
    pub tls_key: Option<PathBuf>,
    /// The oldest TLS version accepted.
    pub tls_min_version: TlsMinVersion,
}

/// A secret setting: compared and cloned like a string, never shown by `Debug`.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct Secret(pub String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_empty() {
            "<unset>"
        } else {
            "<hidden>"
        })
    }
}

/// Tiering of sealed days to an S3-compatible store (Amazon S3, Cloudflare R2, `MinIO`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct S3Config {
    /// `https://host[:port]`; empty means AWS (`https://s3.<region>.amazonaws.com`).
    pub endpoint: String,
    /// Bucket (must exist).
    pub bucket: String,
    /// Signing region.
    pub region: String,
    /// Key prefix inside the bucket, empty or ending in `/`.
    pub prefix: String,
    /// Path-style URLs (`MinIO`, R2); false for virtual-hosted (AWS default).
    pub path_style: bool,
    /// Access key id.
    pub access_key_id: String,
    /// Secret access key.
    pub secret_access_key: Secret,
    /// Sealed days older than this many days are moved to the bucket.
    pub tier_after_days: u32,
}

impl Default for S3Config {
    fn default() -> Self {
        Self {
            endpoint: String::new(),
            bucket: String::new(),
            region: "us-east-1".to_owned(),
            prefix: String::new(),
            path_style: true,
            access_key_id: String::new(),
            secret_access_key: Secret::default(),
            tier_after_days: 7,
        }
    }
}

impl S3Config {
    /// True when a bucket is set (tiering on).
    #[must_use]
    pub fn enabled(&self) -> bool {
        !self.bucket.is_empty()
    }

    /// The endpoint to use: the one set, else AWS for the region.
    #[must_use]
    pub fn endpoint_url(&self) -> String {
        if self.endpoint.is_empty() {
            format!("https://s3.{}.amazonaws.com", self.region)
        } else {
            self.endpoint.trim_end_matches('/').to_owned()
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            data_dir: PathBuf::from("data"),
            http_listen: Some(SocketAddr::from(([127, 0, 0, 1], 4318))),
            grpc_listen: Some(SocketAddr::from(([127, 0, 0, 1], 4317))),
            auth: AuthMode::Auto,
            // One default OpenTelemetry SDK export batch (512 items) of 50 KB LLM spans is
            // about 26 MB (24.4 MiB), uncompressed (no SDK compresses by default). 28 MiB takes it
            // and keeps a 50 KB span burst under 48 MB peak RSS: see docs/benchmarks.md.
            max_body_bytes: 28 * MIB,
            max_decoded_bytes: 28 * MIB,
            max_inflight_bytes: 28 * MIB,
            max_connections: 256,
            request_timeout: Duration::from_secs(30),
            wal_segment_bytes: 64 * MIB,
            wal_max_backlog: BacklogLimit::Auto,
            prices: None,
            retention_days: 0,
            project_retention_days: BTreeMap::new(),
            retention_max_bytes: SizeCap::Auto,
            project_retention_max_bytes: BTreeMap::new(),
            seal_after: Duration::from_secs(3600),
            seal_idle: Duration::from_secs(600),
            seal_max_wait: Duration::from_secs(3600),
            s3: S3Config::default(),
            ui: true,
            updates: "off",
            tls_cert: None,
            tls_key: None,
            tls_min_version: TlsMinVersion::Tls13,
        }
    }
}

/// One setting: its name in the config file, environment and flags.
struct Key {
    file: &'static str,
    env: &'static str,
    flag: &'static str,
    help: &'static str,
}

const KEYS: &[Key] = &[
    Key {
        file: "data_dir",
        env: "QULIGHT_DATA_DIR",
        flag: "--data-dir",
        help: "folder for the catalog, the write-ahead log and stored spans [default: data, or per-user storage for a new store in a Git checkout]",
    },
    Key {
        file: "http_listen",
        env: "QULIGHT_HTTP_LISTEN",
        flag: "--http-listen",
        help: "OTLP/HTTP address, or off [default: 127.0.0.1:4318]",
    },
    Key {
        file: "grpc_listen",
        env: "QULIGHT_GRPC_LISTEN",
        flag: "--grpc-listen",
        help: "OTLP/gRPC address, or off [default: 127.0.0.1:4317]",
    },
    Key {
        file: "auth",
        env: "QULIGHT_AUTH",
        flag: "--auth",
        help: "auto, required or none [default: auto: keys required unless only on loopback]",
    },
    Key {
        file: "tls_cert",
        env: "QULIGHT_TLS_CERT",
        flag: "--tls-cert",
        help: "PEM certificate chain; with tls_key, both listeners serve TLS with post-quantum key exchange, reloaded when the files change [default: none: plain HTTP and gRPC]",
    },
    Key {
        file: "tls_key",
        env: "QULIGHT_TLS_KEY",
        flag: "--tls-key",
        help: "PEM private key for tls_cert [default: none]",
    },
    Key {
        file: "tls_min_version",
        env: "QULIGHT_TLS_MIN_VERSION",
        flag: "--tls-min-version",
        help: "oldest TLS version accepted, 1.3 or 1.2 (1.2 has no post-quantum key exchange) [default: 1.3]",
    },
    Key {
        file: "max_body_bytes",
        env: "QULIGHT_MAX_BODY_BYTES",
        flag: "--max-body-bytes",
        help: "largest request as sent [default: 28MiB]",
    },
    Key {
        file: "max_decoded_bytes",
        env: "QULIGHT_MAX_DECODED_BYTES",
        flag: "--max-decoded-bytes",
        help: "largest request after decompression [default: 28MiB]",
    },
    Key {
        file: "max_inflight_bytes",
        env: "QULIGHT_MAX_INFLIGHT_BYTES",
        flag: "--max-inflight-bytes",
        help: "request bytes held at once before answering 429 [default: 28MiB]",
    },
    Key {
        file: "max_connections",
        env: "QULIGHT_MAX_CONNECTIONS",
        flag: "--max-connections",
        help: "open connections per listener [default: 256]",
    },
    Key {
        file: "request_timeout_secs",
        env: "QULIGHT_REQUEST_TIMEOUT_SECS",
        flag: "--request-timeout-secs",
        help: "seconds allowed to receive a request body [default: 30]",
    },
    Key {
        file: "wal_segment_bytes",
        env: "QULIGHT_WAL_SEGMENT_BYTES",
        flag: "--wal-segment-bytes",
        help: "write-ahead log segment size [default: 64MiB]",
    },
    Key {
        file: "wal_max_backlog_bytes",
        env: "QULIGHT_WAL_MAX_BACKLOG_BYTES",
        flag: "--wal-max-backlog-bytes",
        help: "log size above which ingest answers 429, a size, auto or off [default: auto: half of the free disk space plus the log, 128MiB to 1GiB]",
    },
    Key {
        file: "prices",
        env: "QULIGHT_PRICES",
        flag: "--prices",
        help: "JSON file of model price overrides added to the bundled prices [default: none]",
    },
    Key {
        file: "retention_days",
        env: "QULIGHT_RETENTION_DAYS",
        flag: "--retention-days",
        help: "delete stored days older than this many days, 0 keeps all [default: 0]",
    },
    Key {
        file: "project_retention_days",
        env: "QULIGHT_PROJECT_RETENTION_DAYS",
        flag: "--project-retention-days",
        help: "retention per project, like 'web=30,batch=7' (a TOML table in the file) [default: none]",
    },
    Key {
        file: "retention_max_bytes",
        env: "QULIGHT_RETENTION_MAX_BYTES",
        flag: "--retention-max-bytes",
        help: "local store size above which the oldest whole days are deleted (never the current UTC day), a size, auto or off [default: auto: set at start to the store plus the free disk space, less 10% of that (at least 1GiB), never less than the store holds]",
    },
    Key {
        file: "project_retention_max_bytes",
        env: "QULIGHT_PROJECT_RETENTION_MAX_BYTES",
        flag: "--project-retention-max-bytes",
        help: "size cap per project, like 'web=20GiB,batch=5GiB' (a TOML table in the file) [default: none]",
    },
    Key {
        file: "seal_after_minutes",
        env: "QULIGHT_SEAL_AFTER_MINUTES",
        flag: "--seal-after-minutes",
        help: "seal (recompress) a UTC day this many minutes after it ends [default: 60]",
    },
    Key {
        file: "seal_idle_minutes",
        env: "QULIGHT_SEAL_IDLE_MINUTES",
        flag: "--seal-idle-minutes",
        help: "... once it got no new span for this many minutes [default: 10]",
    },
    Key {
        file: "seal_max_wait_minutes",
        env: "QULIGHT_SEAL_MAX_WAIT_MINUTES",
        flag: "--seal-max-wait-minutes",
        help: "... or, when late spans keep coming, once the oldest waited this many minutes (at least the idle time) [default: 60]",
    },
    Key {
        file: "s3_bucket",
        env: "QULIGHT_S3_BUCKET",
        flag: "--s3-bucket",
        help: "move sealed days to this S3, R2 or MinIO bucket (turns tiering on) [default: none]",
    },
    Key {
        file: "s3_endpoint",
        env: "QULIGHT_S3_ENDPOINT",
        flag: "--s3-endpoint",
        help: "object store URL, like http://127.0.0.1:9000 [default: AWS for the region]",
    },
    Key {
        file: "s3_region",
        env: "QULIGHT_S3_REGION",
        flag: "--s3-region",
        help: "signing region, 'auto' for R2 [default: us-east-1]",
    },
    Key {
        file: "s3_prefix",
        env: "QULIGHT_S3_PREFIX",
        flag: "--s3-prefix",
        help: "key prefix in the bucket [default: none]",
    },
    Key {
        file: "s3_path_style",
        env: "QULIGHT_S3_PATH_STYLE",
        flag: "--s3-path-style",
        help: "true for endpoint/bucket/key URLs (MinIO, R2), false for bucket.endpoint/key (a bucket name with dots over https always uses endpoint/bucket/key) [default: true]",
    },
    Key {
        file: "s3_access_key_id",
        env: "QULIGHT_S3_ACCESS_KEY_ID",
        flag: "--s3-access-key-id",
        help: "access key id [default: env AWS_ACCESS_KEY_ID]",
    },
    Key {
        file: "s3_secret_access_key",
        env: "QULIGHT_S3_SECRET_ACCESS_KEY",
        flag: "--s3-secret-access-key",
        help: "secret key; prefer the env variable over the flag [default: env AWS_SECRET_ACCESS_KEY]",
    },
    Key {
        file: "tier_after_days",
        env: "QULIGHT_TIER_AFTER_DAYS",
        flag: "--tier-after-days",
        help: "move sealed days older than this many days to the bucket [default: 7]",
    },
    Key {
        file: "updates",
        env: "QULIGHT_UPDATES",
        flag: "--updates",
        help: "stable releases: off, notify (check GitHub daily) or auto (login service only) [default: off]",
    },
    Key {
        file: "ui",
        env: "QULIGHT_UI",
        flag: "--ui",
        help: "serve the built-in web UI at /, true or false (off: its paths answer 404) [default: true]",
    },
];

/// One `qulight serve` setting as documented: its key in the config file, its environment
/// variable, its flag and its help line (which ends in `[default: ...]`). The docs site
/// builds the configuration reference from this list, so it cannot drift from the code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingDoc {
    /// Key in the TOML config file.
    pub file: &'static str,
    /// `QULIGHT_*` environment variable.
    pub env: &'static str,
    /// Command line flag.
    pub flag: &'static str,
    /// One-line help, ending in `[default: ...]`.
    pub help: &'static str,
}

/// Every `qulight serve` setting, in `--help` order.
pub fn settings() -> impl Iterator<Item = SettingDoc> {
    KEYS.iter().map(|k| SettingDoc {
        file: k.file,
        env: k.env,
        flag: k.flag,
        help: k.help,
    })
}

/// Help text for the settings, one line each.
#[must_use]
pub fn options_help() -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "  {:<26}{}",
        "--config <FILE>",
        format_args!(
            "config file [default: qulight/{DEFAULT_CONFIG_FILE} in the user config folder if present; env QULIGHT_CONFIG]"
        )
    );
    for key in KEYS {
        let _ = writeln!(
            out,
            "  {:<26}{} (env {})",
            format!("{} <VALUE>", key.flag),
            key.help,
            key.env
        );
    }
    out.push_str("\nSizes take a plain byte count or a KiB, MiB, GiB or TiB suffix (8MiB).\n");
    out
}

/// A scalar from the TOML file.
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum FileValue {
    Int(i64),
    Bool(bool),
    Str(String),
    /// `project_retention_days = { web = 30, batch = 7 }`,
    /// `project_retention_max_bytes = { web = "20GiB" }`.
    Table(BTreeMap<String, TableValue>),
}

/// A value in a TOML table setting: a number or a string (a size like `"20GiB"`).
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum TableValue {
    Int(i64),
    Str(String),
}

impl std::fmt::Display for TableValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Int(i) => write!(f, "{i}"),
            Self::Str(s) => f.write_str(s),
        }
    }
}

impl FileValue {
    fn into_string(self) -> String {
        match self {
            Self::Int(i) => i.to_string(),
            Self::Bool(b) => b.to_string(),
            Self::Str(s) => s,
            Self::Table(t) => t
                .into_iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(","),
        }
    }
}

fn parse_bool(value: &str) -> Result<bool, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        _ => Err(format!("'{value}' is not true or false")),
    }
}

fn parse_days(value: &str) -> Result<u32, String> {
    u32::try_from(parse_count(value)?).map_err(|_| format!("'{value}' is too large"))
}

/// `web=30,batch=7`.
fn parse_project_days(value: &str) -> Result<BTreeMap<String, u32>, String> {
    let mut out = BTreeMap::new();
    for part in value.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (name, days) = part
            .split_once('=')
            .ok_or_else(|| format!("'{part}' must look like project=days"))?;
        let name = name.trim();
        if !qulight_catalog::valid_project_name(name) {
            return Err(format!("'{name}' is not a valid project name"));
        }
        out.insert(name.to_owned(), parse_days(days)?);
    }
    Ok(out)
}

fn non_empty(value: &str) -> Option<String> {
    let v = value.trim();
    (!v.is_empty()).then(|| v.to_owned())
}

/// `web=20GiB,batch=5GiB`.
fn parse_project_sizes(value: &str) -> Result<BTreeMap<String, u64>, String> {
    let mut out = BTreeMap::new();
    for part in value.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (name, size) = part
            .split_once('=')
            .ok_or_else(|| format!("'{part}' must look like project=size"))?;
        let name = name.trim();
        if !qulight_catalog::valid_project_name(name) {
            return Err(format!("'{name}' is not a valid project name"));
        }
        out.insert(name.to_owned(), parse_size(size)?);
    }
    Ok(out)
}

/// `off`, `auto` or a size.
fn parse_size_cap(value: &str) -> Result<SizeCap, String> {
    let v = value.trim();
    if v.eq_ignore_ascii_case("auto") {
        Ok(SizeCap::Auto)
    } else if v.eq_ignore_ascii_case("off") {
        Ok(SizeCap::Off)
    } else {
        match parse_size(v)? {
            0 => Err("retention_max_bytes must be more than 0 (or off)".to_owned()),
            n => Ok(SizeCap::Bytes(n)),
        }
    }
}

/// Parses a size: `1048576`, `512KiB`, `8MiB`, `1GiB`, `1TiB` (also `KB`/`MB`/`GB`/`TB`
/// as binary units).
///
/// # Errors
///
/// A message for a value that is not a size.
pub fn parse_size(value: &str) -> Result<u64, String> {
    let v = value.trim();
    let split = v.find(|c: char| !c.is_ascii_digit()).unwrap_or(v.len());
    let (num, unit) = v.split_at(split);
    let n: u64 = num
        .parse()
        .map_err(|_| format!("'{value}' is not a size (try 8MiB or 8388608)"))?;
    let mult = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kb" | "kib" => KIB,
        "m" | "mb" | "mib" => MIB,
        "g" | "gb" | "gib" => GIB,
        "t" | "tb" | "tib" => GIB * 1024,
        _ => return Err(format!("'{value}' has an unknown size unit")),
    };
    n.checked_mul(mult)
        .ok_or_else(|| format!("'{value}' is too large"))
}

fn parse_listen(value: &str) -> Result<Option<SocketAddr>, String> {
    let v = value.trim();
    if v.is_empty() || v.eq_ignore_ascii_case("off") {
        return Ok(None);
    }
    v.parse().map(Some).map_err(|_| {
        format!("'{value}' is not an address like 127.0.0.1:4318 or [::]:4318 (or off)")
    })
}

fn parse_count(value: &str) -> Result<u64, String> {
    value
        .trim()
        .parse()
        .map_err(|_| format!("'{value}' is not a whole number"))
}

impl Config {
    /// Applies one setting by its file name.
    fn set(&mut self, key: &str, value: &str) -> Result<(), String> {
        match key {
            "data_dir" => {
                if value.trim().is_empty() {
                    return Err("data_dir must not be empty".to_owned());
                }
                self.data_dir = PathBuf::from(value);
            }
            "http_listen" => self.http_listen = parse_listen(value)?,
            "grpc_listen" => self.grpc_listen = parse_listen(value)?,
            "auth" => self.auth = AuthMode::parse(value.trim())?,
            "max_body_bytes" => self.max_body_bytes = parse_size(value)?,
            "max_decoded_bytes" => self.max_decoded_bytes = parse_size(value)?,
            "max_inflight_bytes" => self.max_inflight_bytes = parse_size(value)?,
            "max_connections" => {
                self.max_connections = usize::try_from(parse_count(value)?)
                    .map_err(|_| format!("'{value}' is too large"))?;
            }
            "request_timeout_secs" => {
                self.request_timeout = Duration::from_secs(parse_count(value)?);
            }
            "wal_segment_bytes" => self.wal_segment_bytes = parse_size(value)?,
            "wal_max_backlog_bytes" => self.wal_max_backlog = BacklogLimit::parse(value)?,
            "retention_days" => self.retention_days = parse_days(value)?,
            "project_retention_days" => {
                self.project_retention_days = parse_project_days(value)?;
            }
            "retention_max_bytes" => self.retention_max_bytes = parse_size_cap(value)?,
            "project_retention_max_bytes" => {
                self.project_retention_max_bytes = parse_project_sizes(value)?;
            }
            "seal_after_minutes" => {
                self.seal_after = Duration::from_secs(parse_count(value)?.saturating_mul(60));
            }
            "seal_idle_minutes" => {
                self.seal_idle = Duration::from_secs(parse_count(value)?.saturating_mul(60));
            }
            "seal_max_wait_minutes" => {
                self.seal_max_wait = Duration::from_secs(parse_count(value)?.saturating_mul(60));
            }
            "s3_endpoint" => value.trim().clone_into(&mut self.s3.endpoint),
            "s3_bucket" => value.trim().clone_into(&mut self.s3.bucket),
            "s3_region" => {
                self.s3.region = non_empty(value).ok_or("s3_region must not be empty")?;
            }
            "s3_prefix" => {
                let mut p = value.trim().trim_matches('/').to_owned();
                if !p.is_empty() {
                    p.push('/');
                }
                self.s3.prefix = p;
            }
            "s3_path_style" => self.s3.path_style = parse_bool(value)?,
            "s3_access_key_id" => value.trim().clone_into(&mut self.s3.access_key_id),
            "s3_secret_access_key" => self.s3.secret_access_key = Secret(value.trim().to_owned()),
            "tier_after_days" => self.s3.tier_after_days = parse_days(value)?,
            "ui" => self.ui = parse_bool(value)?,
            "updates" => {
                self.updates = match value.trim() {
                    "off" => "off",
                    "notify" => "notify",
                    "auto" => "auto",
                    _ => return Err("updates must be off, notify or auto".to_owned()),
                }
            }
            "tls_cert" => self.tls_cert = non_empty(value).map(PathBuf::from),
            "tls_key" => self.tls_key = non_empty(value).map(PathBuf::from),
            "tls_min_version" => self.tls_min_version = TlsMinVersion::parse(value)?,
            "prices" => {
                self.prices = if value.trim().is_empty() {
                    None
                } else {
                    Some(PathBuf::from(value))
                };
            }
            other => return Err(format!("unknown setting '{other}'")),
        }
        Ok(())
    }

    /// Applies the settings in a TOML file.
    ///
    /// # Errors
    ///
    /// A message naming the file and the bad setting.
    pub fn apply_file(&mut self, path: &Path) -> Result<(), String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read config file {}: {e}", path.display()))?;
        self.apply_toml(&text)
            .map_err(|e| format!("config file {}: {e}", path.display()))
    }

    /// Checks a config file's text the way `qulight serve` would read it: every key known,
    /// every value valid, and the settings fitting together. Environment variables and
    /// flags are not applied. `qulight settings set` checks a file with this before it
    /// writes it.
    ///
    /// # Errors
    ///
    /// The message `qulight serve` would stop with.
    pub fn check_file_text(text: &str) -> Result<(), String> {
        let mut config = Self::default();
        config.apply_toml(text)?;
        // The S3 keys may come from the environment (the AWS variables included), so a
        // file without them is not wrong on its own.
        if config.s3.access_key_id.is_empty() {
            "set elsewhere".clone_into(&mut config.s3.access_key_id);
        }
        if config.s3.secret_access_key.0.is_empty() {
            config.s3.secret_access_key = Secret("set elsewhere".to_owned());
        }
        config.validate()
    }

    fn apply_toml(&mut self, text: &str) -> Result<(), String> {
        let table: BTreeMap<String, FileValue> = toml::from_str(text).map_err(|e| e.to_string())?;
        for (key, value) in table {
            self.set(&key, &value.into_string())?;
        }
        Ok(())
    }

    /// Builds the settings from defaults, a config file, the environment (through `env`)
    /// and `flags` (the arguments after `qulight serve`).
    ///
    /// # Errors
    ///
    /// A message for an unknown flag, a bad value or settings that do not fit together.
    pub fn load(flags: &[String], env: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let mut parsed: Vec<(&'static str, String)> = Vec::new();
        let mut config_path: Option<PathBuf> = None;
        let mut it = flags.iter();
        while let Some(arg) = it.next() {
            let (name, inline) = match arg.split_once('=') {
                Some((n, v)) if n.starts_with("--") => (n, Some(v.to_owned())),
                _ => (arg.as_str(), None),
            };
            let mut value = || -> Result<String, String> {
                match &inline {
                    Some(v) => Ok(v.clone()),
                    None => it
                        .next()
                        .cloned()
                        .ok_or_else(|| format!("{name} needs a value")),
                }
            };
            if name == "--config" {
                config_path = Some(PathBuf::from(value()?));
                continue;
            }
            let Some(key) = KEYS.iter().find(|k| k.flag == name) else {
                return Err(format!("unknown argument '{arg}'"));
            };
            parsed.push((key.file, value()?));
        }

        let mut config = Self {
            data_dir: PathBuf::new(),
            ..Self::default()
        };
        let config_path = config_path.or_else(|| {
            env("QULIGHT_CONFIG")
                .filter(|p| !p.is_empty())
                .map(PathBuf::from)
        });
        if let Some(path) = config_path {
            config.apply_file(&path)?;
        } else if let Some(path) = default_config_path(&env)
            && path.is_file()
        {
            config.apply_file(&path)?;
        }
        for key in KEYS {
            if let Some(value) = env(key.env) {
                config
                    .set(key.file, &value)
                    .map_err(|e| format!("{}: {e}", key.env))?;
            }
        }
        for (file, value) in parsed {
            config.set(file, &value)?;
        }
        if config.data_dir.as_os_str().is_empty() {
            config.data_dir = implicit_data_dir(&std::env::current_dir().unwrap_or_default(), &env);
        }
        // The usual AWS variables, when the Qulight ones are not set.
        if config.s3.access_key_id.is_empty() {
            config.s3.access_key_id = env("AWS_ACCESS_KEY_ID").unwrap_or_default();
        }
        if config.s3.secret_access_key.0.is_empty() {
            config.s3.secret_access_key = Secret(env("AWS_SECRET_ACCESS_KEY").unwrap_or_default());
        }
        config.validate()?;
        Ok(config)
    }

    /// Checks that the settings make sense together.
    ///
    /// # Errors
    ///
    /// A message naming the setting that is wrong.
    pub fn validate(&self) -> Result<(), String> {
        if self.http_listen.is_none() && self.grpc_listen.is_none() {
            return Err("both listeners are off: set http_listen or grpc_listen".to_owned());
        }
        if self.max_body_bytes == 0 || self.max_decoded_bytes == 0 {
            return Err("max_body_bytes and max_decoded_bytes must be above 0".to_owned());
        }
        if self.max_decoded_bytes > u64::from(u32::MAX) / 2 {
            return Err("max_decoded_bytes must be under 2GiB".to_owned());
        }
        // An uncompressed request is held once; a budget below either limit would refuse
        // the largest allowed request forever. (A compressed request holds the body as
        // sent and decompressed for a moment; one whose two sizes add up to more than the
        // budget gets 413.)
        let needed = self.max_body_bytes.max(self.max_decoded_bytes);
        if self.max_inflight_bytes < needed {
            return Err(format!(
                "max_inflight_bytes ({}) must be at least max_body_bytes and max_decoded_bytes ({needed})",
                self.max_inflight_bytes
            ));
        }
        if let BacklogLimit::Bytes(n) = self.wal_max_backlog
            && n < 2 * self.wal_segment_bytes
        {
            return Err(format!(
                "wal_max_backlog_bytes ({n}) must be at least two write-ahead log segments ({})",
                2 * self.wal_segment_bytes
            ));
        }
        if self.max_connections == 0 {
            return Err("max_connections must be above 0".to_owned());
        }
        if self.request_timeout.is_zero() {
            return Err("request_timeout_secs must be above 0".to_owned());
        }
        match (&self.tls_cert, &self.tls_key) {
            (Some(_), None) => {
                return Err(
                    "tls_cert is set but tls_key is not: TLS needs both (QULIGHT_TLS_KEY)"
                        .to_owned(),
                );
            }
            (None, Some(_)) => {
                return Err(
                    "tls_key is set but tls_cert is not: TLS needs both (QULIGHT_TLS_CERT)"
                        .to_owned(),
                );
            }
            _ => {}
        }
        let s3 = &self.s3;
        if s3.enabled() {
            if s3.access_key_id.is_empty() || s3.secret_access_key.0.is_empty() {
                return Err("s3_bucket is set but the access key is missing: set QULIGHT_S3_ACCESS_KEY_ID and QULIGHT_S3_SECRET_ACCESS_KEY (or AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY)".to_owned());
            }
            let url = s3.endpoint_url();
            if !(url.starts_with("https://") || url.starts_with("http://")) {
                return Err(format!(
                    "s3_endpoint '{url}' must start with http:// or https://"
                ));
            }
        } else if !s3.endpoint.is_empty() {
            return Err("s3_endpoint is set but s3_bucket is not".to_owned());
        }
        Ok(())
    }

    /// The price table to use: the bundled one, with the entries of the `prices` file applied
    /// on top when one is set.
    ///
    /// # Errors
    ///
    /// A message naming the file when it cannot be read or is not a valid price table.
    pub fn load_prices(&self) -> Result<PriceTable, String> {
        let Some(path) = &self.prices else {
            return Ok(PriceTable::bundled().clone());
        };
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read price file {}: {e}", path.display()))?;
        PriceTable::bundled_with_overrides(&text)
            .map_err(|e| format!("price file {}: {e}", path.display()))
    }

    /// True when the listeners serve TLS (a certificate and key are set).
    #[must_use]
    pub fn tls_enabled(&self) -> bool {
        self.tls_cert.is_some() && self.tls_key.is_some()
    }

    /// True when every enabled listener is on a loopback address.
    #[must_use]
    pub fn loopback_only(&self) -> bool {
        [self.http_listen, self.grpc_listen]
            .into_iter()
            .flatten()
            .all(|a| a.ip().is_loopback())
    }

    /// True when requests without a key are accepted (into the `default` project).
    #[must_use]
    pub fn anonymous_allowed(&self) -> bool {
        match self.auth {
            AuthMode::Auto => self.loopback_only(),
            AuthMode::Required => false,
            AuthMode::None => true,
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code fails loudly")]
    use super::*;

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn checkout_defaults_preserve_existing_stores() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("repo");
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        let env = |_: &str| Some(tmp.path().display().to_string());
        assert_eq!(implicit_data_dir(&dir, env), user_data_dir(env).unwrap());
        std::fs::create_dir(dir.join("data")).unwrap();
        std::fs::write(dir.join("data/catalog.db"), []).unwrap();
        assert_eq!(implicit_data_dir(&dir, env), PathBuf::from("data"));
    }

    #[test]
    fn zero_config_defaults() {
        let c = Config::load(&[], no_env).unwrap();
        assert_eq!(c, Config::default());
        assert!(c.loopback_only());
        assert!(c.anonymous_allowed());
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("123").unwrap(), 123);
        assert_eq!(parse_size("4KiB").unwrap(), 4096);
        assert_eq!(parse_size("8MiB").unwrap(), 8 * MIB);
        assert_eq!(parse_size("8 mb").unwrap(), 8 * MIB);
        assert_eq!(parse_size("1GiB").unwrap(), GIB);
        assert!(parse_size("MiB").is_err());
        assert!(parse_size("5 parsecs").is_err());
        assert!(parse_size("99999999999999999999GiB").is_err());
    }

    #[test]
    fn precedence_file_then_env_then_flags() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("p.toml");
        std::fs::write(
            &file,
            "data_dir = \"from-file\"\nmax_body_bytes = \"1MiB\"\nmax_connections = 7\nauth = \"required\"\n",
        )
        .unwrap();
        let env = |k: &str| match k {
            "QULIGHT_DATA_DIR" => Some("from-env".to_owned()),
            "QULIGHT_MAX_CONNECTIONS" => Some("9".to_owned()),
            _ => None,
        };
        let path = file.to_str().unwrap();
        let c = Config::load(&args(&["--config", path, "--data-dir=from-flag"]), env).unwrap();
        assert_eq!(c.data_dir, PathBuf::from("from-flag"));
        assert_eq!(c.max_connections, 9);
        assert_eq!(c.max_body_bytes, MIB);
        assert_eq!(c.auth, AuthMode::Required);
        assert!(!c.anonymous_allowed());
    }

    #[test]
    fn config_path_from_env() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("p.toml");
        std::fs::write(&file, "grpc_listen = \"off\"\n").unwrap();
        let path = file.to_str().unwrap().to_owned();
        let c = Config::load(&[], |k| (k == "QULIGHT_CONFIG").then(|| path.clone())).unwrap();
        assert_eq!(c.grpc_listen, None);
    }

    #[test]
    fn working_folder_file_is_not_read_but_user_config_folder_is() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_str().unwrap().to_owned();
        // A qulight.toml in the current folder must never be picked up on its own. The tests
        // run in the crate folder, which has none, so check the path logic instead.
        let none = |_: &str| None;
        assert_eq!(default_config_path(none), None);
        // Set only the config location. HOME would also change the default
        // data directory inside a Git checkout on Unix.
        let env = |k: &str| matches!(k, "APPDATA" | "XDG_CONFIG_HOME").then(|| home.clone());
        let path = default_config_path(env).unwrap();
        assert_eq!(path, tmp.path().join("qulight").join("qulight.toml"));
        assert!(!path.starts_with(std::env::current_dir().unwrap()));

        // Missing file: defaults. Present: read.
        assert_eq!(Config::load(&[], env).unwrap(), Config::default());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            "auth = \"required\"
",
        )
        .unwrap();
        assert_eq!(Config::load(&[], env).unwrap().auth, AuthMode::Required);
        // A relative XDG_CONFIG_HOME is ignored, as the XDG spec says.
        if !cfg!(windows) {
            let rel = |k: &str| (k == "XDG_CONFIG_HOME").then(|| "relative".to_owned());
            assert_eq!(default_config_path(rel), None);
        }
    }

    #[test]
    fn errors_are_clear() {
        let e = Config::load(&args(&["--nope"]), no_env).unwrap_err();
        assert!(e.contains("unknown argument '--nope'"), "{e}");
        let e = Config::load(&args(&["--http-listen"]), no_env).unwrap_err();
        assert!(e.contains("needs a value"), "{e}");
        let e = Config::load(&args(&["--http-listen", "localhost"]), no_env).unwrap_err();
        assert!(e.contains("not an address"), "{e}");
        let e = Config::load(
            &args(&["--http-listen", "off", "--grpc-listen", "off"]),
            no_env,
        )
        .unwrap_err();
        assert!(e.contains("both listeners are off"), "{e}");
        let e = Config::load(&args(&["--max-inflight-bytes", "1MiB"]), no_env).unwrap_err();
        assert!(e.contains("max_inflight_bytes"), "{e}");
        let e =
            Config::load(&[], |k| (k == "QULIGHT_AUTH").then(|| "maybe".to_owned())).unwrap_err();
        assert!(e.contains("QULIGHT_AUTH"), "{e}");

        let mut c = Config::default();
        assert!(
            c.apply_toml("bogus = 1\n")
                .unwrap_err()
                .contains("unknown setting")
        );
        assert!(c.apply_toml("data_dir = [1]\n").is_err());
    }

    #[test]
    fn wal_backlog_limit() {
        assert_eq!(Config::default().wal_max_backlog, BacklogLimit::Auto);
        let load = |v: &str| Config::load(&args(&["--wal-max-backlog-bytes", v]), no_env);
        assert_eq!(load("off").unwrap().wal_max_backlog, BacklogLimit::Off);
        assert_eq!(load("AUTO").unwrap().wal_max_backlog, BacklogLimit::Auto);
        assert_eq!(
            load("512MiB").unwrap().wal_max_backlog,
            BacklogLimit::Bytes(512 * MIB)
        );
        let e = load("64MiB").unwrap_err();
        assert!(e.contains("two write-ahead log segments"), "{e}");
        let c = Config::load(&[], |k| {
            (k == "QULIGHT_WAL_MAX_BACKLOG_BYTES").then(|| "1GiB".to_owned())
        })
        .unwrap();
        assert_eq!(c.wal_max_backlog, BacklogLimit::Bytes(GIB));
        assert!(load("lots").is_err());
    }

    #[test]
    fn prices_setting_and_loading() {
        let tmp = tempfile::tempdir().unwrap();
        let prices = tmp.path().join("prices.json");
        std::fs::write(
            &prices,
            r#"{"models":[{"id":"my-model","input":1,"output":2}]}"#,
        )
        .unwrap();
        let file = tmp.path().join("p.toml");
        std::fs::write(&file, format!("prices = '{}'\n", prices.display())).unwrap();
        let c = Config::load(&args(&["--config", file.to_str().unwrap()]), no_env).unwrap();
        assert_eq!(c.prices.as_deref(), Some(prices.as_path()));
        let t = c.load_prices().unwrap();
        assert!(t.lookup("my-model", 0).is_some());
        assert!(t.lookup("gpt-5", 0).is_some());

        // Env beats the file, a flag beats the env.
        let env = |k: &str| (k == "QULIGHT_PRICES").then(|| "from-env.json".to_owned());
        let c = Config::load(&args(&["--config", file.to_str().unwrap()]), env).unwrap();
        assert_eq!(c.prices, Some(PathBuf::from("from-env.json")));
        let c = Config::load(&args(&["--prices", "flag.json"]), env).unwrap();
        assert_eq!(c.prices, Some(PathBuf::from("flag.json")));

        // No file: the bundled table.
        let c = Config::default();
        assert_eq!(&c.load_prices().unwrap(), PriceTable::bundled());
    }

    #[test]
    fn bad_price_files_give_clear_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let mut c = Config {
            prices: Some(tmp.path().join("missing.json")),
            ..Config::default()
        };
        let e = c.load_prices().unwrap_err();
        assert!(
            e.contains("cannot read price file") && e.contains("missing.json"),
            "{e}"
        );
        let bad = tmp.path().join("bad.json");
        std::fs::write(&bad, r#"{"models":[{"id":"x","input":-1,"output":1}]}"#).unwrap();
        c.prices = Some(bad);
        let e = c.load_prices().unwrap_err();
        assert!(
            e.contains("price file") && e.contains("bad.json") && e.contains("input"),
            "{e}"
        );
    }

    #[test]
    fn size_cap_settings() {
        // auto by default.
        assert_eq!(Config::default().retention_max_bytes, SizeCap::Auto);
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("p.toml");
        std::fs::write(
            &file,
            "retention_max_bytes = \"50GiB\"\nproject_retention_max_bytes = { web = \"20GiB\", batch = 1048576 }\n",
        )
        .unwrap();
        let c = Config::load(&args(&["--config", file.to_str().unwrap()]), no_env).unwrap();
        assert_eq!(c.retention_max_bytes, SizeCap::Bytes(50 * GIB));
        assert_eq!(
            c.project_retention_max_bytes,
            BTreeMap::from([("batch".to_owned(), MIB), ("web".to_owned(), 20 * GIB)])
        );
        // Env and flag forms; off and a TiB size.
        let env = |k: &str| {
            (k == "QULIGHT_PROJECT_RETENTION_MAX_BYTES").then(|| "web=5GiB, batch=1TiB".to_owned())
        };
        let c = Config::load(&args(&["--retention-max-bytes", "off"]), env).unwrap();
        assert_eq!(c.retention_max_bytes, SizeCap::Off);
        assert_eq!(c.project_retention_max_bytes["web"], 5 * GIB);
        assert_eq!(c.project_retention_max_bytes["batch"], 1024 * GIB);
        let c = Config::load(&args(&["--retention-max-bytes", "AUTO"]), no_env).unwrap();
        assert_eq!(c.retention_max_bytes, SizeCap::Auto);
        // Bad values say what is wrong.
        let e = Config::load(&args(&["--retention-max-bytes", "0"]), no_env).unwrap_err();
        assert!(e.contains("more than 0"), "{e}");
        let e = Config::load(&args(&["--retention-max-bytes", "lots"]), no_env).unwrap_err();
        assert!(e.contains("not a size"), "{e}");
        let e = Config::load(&args(&["--project-retention-max-bytes", "web"]), no_env).unwrap_err();
        assert!(e.contains("project=size"), "{e}");
        let e = Config::load(
            &args(&["--project-retention-max-bytes", "a b=1GiB"]),
            no_env,
        )
        .unwrap_err();
        assert!(e.contains("not a valid project name"), "{e}");
    }

    #[test]
    fn retention_sealing_and_s3_settings() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("p.toml");
        std::fs::write(
            &file,
            "retention_days = 90
project_retention_days = { web = 30, batch = 7 }
seal_after_minutes = 5
s3_bucket = \"pl-days\"
s3_endpoint = \"http://127.0.0.1:9000/\"
s3_prefix = \"/prod/\"
",
        )
        .unwrap();
        let env = |k: &str| match k {
            "AWS_ACCESS_KEY_ID" => Some("AKID".to_owned()),
            "QULIGHT_S3_SECRET_ACCESS_KEY" => Some("s3cr3t".to_owned()),
            _ => None,
        };
        let c = Config::load(&args(&["--config", file.to_str().unwrap()]), env).unwrap();
        assert_eq!(c.retention_days, 90);
        assert_eq!(
            c.project_retention_days,
            BTreeMap::from([("batch".to_owned(), 7), ("web".to_owned(), 30)])
        );
        assert_eq!(c.seal_after, Duration::from_secs(300));
        assert_eq!(c.seal_idle, Duration::from_secs(600));
        assert_eq!(c.seal_max_wait, Duration::from_secs(3600));
        assert!(c.s3.enabled());
        assert_eq!(c.s3.endpoint_url(), "http://127.0.0.1:9000");
        assert_eq!(c.s3.prefix, "prod/");
        assert_eq!(c.s3.access_key_id, "AKID");
        assert_eq!(c.s3.tier_after_days, 7);
        assert!(c.s3.path_style);
        let shown = format!("{c:?}");
        assert!(
            !shown.contains("s3cr3t") && shown.contains("<hidden>"),
            "{shown}"
        );

        // The flag form of per-project retention, and AWS as the default endpoint.
        let c = Config::load(
            &args(&[
                "--project-retention-days",
                "web=3, api=0",
                "--s3-bucket",
                "b-1",
                "--s3-region",
                "eu-west-1",
            ]),
            env,
        )
        .unwrap();
        assert_eq!(c.project_retention_days["web"], 3);
        assert_eq!(c.project_retention_days["api"], 0);
        assert_eq!(c.s3.endpoint_url(), "https://s3.eu-west-1.amazonaws.com");

        for (flags, want) in [
            (&["--s3-bucket", "b"][..], "access key is missing"),
            (&["--s3-endpoint", "http://x"][..], "s3_bucket is not"),
            (&["--project-retention-days", "web"][..], "project=days"),
            (
                &["--project-retention-days", "Bad Name=3"][..],
                "not a valid project name",
            ),
            (&["--s3-path-style", "maybe"][..], "true or false"),
        ] {
            let e = Config::load(&args(flags), no_env).unwrap_err();
            assert!(e.contains(want), "{flags:?}: {e}");
        }
    }

    #[test]
    fn ui_switch_from_file_env_and_flag() {
        assert!(Config::default().ui);
        assert!(Config::load(&[], no_env).unwrap().ui);
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("p.toml");
        std::fs::write(&file, "ui = false\n").unwrap();
        let c = Config::load(&args(&["--config", file.to_str().unwrap()]), no_env).unwrap();
        assert!(!c.ui);
        let off = |k: &str| (k == "QULIGHT_UI").then(|| "off".to_owned());
        assert!(!Config::load(&[], off).unwrap().ui);
        // The flag wins over the environment.
        assert!(Config::load(&args(&["--ui", "true"]), off).unwrap().ui);
        let e = Config::load(&args(&["--ui", "maybe"]), no_env).unwrap_err();
        assert!(e.contains("true or false"), "{e}");
    }

    #[test]
    fn tls_settings_from_file_env_and_flag() {
        let c = Config::load(&[], no_env).unwrap();
        assert!(!c.tls_enabled(), "TLS is off by default");
        assert_eq!(c.tls_min_version, TlsMinVersion::Tls13);

        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("p.toml");
        std::fs::write(
            &file,
            "tls_cert = \"/etc/q/cert.pem\"\ntls_key = \"/etc/q/key.pem\"\ntls_min_version = \"1.2\"\n",
        )
        .unwrap();
        let c = Config::load(&args(&["--config", file.to_str().unwrap()]), no_env).unwrap();
        assert!(c.tls_enabled());
        assert_eq!(c.tls_cert.as_deref(), Some(Path::new("/etc/q/cert.pem")));
        assert_eq!(c.tls_min_version, TlsMinVersion::Tls12);

        let env = |k: &str| match k {
            "QULIGHT_TLS_CERT" => Some("env-cert.pem".to_owned()),
            "QULIGHT_TLS_KEY" => Some("env-key.pem".to_owned()),
            _ => None,
        };
        let c = Config::load(&args(&["--tls-key", "flag-key.pem"]), env).unwrap();
        assert_eq!(c.tls_cert.as_deref(), Some(Path::new("env-cert.pem")));
        assert_eq!(c.tls_key.as_deref(), Some(Path::new("flag-key.pem")));

        let e = Config::load(&args(&["--tls-cert", "c.pem"]), no_env).unwrap_err();
        assert!(e.contains("tls_key is not"), "{e}");
        let e = Config::load(&args(&["--tls-key", "k.pem"]), no_env).unwrap_err();
        assert!(e.contains("tls_cert is not"), "{e}");
        let e = Config::load(&args(&["--tls-min-version", "1.1"]), no_env).unwrap_err();
        assert!(e.contains("1.2 or 1.3"), "{e}");
        // An empty value turns TLS off again.
        let c = Config::load(&args(&["--tls-cert=", "--tls-key="]), env).unwrap();
        assert!(!c.tls_enabled());
    }

    #[test]
    fn public_bind_needs_keys_in_auto_mode() {
        let c = Config::load(&args(&["--http-listen", "0.0.0.0:4318"]), no_env).unwrap();
        assert!(!c.loopback_only());
        assert!(!c.anonymous_allowed());
        let c = Config::load(
            &args(&["--http-listen", "0.0.0.0:4318", "--auth", "none"]),
            no_env,
        )
        .unwrap();
        assert!(c.anonymous_allowed());
    }
}
