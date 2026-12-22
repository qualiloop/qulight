//! The OTLP server: listeners, routing, auth, limits and the write path.
//!
//! Both listeners speak HTTP/1.1 and HTTP/2 and route by content type, so OTLP/HTTP and
//! OTLP/gRPC work on either port; the two default ports (4318 and 4317) are the ones every
//! OTLP exporter assumes. Without a certificate they are cleartext (HTTP/2 by prior
//! knowledge); with `tls_cert` and `tls_key` both serve TLS only (ALPN `h2` or
//! `http/1.1`), with the post-quantum provider from `qulight-tls`.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http::header::{
    ALLOW, AUTHORIZATION, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, RETRY_AFTER,
    WWW_AUTHENTICATE,
};
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto;
use qulight_api::{Api, Caller, Reply};
use qulight_catalog::{Catalog, CatalogError, Project};
use qulight_normalise::{Normaliser, PriceTable};
use qulight_store::{Engine, Recovery as StoreRecovery, StoreConfig};
use qulight_tls::server::{CertFiles, MinVersion};
use qulight_wal::record::{Encoding, RECORD_HEADER_LEN, RecordHeader, Signal};
use qulight_wal::{Recovery, Wal, WalConfig, WalError, WalFaults};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;

use crate::body::{self, BodyError, Chunks, Compression, Reservation, RespBody};
use crate::config::{AuthMode, Config};
use crate::cost;
use crate::idle::Activity;
use crate::otlp::{self, Checked};
use crate::pressure::{self, Pressure, WalState};
use crate::{fast, grpc, log, split};

/// Name of the project that takes requests without a key, when that is allowed.
pub const DEFAULT_PROJECT: &str = "default";
/// File name of the catalog inside the data folder.
pub const CATALOG_FILE: &str = "catalog.db";
/// Folder name of the write-ahead log inside the data folder.
pub const WAL_DIR: &str = "wal";
/// Folder name of the span store inside the data folder.
pub const STORE_DIR: &str = "store";

const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// Time allowed for a TLS handshake; a client that stalls in it loses its connection slot.
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);
/// A connection with no request in flight for this long is closed (HTTP/1 and HTTP/2), so
/// idle clients cannot hold every connection slot. OTLP exporters send every few seconds
/// and reconnect when needed.
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_H1_BUFFER: usize = 64 * 1024;
const MAX_H2_STREAMS: u32 = 64;
const MAX_HEADER_LIST: u32 = 16 * 1024;
/// Upper bound on blocking threads that decompress and check requests.
const MAX_DECODE_THREADS: usize = 16;

/// Why the server could not start.
#[derive(Debug)]
pub enum StartError {
    /// Bad settings.
    Config(String),
    /// The data folder could not be created.
    DataDir(String),
    /// The catalog could not be opened.
    Catalog(CatalogError),
    /// The write-ahead log could not be opened.
    Wal(WalError),
    /// The span store could not be opened.
    Store(qulight_store::Error),
    /// A listener could not bind.
    Bind(SocketAddr, std::io::Error),
    /// The price file is missing or invalid.
    Prices(String),
    /// The TLS certificate or key could not be used.
    Tls(String),
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Config(e) | Self::DataDir(e) | Self::Prices(e) | Self::Tls(e) => f.write_str(e),
            Self::Catalog(e) => write!(f, "{e}"),
            Self::Wal(e) => write!(f, "{e}"),
            Self::Store(e) => write!(f, "{e}"),
            Self::Bind(addr, e) => write!(f, "cannot listen on {addr}: {e}"),
        }
    }
}

impl std::error::Error for StartError {}

/// Shared by every request.
pub(crate) struct State {
    pub(crate) config: Config,
    pub(crate) catalog: Catalog,
    wal: Wal,
    pub(crate) store: Arc<Engine>,
    pub(crate) budget: Arc<Semaphore>,
    /// Size of `budget` when nothing is held.
    pub(crate) budget_total: usize,
    /// Limits how many requests are decoded at once (each on a blocking thread).
    decode_slots: Arc<Semaphore>,
    /// Size and state of the write-ahead log, for back pressure.
    pub(crate) pressure: Arc<Pressure>,
    anonymous: Option<Project>,
    api: Api,
}

/// A started server.
#[derive(Debug)]
pub struct Running {
    http_addr: Option<SocketAddr>,
    grpc_addr: Option<SocketAddr>,
    anonymous_allowed: bool,
    recovery: Recovery,
    prices: Arc<PriceTable>,
    shutdown: watch::Sender<bool>,
    tasks: Vec<JoinHandle<()>>,
    wal: Wal,
    store: Arc<Engine>,
    store_recovery: StoreRecovery,
    budget: Arc<Semaphore>,
    budget_total: usize,
    api: Api,
    tls: Option<Arc<CertFiles>>,
}

impl Running {
    /// The certificate files when the listeners serve TLS; [`CertFiles::reload`] reads them
    /// again (the server does that on `SIGHUP`).
    #[must_use]
    pub fn tls(&self) -> Option<&Arc<CertFiles>> {
        self.tls.as_ref()
    }

    /// Request bytes held in memory right now (received, decompressed and decoded data),
    /// counted against `max_inflight_bytes`.
    #[must_use]
    pub fn inflight_bytes(&self) -> usize {
        self.budget_total - self.budget.available_permits()
    }

    /// Bound address of the OTLP/HTTP listener.
    #[must_use]
    pub fn http_addr(&self) -> Option<SocketAddr> {
        self.http_addr
    }

    /// Bound address of the OTLP/gRPC listener.
    #[must_use]
    pub fn grpc_addr(&self) -> Option<SocketAddr> {
        self.grpc_addr
    }

    /// The price table in use: bundled prices plus the `prices` file, loaded at start.
    #[must_use]
    pub fn prices(&self) -> &PriceTable {
        &self.prices
    }

    /// Whether requests without a key are accepted.
    #[must_use]
    pub fn anonymous_allowed(&self) -> bool {
        self.anonymous_allowed
    }

    /// What write-ahead log recovery did on start.
    #[must_use]
    pub fn recovery(&self) -> &Recovery {
        &self.recovery
    }

    /// What the span store cleaned up on start, as far as it got when the server started:
    /// the day folders open after that ([`Engine::recovery`] waits for them and tells
    /// all).
    #[must_use]
    pub fn store_recovery(&self) -> &StoreRecovery {
        &self.store_recovery
    }

    /// The query API.
    #[must_use]
    pub fn api(&self) -> &Api {
        &self.api
    }

    /// The span store. Lookups see every acknowledged request (read after write).
    #[must_use]
    pub fn store(&self) -> &Arc<Engine> {
        &self.store
    }

    /// Stops accepting connections, lets open requests finish (up to 10 s), flushes the
    /// span store, then closes the write-ahead log.
    pub async fn shutdown(self) {
        self.api.close();
        let _ = self.shutdown.send(true);
        for task in self.tasks {
            let _ = task.await;
        }
        let store = Arc::clone(&self.store);
        let closed = tokio::task::spawn_blocking(move || store.close()).await;
        match closed {
            Ok(Ok(())) => {}
            Ok(Err(e)) => log::error(format_args!(
                "span store: last flush failed: {e} (the write-ahead log keeps the data)"
            )),
            Err(e) => log::error(format_args!("span store: {e}")),
        }
        self.wal.close();
    }
}

/// Opens the catalog and the write-ahead log (recovering it), binds the listeners and
/// starts serving on the current Tokio runtime.
///
/// # Errors
///
/// [`StartError`] for bad settings, an unusable data folder, catalog or log, or a
/// listener that cannot bind.
pub async fn start(config: Config) -> Result<Running, StartError> {
    start_with_faults(config, None).await
}

/// [`start`] with failures injected into the write-ahead log, for tests.
///
/// # Errors
///
/// As for [`start`].
#[doc(hidden)]
#[allow(clippy::too_many_lines, reason = "start-up reads best in one place")]
pub async fn start_with_faults(
    config: Config,
    wal_faults: Option<Arc<WalFaults>>,
) -> Result<Running, StartError> {
    config.validate().map_err(StartError::Config)?;
    let prices = Arc::new(config.load_prices().map_err(StartError::Prices)?);
    let (tls, acceptor) = match tls_setup(&config).map_err(StartError::Tls)? {
        Some((files, acceptor)) => (Some(files), Some(acceptor)),
        None => (None, None),
    };
    qulight_wal::create_private_dir_all(&config.data_dir).map_err(|e| {
        StartError::DataDir(format!(
            "cannot create data folder {}: {e}",
            config.data_dir.display()
        ))
    })?;
    let catalog =
        Catalog::open(&config.data_dir.join(CATALOG_FILE)).map_err(StartError::Catalog)?;
    let anonymous = if config.anonymous_allowed() {
        Some(
            catalog
                .ensure_project(DEFAULT_PROJECT)
                .map_err(StartError::Catalog)?,
        )
    } else {
        None
    };

    let mut wal_config = WalConfig::new(config.data_dir.join(WAL_DIR));
    wal_config.segment_bytes = config.wal_segment_bytes;
    wal_config.max_record_bytes = u32::try_from(config.max_decoded_bytes)
        .ok()
        .and_then(|n| n.checked_add(u32::try_from(RECORD_HEADER_LEN).ok()?))
        .ok_or_else(|| StartError::Config("max_decoded_bytes is too large".to_owned()))?;
    wal_config.faults = wal_faults;
    let budget_total = inflight_budget(&config);
    let budget = Arc::new(Semaphore::new(budget_total));
    let mut store_config = store_config(&config, &catalog, &budget, budget_total)?;
    let (wal, recovery) = Wal::open(&wal_config).map_err(StartError::Wal)?;
    // The store never reads a record before its append was acknowledged.
    store_config.wal_limit = Some(wal.durable_end());
    let (store, store_recovery) = match open_store(store_config, &prices) {
        Ok(s) => s,
        Err(e) => {
            wal.close();
            return Err(StartError::Store(e));
        }
    };
    let store = Arc::new(store);

    let bind = |addr: Option<SocketAddr>| async move {
        match addr {
            Some(a) => TcpListener::bind(a)
                .await
                .map(Some)
                .map_err(|e| StartError::Bind(a, e)),
            None => Ok(None),
        }
    };
    let (http, grpc) = match (
        bind(config.http_listen).await,
        bind(config.grpc_listen).await,
    ) {
        (Ok(h), Ok(g)) => (h, g),
        (Err(e), _) | (_, Err(e)) => {
            let _ = store.close();
            wal.close();
            return Err(e);
        }
    };
    let local = |l: &Option<TcpListener>| l.as_ref().and_then(|l| l.local_addr().ok());
    let (http_addr, grpc_addr) = (local(&http), local(&grpc));

    let anonymous_allowed = anonymous.is_some();
    let mut api = Api::new(Arc::clone(&store));
    api.set_write_hooks(write_hooks(&wal, &config.data_dir));
    let pressure = Arc::new(Pressure::new(
        wal.clone(),
        Arc::clone(&store),
        config.wal_max_backlog,
        config.wal_segment_bytes,
        config.max_body_bytes.max(config.max_decoded_bytes),
    ));
    let state = Arc::new(State {
        config,
        catalog,
        wal: wal.clone(),
        store: Arc::clone(&store),
        budget: Arc::clone(&budget),
        budget_total,
        decode_slots: Arc::new(Semaphore::new(decode_slots())),
        pressure: Arc::clone(&pressure),
        anonymous,
        api,
    });
    let (shutdown, shutdown_rx) = watch::channel(false);
    let mut tasks: Vec<JoinHandle<()>> = [http, grpc]
        .into_iter()
        .flatten()
        .map(|listener| {
            tokio::spawn(accept_loop(
                listener,
                Arc::clone(&state),
                acceptor.clone(),
                shutdown_rx.clone(),
            ))
        })
        .collect();
    tasks.push(tokio::spawn(pressure::run(pressure, shutdown_rx)));
    Ok(Running {
        http_addr,
        grpc_addr,
        anonymous_allowed,
        recovery,
        prices,
        shutdown,
        tasks,
        wal,
        store,
        store_recovery,
        budget,
        budget_total,
        api: state.api.clone(),
        tls,
    })
}

/// The audit log of deletes, in the data folder: one JSON object per line.
pub const AUDIT_FILE: &str = "audit.log";

/// What the API runs around a delete: a new log segment first, so the deleted spans leave
/// the write-ahead log once the store has taken them in (the old segment is then removed),
/// and a line in [`AUDIT_FILE`] and the server log after.
fn write_hooks(wal: &Wal, data_dir: &std::path::Path) -> qulight_api::WriteHooks {
    let wal = wal.clone();
    let path = data_dir.join(AUDIT_FILE);
    qulight_api::WriteHooks {
        before: Some(Arc::new(move || {
            wal.rotate_blocking()
                .map_err(|e| format!("write-ahead log: {e}"))
        })),
        audit: Some(Arc::new(move |line| {
            log::info(format_args!("delete: {line}"));
            if let Err(e) = append_audit(&path, line) {
                log::error(format_args!(
                    "audit log {}: {e} (the line is in the server log above)",
                    path.display()
                ));
            }
        })),
    }
}

fn append_audit(path: &std::path::Path, line: &serde_json::Value) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut o = std::fs::OpenOptions::new();
    o.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    let mut f = o.open(path)?;
    let mut text = serde_json::to_vec(line).map_err(std::io::Error::other)?;
    text.push(b'\n');
    f.write_all(&text)?;
    f.sync_data()
}

/// Reads the certificate and key when TLS is on and builds the acceptor both listeners
/// share. Reloads are logged.
fn tls_setup(config: &Config) -> Result<Option<(Arc<CertFiles>, TlsAcceptor)>, String> {
    let (Some(cert), Some(key)) = (&config.tls_cert, &config.tls_key) else {
        return Ok(None);
    };
    let files = Arc::new(CertFiles::load(
        cert,
        key,
        qulight_tls::server::DEFAULT_CHECK_EVERY,
        Box::new(|result| match result {
            Ok(note) => log::info(format_args!("{note}")),
            Err(e) => log::warn(format_args!("{e}")),
        }),
    )?);
    let min = match config.tls_min_version {
        crate::config::TlsMinVersion::Tls12 => MinVersion::Tls12,
        crate::config::TlsMinVersion::Tls13 => MinVersion::Tls13,
    };
    let server = qulight_tls::server::server_config(Arc::clone(&files), min)?;
    Ok(Some((files, TlsAcceptor::from(server))))
}

/// Bytes of request bodies that may be held in memory at once, as semaphore permits.
fn inflight_budget(config: &Config) -> usize {
    usize::try_from(config.max_inflight_bytes)
        .unwrap_or(usize::MAX)
        .min(Semaphore::MAX_PERMITS)
}

/// Opens the span store over the data folder's log; it catches up with the log itself.
/// The store's settings: folders, record size, and retention, sealing and tiering.
fn store_config(
    config: &Config,
    catalog: &Catalog,
    budget: &Arc<Semaphore>,
    budget_total: usize,
) -> Result<StoreConfig, StartError> {
    let mut c = StoreConfig::new(
        config.data_dir.join(STORE_DIR),
        config.data_dir.join(WAL_DIR),
    );
    // Records written under an earlier, larger `max_decoded_bytes` must still be read.
    c.max_record_bytes = qulight_wal::MAX_FRAME_BYTES;
    // The server takes writes into its log at once; the store's day folders (thousands of
    // files with many days not sealed yet) open on its own thread meanwhile.
    c.open_days_in_background = true;
    c.warn = Some(Arc::new(|m: &str| log::warn(format_args!("{m}"))));
    c.info = Some(Arc::new(|m: &str| log::info(format_args!("{m}"))));
    crate::tiering::configure(&mut c, config, catalog, budget, budget_total)
        .map_err(StartError::Config)?;
    Ok(c)
}

fn open_store(
    store_config: StoreConfig,
    prices: &PriceTable,
) -> qulight_store::Result<(Engine, StoreRecovery)> {
    Engine::open_with(store_config, Normaliser::new().with_prices(prices.clone()))
}

async fn accept_loop(
    listener: TcpListener,
    state: Arc<State>,
    tls: Option<TlsAcceptor>,
    mut shutdown: watch::Receiver<bool>,
) {
    let max_connections = state.config.max_connections;
    let connections = Arc::new(Semaphore::new(max_connections));
    let mut builder = auto::Builder::new(TokioExecutor::new());
    builder
        .http1()
        .timer(TokioTimer::new())
        .header_read_timeout(HEADER_READ_TIMEOUT)
        .max_buf_size(MAX_H1_BUFFER);
    builder
        .http2()
        .timer(TokioTimer::new())
        .max_concurrent_streams(MAX_H2_STREAMS)
        .max_header_list_size(MAX_HEADER_LIST);
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let stream = match accepted {
                    Ok((stream, _peer)) => stream,
                    Err(e) => {
                        // Usually out of file descriptors; back off instead of spinning.
                        log::warn(format_args!("accept failed: {e}"));
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                let Ok(permit) = Arc::clone(&connections).try_acquire_owned() else {
                    drop(stream);
                    continue;
                };
                let _ = stream.set_nodelay(true);
                let state = Arc::clone(&state);
                let builder = builder.clone();
                let shutdown = shutdown.clone();
                let tls = tls.clone();
                tokio::spawn(async move {
                    match tls {
                        None => serve_connection(&builder, stream, state, shutdown).await,
                        Some(acceptor) => {
                            // The handshake runs here, not in the accept loop, so a slow
                            // client delays nobody else; it holds its connection slot for
                            // at most TLS_HANDSHAKE_TIMEOUT.
                            let handshake = acceptor.accept(stream);
                            if let Ok(Ok(tls_stream)) =
                                tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, handshake).await
                            {
                                serve_connection(&builder, tls_stream, state, shutdown).await;
                            }
                        }
                    }
                    drop(permit);
                });
            }
            _ = shutdown.changed() => break,
        }
    }
    drop(listener);
    // Every connection holds a permit until it has closed: wait to get them all back.
    let all = u32::try_from(max_connections).unwrap_or(u32::MAX);
    let _ = tokio::time::timeout(SHUTDOWN_GRACE, connections.acquire_many(all)).await;
}

/// Serves HTTP/1.1 and HTTP/2 on one accepted connection (plain or TLS) until it closes.
/// Shuts it down gracefully on server shutdown or after `IDLE_TIMEOUT` without a request,
/// then keeps driving it until it has closed.
async fn serve_connection<I>(
    builder: &auto::Builder<TokioExecutor>,
    io: I,
    state: Arc<State>,
    mut shutdown: watch::Receiver<bool>,
) where
    I: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let activity = Arc::new(Activity::default());
    let service = {
        let activity = Arc::clone(&activity);
        service_fn(move |req| {
            let state = Arc::clone(&state);
            let activity = Arc::clone(&activity);
            async move {
                let _busy = activity.begin();
                handle(state, req).await
            }
        })
    };
    let conn = builder.serve_connection(TokioIo::new(io), service);
    let mut conn = std::pin::pin!(conn);
    tokio::select! {
        _ = conn.as_mut() => {}
        _ = shutdown.changed() => {
            conn.as_mut().graceful_shutdown();
            let _ = conn.await;
        }
        () = activity.idle_for(IDLE_TIMEOUT) => {
            conn.as_mut().graceful_shutdown();
            let _ = conn.await;
        }
    }
}

async fn handle(
    state: Arc<State>,
    req: Request<Incoming>,
) -> Result<Response<RespBody>, Infallible> {
    let is_grpc = header_str(req.headers(), CONTENT_TYPE.as_str())
        .is_some_and(|ct| ct.starts_with("application/grpc"));
    if is_grpc {
        return Ok(grpc::handle(&state, req).await);
    }
    if qulight_api::owns(req.uri().path()) {
        return Ok(api(&state, &req).await);
    }
    #[cfg(feature = "ui")]
    if state.config.ui
        && let Some(r) = ui(&req)
    {
        return Ok(r);
    }
    let signal = match req.uri().path() {
        "/v1/traces" => Some(Signal::Traces),
        "/v1/logs" => Some(Signal::Logs),
        "/v1/metrics" => Some(Signal::Metrics),
        _ => None,
    };
    Ok(match (signal, req.method()) {
        (Some(signal), &Method::POST) => export(&state, signal, req).await,
        (Some(_), _) => {
            let mut r = plain(StatusCode::METHOD_NOT_ALLOWED, "use POST\n");
            r.headers_mut()
                .insert(ALLOW, HeaderValue::from_static("POST"));
            r
        }
        (None, &Method::GET | &Method::HEAD) if req.uri().path() == "/health" => {
            if req.uri().query() == Some("ready") {
                if state.store.ready() && !state.pressure.report().state.stopped() {
                    plain(
                        StatusCode::OK,
                        concat!("ready ", env!("CARGO_PKG_VERSION"), "\n"),
                    )
                } else {
                    plain(StatusCode::SERVICE_UNAVAILABLE, "starting or unavailable\n")
                }
            } else {
                health(&state)
            }
        }
        (None, &Method::GET) if req.uri().path() == crate::storage_api::PATH => {
            crate::storage_api::handle(&state, &req)
        }
        _ => plain(StatusCode::NOT_FOUND, "not found\n"),
    })
}

pub(crate) fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// `GET /health`: 200 while the server takes data (also while it pushes back), 503 while
/// the write-ahead log is stopped. The body names the log's state and size, one
/// `key: value` per line after the first.
fn health(state: &State) -> Response<RespBody> {
    let r = state.pressure.report();
    let status = if r.state.stopped() {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::OK
    };
    let first = if r.state.stopped() { "stopped" } else { "ok" };
    let opt = |v: Option<u64>| v.map_or_else(|| "none".to_owned(), |n| n.to_string());
    let text = format!(
        "{first}\nwal_state: {}\nwal_backlog_bytes: {}\nwal_backlog_limit_bytes: {}\nwal_free_bytes: {}\n",
        r.state.as_str(),
        r.backlog_bytes,
        opt(r.limit_bytes),
        opt(r.free_bytes),
    );
    let mut resp = Response::new(RespBody::data(Bytes::from(text)));
    *resp.status_mut() = status;
    let h = resp.headers_mut();
    h.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    h.insert(
        http::header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    resp
}

/// Refuses a request before its body is read while the write-ahead log is over its size
/// limit (429, gRPC `RESOURCE_EXHAUSTED` with retry info) or stopped (503, gRPC
/// `UNAVAILABLE`).
pub(crate) fn admit(state: &State) -> Result<(), Failure> {
    match state.pressure.state() {
        WalState::Ok => Ok(()),
        WalState::Backpressure => Err(log_full()),
        WalState::StoppedDiskFull => Err(Failure::stopped(
            "storage unavailable: the disk is full; the server takes data again once there is room",
        )),
        WalState::StoppedError => Err(Failure::stopped(
            "storage unavailable: a write failed; the server retries by itself",
        )),
    }
}

/// 429 (gRPC `RESOURCE_EXHAUSTED` with retry info): the log is over its size limit.
fn log_full() -> Failure {
    Failure {
        retry_after: Some(pressure::RETRY_BACKPRESSURE_SECS),
        ..Failure::new(
            StatusCode::TOO_MANY_REQUESTS,
            code::RESOURCE_EXHAUSTED,
            "server is busy: the write-ahead log is over its size limit while the store catches up, retry later",
        )
    }
}

fn plain(status: StatusCode, text: &'static str) -> Response<RespBody> {
    let mut r = Response::new(RespBody::data(Bytes::from_static(text.as_bytes())));
    *r.status_mut() = status;
    r.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    r
}

/// A failed request, with its status in both protocols.
#[derive(Debug)]
pub(crate) struct Failure {
    pub(crate) http: StatusCode,
    pub(crate) grpc: i32,
    pub(crate) message: String,
    /// Seconds the client should wait before sending again: `Retry-After` in HTTP, a
    /// `RetryInfo` detail in gRPC.
    pub(crate) retry_after: Option<u32>,
}

/// gRPC status codes used here.
pub(crate) mod code {
    pub(crate) const INVALID_ARGUMENT: i32 = 3;
    pub(crate) const DEADLINE_EXCEEDED: i32 = 4;
    pub(crate) const RESOURCE_EXHAUSTED: i32 = 8;
    pub(crate) const UNIMPLEMENTED: i32 = 12;
    pub(crate) const INTERNAL: i32 = 13;
    pub(crate) const UNAVAILABLE: i32 = 14;
    pub(crate) const UNAUTHENTICATED: i32 = 16;
}

impl Failure {
    pub(crate) fn new(http: StatusCode, grpc: i32, message: impl Into<String>) -> Self {
        Self {
            http,
            grpc,
            message: message.into(),
            retry_after: None,
        }
    }

    pub(crate) fn invalid(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, code::INVALID_ARGUMENT, message)
    }

    fn unavailable(message: impl Into<String>) -> Self {
        Self {
            retry_after: Some(5),
            ..Self::new(StatusCode::SERVICE_UNAVAILABLE, code::UNAVAILABLE, message)
        }
    }

    fn stopped(message: impl Into<String>) -> Self {
        Self {
            retry_after: Some(pressure::RETRY_STOPPED_SECS),
            ..Self::new(StatusCode::SERVICE_UNAVAILABLE, code::UNAVAILABLE, message)
        }
    }

    fn unauthenticated(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, code::UNAUTHENTICATED, message)
    }
}

impl From<BodyError> for Failure {
    fn from(e: BodyError) -> Self {
        match e {
            BodyError::TooLarge(m) => {
                Self::new(StatusCode::PAYLOAD_TOO_LARGE, code::RESOURCE_EXHAUSTED, m)
            }
            BodyError::Busy => Self {
                retry_after: Some(1),
                ..Self::new(
                    StatusCode::TOO_MANY_REQUESTS,
                    code::UNAVAILABLE,
                    "server is busy: too many request bytes in flight, retry later",
                )
            },
            BodyError::Timeout => Self::new(
                StatusCode::REQUEST_TIMEOUT,
                code::DEADLINE_EXCEEDED,
                "request body took too long to arrive",
            ),
            BodyError::Io(m) => Self::new(
                StatusCode::BAD_REQUEST,
                code::INTERNAL,
                format!("reading request body failed: {m}"),
            ),
            BodyError::Corrupt(m) => Self::invalid(m),
        }
    }
}

/// The key sent with a request: `Authorization: Bearer <key>`, `x-api-key: <key>`, or
/// HTTP Basic with the key as user name or password (how Langfuse clients send theirs).
pub(crate) fn api_key(headers: &HeaderMap) -> Option<std::borrow::Cow<'_, str>> {
    use std::borrow::Cow;
    if let Some(value) = header_str(headers, AUTHORIZATION.as_str()) {
        let value = value.trim();
        return Some(match value.split_once(' ') {
            Some((scheme, token)) if scheme.eq_ignore_ascii_case("bearer") => {
                Cow::Borrowed(token.trim())
            }
            Some((scheme, token)) if scheme.eq_ignore_ascii_case("basic") => {
                Cow::Owned(basic_key(token.trim()).unwrap_or_default())
            }
            _ => Cow::Borrowed(value),
        });
    }
    header_str(headers, "x-api-key").map(|k| Cow::Borrowed(k.trim()))
}

/// The key in HTTP Basic credentials: the password when it looks like a key, else the
/// user name.
fn basic_key(token: &str) -> Option<String> {
    use base64_otlp::Engine as _;
    let raw = base64_otlp::engine::general_purpose::STANDARD
        .decode(token)
        .ok()?;
    let text = String::from_utf8(raw).ok()?;
    let (user, pass) = text.split_once(':').unwrap_or((&text, ""));
    Some(if pass.starts_with(qulight_catalog::KEY_PREFIX) {
        pass.to_owned()
    } else {
        user.to_owned()
    })
}

/// Headers a reverse proxy adds. A request carrying one came from somewhere else, even
/// when the proxy connects over loopback.
const PROXY_HEADERS: &[&str] = &[
    "forwarded",
    "x-forwarded-for",
    "x-forwarded-host",
    "x-real-ip",
];

/// Whether a request without a key may be trusted as coming from this machine, in `auto`
/// mode: the listener is on loopback (checked at start), the request names a loopback host
/// and no proxy forwarded it. The host check stops DNS rebinding (a web page whose own
/// name now points at 127.0.0.1 sends its own name as `Host`); the proxy check stops a
/// reverse proxy on the same machine from opening keyless access to the network.
fn local_request<B>(req: &Request<B>) -> bool {
    let headers = req.headers();
    if PROXY_HEADERS.iter().any(|h| headers.contains_key(*h)) {
        return false;
    }
    let host = match req.uri().host() {
        Some(h) => h,
        None => match header_str(headers, http::header::HOST.as_str()) {
            Some(h) => h,
            // HTTP/1.0 without Host: not a browser.
            None => return headers.get(http::header::HOST).is_none(),
        },
    };
    loopback_host(host)
}

/// `localhost`, `*.localhost` or a loopback IP, with or without a port.
fn loopback_host(host: &str) -> bool {
    let host = host.trim();
    let name = if let Some(rest) = host.strip_prefix('[') {
        // [::1] or [::1]:4318
        rest.split(']').next().unwrap_or("")
    } else if host.matches(':').count() == 1 {
        host.split(':').next().unwrap_or("")
    } else {
        host
    };
    let name = name.trim_end_matches('.').to_ascii_lowercase();
    name == "localhost"
        || name.ends_with(".localhost")
        || name
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Finds the project a request writes to.
pub(crate) fn authenticate<B>(state: &State, req: &Request<B>) -> Result<Project, Failure> {
    let headers = req.headers();
    match api_key(headers) {
        Some(key) => match state.catalog.authenticate(&key) {
            Ok(Some(project)) => Ok(project),
            Ok(None) => Err(Failure::unauthenticated("invalid or revoked API key")),
            Err(e) => {
                log::error(format_args!("catalog lookup failed: {e}"));
                Err(Failure::unavailable("catalog unavailable"))
            }
        },
        None => match &state.anonymous {
            Some(_) if state.config.auth == AuthMode::Auto && !local_request(req) => {
                Err(Failure::unauthenticated(
                    "missing API key: requests without a key are only taken from this machine (Host must be localhost or a loopback address, with no proxy headers); send 'Authorization: Bearer <key>' or 'x-api-key: <key>'",
                ))
            }
            Some(project) => Ok(project.clone()),
            None => Err(Failure::unauthenticated(
                "missing API key: send 'Authorization: Bearer <key>' or 'x-api-key: <key>'",
            )),
        },
    }
}

/// Finds the project a read request may read: a key with read scope, or no key where
/// requests without a key are allowed (same rules as for sending data).
pub(crate) fn authenticate_read<B>(state: &State, req: &Request<B>) -> Result<Caller, Reply> {
    let caller = |p: &Project, access| Caller {
        access,
        project: p.id,
        project_name: p.name.clone(),
    };
    match api_key(req.headers()) {
        Some(key) => match state.catalog.authenticate_key(&key) {
            Ok(Some((project, scope))) if scope.can_read() => Ok(caller(&project, scope.as_str())),
            Ok(Some(_)) => Err(Reply::error(
                403,
                "forbidden",
                "this key may only send data: create a read key with 'qulight key create <project> --scope read'",
            )),
            Ok(None) => Err(Reply::error(
                401,
                "unauthenticated",
                "invalid or revoked API key",
            )),
            Err(e) => {
                log::error(format_args!("catalog lookup failed: {e}"));
                Err(Reply::error(503, "unavailable", "catalog unavailable"))
            }
        },
        None => match &state.anonymous {
            Some(_) if state.config.auth == AuthMode::Auto && !local_request(req) => {
                Err(Reply::error(
                    401,
                    "unauthenticated",
                    "missing API key: reads without a key are only taken from this machine; send 'Authorization: Bearer <key>'",
                ))
            }
            Some(project) => Ok(caller(
                project,
                if state.config.auth == AuthMode::Auto {
                    "local"
                } else {
                    "anonymous"
                },
            )),
            None => Err(Reply::error(
                401,
                "unauthenticated",
                "missing API key: send 'Authorization: Bearer <key>' or 'x-api-key: <key>'",
            )),
        },
    }
}

/// Whether a keyless request that deletes data comes from a page of this server or from
/// no page at all. Browsers send `Origin` with every DELETE and POST; a page of another
/// site could send a simple POST to the loopback address without asking first, so its
/// `Origin` must name a loopback host too.
fn same_machine_origin<B>(req: &Request<B>) -> bool {
    let headers = req.headers();
    if header_str(headers, "sec-fetch-site").is_some_and(|s| s == "cross-site") {
        return false;
    }
    match header_str(headers, http::header::ORIGIN.as_str()) {
        None => true,
        Some(o) => o
            .split_once("://")
            .is_some_and(|(_, host)| loopback_host(host.trim_end_matches('/'))),
    }
}

/// Finds the project a delete may change and names the caller for the audit log: a key
/// with scope admin, or, where the server takes keyless requests from this machine only
/// (`auth = "auto"` on loopback), a request from this machine. Its owner can delete the
/// data folder anyway, and other sites cannot: a browser asks before a cross-site DELETE
/// (and the server never says yes), and a cross-site POST carries its `Origin`. With
/// `auth = "none"` keyless requests may come from the network, so deletes need a key.
pub(crate) fn authenticate_delete<B>(
    state: &State,
    req: &Request<B>,
) -> Result<(Caller, String), Reply> {
    const ADMIN: &str = "create one with 'qulight key create <project> --scope admin'";
    let caller = |p: &Project| Caller {
        access: "admin",
        project: p.id,
        project_name: p.name.clone(),
    };
    match api_key(req.headers()) {
        Some(key) => match state.catalog.authenticate_key(&key) {
            Ok(Some((project, scope))) if scope.can_delete() => Ok((
                caller(&project),
                format!("key {}", qulight_catalog::key_display(&key)),
            )),
            Ok(Some(_)) => Err(Reply::error(
                403,
                "forbidden",
                &format!(
                    "this key may not delete data: deletes need a key with scope admin; {ADMIN}"
                ),
            )),
            Ok(None) => Err(Reply::error(
                401,
                "unauthenticated",
                "invalid or revoked API key",
            )),
            Err(e) => {
                log::error(format_args!("catalog lookup failed: {e}"));
                Err(Reply::error(503, "unavailable", "catalog unavailable"))
            }
        },
        None => match &state.anonymous {
            Some(project)
                if state.config.auth == AuthMode::Auto
                    && local_request(req)
                    && same_machine_origin(req) =>
            {
                Ok((caller(project), "this machine, without a key".to_owned()))
            }
            Some(_) if state.config.auth == AuthMode::Auto => Err(Reply::error(
                403,
                "forbidden",
                "deletes without a key are only taken from this machine (and not from pages of other sites); send a key with scope admin",
            )),
            Some(_) => Err(Reply::error(
                403,
                "forbidden",
                &format!(
                    "this server takes requests without a key from the network (auth = \"none\"), so deletes need a key with scope admin; {ADMIN}"
                ),
            )),
            None => Err(Reply::error(
                401,
                "unauthenticated",
                &format!("missing API key: deletes need a key with scope admin; {ADMIN}"),
            )),
        },
    }
}

/// The query and export API: GET /api/..., and DELETE and POST for the routes that delete.
async fn api(state: &State, req: &Request<Incoming>) -> Response<RespBody> {
    let path = req.uri().path();
    let reply = if req.method() == Method::GET {
        match qulight_api::needs_key(path) {
            Some(true) => match authenticate_read(state, req) {
                Ok(caller) => {
                    state
                        .api
                        .handle(Some(&caller), path, req.uri().query().unwrap_or(""))
                        .await
                }
                Err(r) => r,
            },
            _ => {
                state
                    .api
                    .handle(None, path, req.uri().query().unwrap_or(""))
                    .await
            }
        }
    } else if qulight_api::routes::find_method(req.method().as_str(), path).is_some() {
        match authenticate_delete(state, req) {
            Ok((caller, who)) => {
                state
                    .api
                    .handle_write(
                        &caller,
                        &who,
                        req.method().as_str(),
                        path,
                        req.uri().query().unwrap_or(""),
                    )
                    .await
            }
            Err(r) => r,
        }
    } else {
        let allow = qulight_api::routes::path_known(path)
            .map_or_else(|| "GET".to_owned(), |m| m.join(", "));
        let mut r = Reply::error(405, "method_not_allowed", &format!("use {allow}"));
        r.headers.push(("allow", allow));
        r
    };
    reply_response(
        reply,
        accepts_gzip(header_str(req.headers(), "accept-encoding")),
    )
}

/// Whether an `Accept-Encoding` value takes gzip (and does not refuse it with `q=0`).
fn accepts_gzip(accept_encoding: Option<&str>) -> bool {
    accept_encoding.is_some_and(|v| {
        v.split(',').any(|e| {
            let mut it = e.split(';');
            let name = it.next().unwrap_or("").trim();
            let refused = it.any(|p| {
                p.trim()
                    .strip_prefix("q=")
                    .and_then(|q| q.trim().parse::<f32>().ok())
                    .is_some_and(|q| q <= 0.0)
            });
            (name.eq_ignore_ascii_case("gzip") || name == "*") && !refused
        })
    })
}

/// Whole API answers at least this big are gzipped for clients that take it (lists and
/// views are JSON that shrinks several times); streamed exports are left as they are.
const GZIP_FROM: usize = 1400;

fn gzip_fast(data: &[u8]) -> Option<Vec<u8>> {
    use std::io::Write as _;
    let mut enc = flate2::write::GzEncoder::new(
        Vec::with_capacity(data.len() / 4),
        flate2::Compression::fast(),
    );
    enc.write_all(data).ok()?;
    enc.finish().ok()
}

/// The built-in web UI: `/` and its hashed assets. Static files only; the page reads data
/// through the API with the same keys and rules as any other client.
#[cfg(feature = "ui")]
fn ui<B>(req: &Request<B>) -> Option<Response<RespBody>> {
    let asset = qulight_ui::find(req.uri().path())?;
    if req.method() != Method::GET && req.method() != Method::HEAD {
        let mut r = plain(
            StatusCode::METHOD_NOT_ALLOWED,
            "use GET
",
        );
        r.headers_mut()
            .insert(ALLOW, HeaderValue::from_static("GET, HEAD"));
        return Some(r);
    }
    let headers = req.headers();
    let not_modified = asset.not_modified(header_str(headers, "if-none-match"));
    let gzip = accepts_gzip(header_str(headers, "accept-encoding"));
    let body = if not_modified || req.method() == Method::HEAD {
        RespBody::data(Bytes::new())
    } else if gzip {
        RespBody::data(Bytes::from_static(asset.gz))
    } else {
        RespBody::data(asset.plain())
    };
    let mut r = Response::new(body);
    if not_modified {
        *r.status_mut() = StatusCode::NOT_MODIFIED;
    }
    let h = r.headers_mut();
    for (k, v) in asset.headers() {
        h.insert(k, HeaderValue::from_static(v));
    }
    if gzip && !not_modified {
        h.insert(CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    }
    Some(r)
}

pub(crate) fn reply_response(reply: Reply, gzip: bool) -> Response<RespBody> {
    let mut gzipped = false;
    let body = match reply.body {
        qulight_api::Body::Full(b) if gzip && b.len() >= GZIP_FROM => match gzip_fast(&b) {
            Some(z) => {
                gzipped = true;
                RespBody::data(z)
            }
            None => RespBody::data(b),
        },
        qulight_api::Body::Full(b) => RespBody::data(b),
        qulight_api::Body::Stream(rx) => RespBody::stream(rx),
    };
    let mut r = Response::new(body);
    *r.status_mut() =
        StatusCode::from_u16(reply.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let headers = r.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(reply.content_type));
    headers.insert(
        http::header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    headers.insert(
        http::header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    for (k, v) in reply.headers {
        if let Ok(v) = HeaderValue::from_str(&v) {
            headers.insert(k, v);
        }
    }
    if reply.status == 401 {
        headers.insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    }
    headers.insert(
        http::header::VARY,
        HeaderValue::from_static("accept-encoding"),
    );
    if gzipped {
        headers.insert(CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    }
    r
}

/// Reads a body as sent (still compressed) under the size limit and the in-flight budget.
/// A compressed body is kept in the frames it arrived in (see [`Chunks`]).
pub(crate) async fn read_body(
    state: &State,
    body: Incoming,
    sent_limit: u64,
    reservation: &mut Reservation,
    compressed: bool,
    grpc: bool,
) -> Result<Chunks, Failure> {
    let read = body::read_limited(body, sent_limit, reservation, compressed, grpc);
    match tokio::time::timeout(state.config.request_timeout, read).await {
        Ok(result) => Ok(result?),
        Err(_) => Err(BodyError::Timeout.into()),
    }
}

fn now_unix_nanos() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

/// How many requests are decompressed and checked at the same time, off the I/O thread.
fn decode_slots() -> usize {
    std::thread::available_parallelism()
        .map_or(1, std::num::NonZeroUsize::get)
        .min(MAX_DECODE_THREADS)
}

/// Works out the memory that decoding `body` into structs will take (see [`cost`]) and
/// refuses the request when that is over the budget, so a small body of many empty items
/// cannot take far more memory than the budget allows. Reserves nothing.
fn decoding_cost(
    signal: Signal,
    encoding: Encoding,
    body: &[u8],
    reservation: &Reservation,
    budget: usize,
) -> Result<(usize, usize), Failure> {
    let cost = cost::cost(signal, encoding, body)
        .map_err(|e| Failure::invalid(format!("request is not valid OTLP protobuf: {e}")))?;
    let need = usize::try_from(cost.decode).unwrap_or(usize::MAX);
    if need.saturating_add(reservation.held()) > budget {
        return Err(BodyError::TooLarge(format!(
            "request would take about {need} bytes of memory to decode, over the max_inflight_bytes limit of {budget}; send fewer items per request"
        ))
        .into());
    }
    let scratch = usize::try_from(cost.scratch).unwrap_or(usize::MAX);
    Ok((need, scratch))
}

/// A request body ready for the log.
struct Prepared {
    checked: Checked,
    encoding: Encoding,
    body: Bytes,
}

/// The CPU part of a request: decompress, check and count. Runs on a blocking thread.
///
/// Most requests are checked in place ([`fast`]): nothing is decoded and the body goes to
/// the log as received. The rest (invalid bodies, rejected items, JSON metrics) are
/// decoded into structs, checked, and re-encoded when items were rejected.
///
/// Every byte held is counted in `reservation`: the body as sent, the decompressed body,
/// the JSON parser's scratch buffer during the in-place check, the decoded request
/// (estimated by [`cost`] before decoding, then replaced by its real size; released again
/// once checked) and the re-encoded remainder when items were rejected. On return the
/// reservation holds the bytes of the returned body (plus the gRPC frame prefix, for
/// gRPC).
fn prepare(
    reservation: &mut Reservation,
    signal: Signal,
    encoding: Encoding,
    compression: Compression,
    raw: Chunks,
    max_decoded: u64,
    budget: u64,
) -> Result<Prepared, Failure> {
    // Each compressed frame is released as soon as it has been read, so the compressed
    // and the decompressed body are never both held whole.
    let body = body::decompress(raw, compression, max_decoded, reservation)?;
    let body_len = body.len();
    let before = reservation.held();
    let budget = usize::try_from(budget).unwrap_or(usize::MAX);
    // Gate on the decoding cost worked out before decoding (see [`cost`]), so a small body
    // of many empty items is refused instead of decoded into far more memory.
    let (estimate, scratch) = decoding_cost(signal, encoding, &body, reservation, budget)?;
    if fast::handles(signal, encoding) {
        reservation.grow(scratch)?;
        let accepted = fast::accepted(signal, encoding, &body);
        reservation.release(scratch);
        if let Some(accepted) = accepted {
            return Ok(Prepared {
                checked: Checked {
                    accepted,
                    ..Checked::default()
                },
                encoding,
                body,
            });
        }
    }
    reservation.grow(estimate)?;
    let mut pending = Some(estimate);
    let result = otlp::check(signal, encoding, &body, |n| {
        // The first call carries the real decoded size: it replaces the estimate, so the
        // request is never charged twice for the same decoded structs.
        let swap = pending.take().unwrap_or(0);
        let held = reservation.held() - swap;
        if held.saturating_add(n) > budget {
            return Err(BodyError::TooLarge(format!(
                "the decoded request needs more than the {budget} byte in-flight budget"
            )));
        }
        if n >= swap {
            reservation.grow(n - swap)
        } else {
            reservation.release(swap - n);
            Ok(())
        }
    });
    // The decoded request is gone; keep only what the re-encoded remainder holds.
    let mut checked = match result {
        Ok(c) => c,
        Err(otlp::CheckError::Invalid(m)) => return Err(Failure::invalid(m)),
        Err(otlp::CheckError::Reserve(e)) => return Err(e.into()),
    };
    let kept = checked.filtered.as_ref().map_or(0, Vec::len);
    reservation.release((reservation.held() - before).saturating_sub(kept));
    match checked.filtered.take() {
        Some(filtered) => {
            drop(body);
            reservation.release(body_len);
            Ok(Prepared {
                checked,
                encoding: Encoding::Protobuf,
                body: Bytes::from(filtered),
            })
        }
        None => Ok(Prepared {
            checked,
            encoding,
            body,
        }),
    }
}

/// Decompresses and checks a request off the I/O thread (at most [`decode_slots`] at a
/// time) and, when anything was accepted, appends it to the write-ahead log. Returns once
/// the record is on stable storage; concurrent requests share one sync (group commit).
pub(crate) async fn ingest(
    state: &State,
    signal: Signal,
    encoding: Encoding,
    compression: Compression,
    project: &Project,
    raw: Chunks,
    reservation: Reservation,
) -> Result<Checked, Failure> {
    let slot = Arc::clone(&state.decode_slots)
        .acquire_owned()
        .await
        .map_err(|_| Failure::unavailable("server is shutting down"))?;
    let (max_decoded, budget) = (
        state.config.max_decoded_bytes,
        state.config.max_inflight_bytes,
    );
    let job = tokio::task::spawn_blocking(move || {
        let mut reservation = reservation;
        let prepared = prepare(
            &mut reservation,
            signal,
            encoding,
            compression,
            raw,
            max_decoded,
            budget,
        );
        drop(slot);
        (reservation, prepared)
    });
    let (reservation, prepared) = job.await.map_err(|e| {
        log::error(format_args!("request check failed: {e}"));
        Failure::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            code::INTERNAL,
            "request check failed",
        )
    })?;
    let Prepared {
        checked,
        encoding,
        body,
    } = prepared?;
    if checked.accepted == 0 {
        return Ok(checked);
    }
    let header = RecordHeader {
        signal,
        encoding,
        project_id: project.id,
        received_unix_nanos: now_unix_nanos(),
    };
    let header = Bytes::copy_from_slice(&header.encode());
    // A large request (protobuf or JSON) goes to the log as several records, so the store never
    // has to hold one huge record (see [`split`]). They are acknowledged together.
    let pieces = match encoding {
        Encoding::Protobuf => split::split(&body, split::SPLIT_BYTES),
        Encoding::Json => split::split_json(&body, signal, split::SPLIT_BYTES),
    };
    let records = match pieces {
        Some(pieces) => pieces
            .into_iter()
            .map(|piece| {
                let mut parts = Vec::with_capacity(piece.len() + 1);
                parts.push(header.clone());
                parts.extend(piece);
                parts
            })
            .collect(),
        None => vec![vec![header, body]],
    };
    let len: usize = records.iter().flatten().map(Bytes::len).sum();
    let Some(room) = state.pressure.room(len as u64) else {
        return Err(log_full());
    };
    let res = state.wal.append_all(records).await;
    drop(room);
    match res {
        Ok(_) => {
            // The log has the bytes; the in-flight budget can have them back.
            drop(reservation);
            state.store.notify();
            Ok(checked)
        }
        Err(WalError::TooLarge { len, max }) => Err(Failure::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            code::RESOURCE_EXHAUSTED,
            format!("request of {len} bytes is over the {max} byte limit"),
        )),
        Err(WalError::DiskFull(_)) => {
            // Logged once, as a change of state.
            state.pressure.state();
            Err(Failure::stopped(
                "storage unavailable: the disk is full; the server takes data again once there is room",
            ))
        }
        Err(WalError::Failed(_)) => {
            state.pressure.state();
            Err(Failure::stopped(
                "storage unavailable: a write failed; the server retries by itself",
            ))
        }
        Err(e) => {
            log::error(format_args!("write-ahead log append failed: {e}"));
            Err(Failure::unavailable("storage unavailable"))
        }
    }
}

/// The media type of a request, lowercased, without parameters.
fn media_type(headers: &HeaderMap) -> Option<String> {
    let ct = header_str(headers, CONTENT_TYPE.as_str())?;
    Some(
        ct.split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase(),
    )
}

/// OTLP/HTTP export: POST /v1/{traces,logs,metrics}.
async fn export(state: &State, signal: Signal, req: Request<Incoming>) -> Response<RespBody> {
    let encoding = match media_type(req.headers()).as_deref() {
        Some("application/x-protobuf" | "application/protobuf") => Encoding::Protobuf,
        Some("application/json") => Encoding::Json,
        _ => {
            return plain(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "unsupported content type: use application/x-protobuf or application/json\n",
            );
        }
    };
    match export_inner(state, signal, encoding, req).await {
        Ok(checked) => {
            let mut r = Response::new(RespBody::data(otlp::response(signal, encoding, &checked)));
            r.headers_mut().insert(CONTENT_TYPE, content_type(encoding));
            r
        }
        Err(f) => http_failure(encoding, &f),
    }
}

async fn export_inner(
    state: &State,
    signal: Signal,
    encoding: Encoding,
    req: Request<Incoming>,
) -> Result<Checked, Failure> {
    let project = authenticate(state, &req)?;
    admit(state)?;
    let Some(compression) =
        Compression::parse(header_str(req.headers(), CONTENT_ENCODING.as_str()))
    else {
        return Err(Failure::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            code::UNIMPLEMENTED,
            "unsupported content encoding: use gzip, zstd or none",
        ));
    };
    let max_body = state.config.max_body_bytes;
    let declared =
        header_str(req.headers(), CONTENT_LENGTH.as_str()).and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|n| n > max_body) {
        return Err(
            BodyError::TooLarge(format!("request body is over the {max_body} byte limit")).into(),
        );
    }
    let mut reservation = Reservation::new(Arc::clone(&state.budget), state.budget_total);
    let compressed = compression != Compression::None;
    let raw = read_body(
        state,
        req.into_body(),
        max_body,
        &mut reservation,
        compressed,
        false,
    )
    .await?;
    ingest(
        state,
        signal,
        encoding,
        compression,
        &project,
        raw,
        reservation,
    )
    .await
}

fn content_type(encoding: Encoding) -> HeaderValue {
    match encoding {
        Encoding::Protobuf => HeaderValue::from_static("application/x-protobuf"),
        Encoding::Json => HeaderValue::from_static("application/json"),
    }
}

fn http_failure(encoding: Encoding, f: &Failure) -> Response<RespBody> {
    let mut r = Response::new(RespBody::data(otlp::status_body(
        encoding, f.grpc, &f.message,
    )));
    *r.status_mut() = f.http;
    let headers = r.headers_mut();
    headers.insert(CONTENT_TYPE, content_type(encoding));
    if let Some(secs) = f.retry_after {
        headers.insert(RETRY_AFTER, HeaderValue::from(secs));
    }
    if f.http == StatusCode::UNAUTHORIZED {
        headers.insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    }
    r
}
