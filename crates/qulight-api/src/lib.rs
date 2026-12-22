//! The Qulight Observability query and export API.
//!
//! A read API served next to OTLP ingest by `qulight serve`: list and filter traces and
//! sessions, read a trace or a session with its message history rebuilt from the stored
//! message hashes, total usage and cost, and export spans as JSON Lines, OTLP/JSON or
//! Parquet, streamed for any range. Also a Langfuse-compatible read subset and an
//! `OpenAPI` document built from the route table.
//!
//! This crate does no HTTP or authentication itself: the server calls [`Api::handle`]
//! with the caller's project, and turns the [`Reply`] into a response.

pub mod cancel;
pub mod delete;
pub mod export;
pub mod langfuse;
mod log;
pub mod openapi;
pub mod params;
#[cfg(feature = "parquet")]
pub mod parquet;
pub mod query;
pub mod routes;
pub mod tail;
pub mod view;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use qulight_store::Engine;
use qulight_store::engine::{PreparedRead, SharedSink, SharedSpan};
use serde_json::{Value as Json, json};
use tokio::sync::{Semaphore, mpsc};

use crate::export::{Exporter, Format};
use crate::params::{BadParam, Cursor, Query};
use crate::query::{DEFAULT_LIMIT, Filter, GroupBy, MAX_LIMIT, QueryError};
use crate::routes::RouteId;
use crate::view::{Gathered, MAX_VIEW_BYTES};

pub use delete::WriteHooks;
pub use routes::{ROUTES, Route};

/// Source revision, or "unknown" for a build without Git metadata.
pub const REVISION: &str = env!("QULIGHT_REVISION");

/// Queries that read the store at the same time; more wait. Bounds query memory.
pub const QUERY_SLOTS: usize = 4;
/// Exports that run at the same time; more wait. An export holds a row group, the content
/// of its rows and small caches (under 32 MiB peak RSS measured for a whole
/// server), so one at a time keeps the server inside its memory target.
pub const EXPORT_SLOTS: usize = 1;
/// Lists and usage queries that read two days or more from their rows (days not sealed
/// yet) at the same time. Such a query holds a day's working set at a time and runs for
/// seconds to minutes on a large store; one at a time keeps the server inside its memory
/// target. It also waits for a seal's digest phase, and the seal for it (the store's
/// heavy gate): the two together went over the 10M memory target.
pub const ROW_READ_SLOTS: usize = 1;
/// How long such a query waits for its turn before it is refused with `503` and
/// `Retry-After`.
pub const ROW_READ_WAIT: Duration = Duration::from_secs(5);
/// The `Retry-After` of a refused query, in seconds.
pub const RETRY_AFTER_SECS: u64 = 5;
/// Size of the chunks a streamed export is sent in.
pub const CHUNK_BYTES: usize = 64 << 10;
/// Chunks queued between the reader and the connection.
const CHUNKS_QUEUED: usize = 4;

/// Longest an export or a live tail waits for its client to take the next chunk. A
/// client that stops reading without closing the connection would otherwise hold the
/// export slot (shared by every project) or a tail slot for good.
pub const MAX_STALL: Duration = Duration::from_secs(60);

/// The row-read slot and the store's heavy gate, held while a query reads several days
/// from their rows.
type RowPass = (
    tokio::sync::OwnedSemaphorePermit,
    qulight_store::gate::HeavyPass,
);

/// Counts of queries that did not answer.
#[derive(Debug, Default)]
struct Counts {
    cancelled: AtomicU64,
    busy: AtomicU64,
}

/// A response body: whole, or streamed in chunks.
#[derive(Debug)]
pub enum Body {
    /// The whole body.
    Full(Bytes),
    /// Chunks as they are produced.
    Stream(Stream),
}

/// A streamed body. An export that fails part way ends with [`Cut`] after its last
/// chunk, so the server can abort the response instead of ending it cleanly: the status
/// was sent long before, and a body that just stops looks like a complete file.
#[derive(Debug)]
pub struct Stream {
    rx: mpsc::Receiver<Bytes>,
    /// Set by the producer once the body is whole; `None` when any end is a clean end
    /// (a live tail).
    whole: Option<Arc<AtomicBool>>,
}

/// A streamed body that stopped before its end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cut;

impl std::fmt::Display for Cut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the response stopped before its end")
    }
}

impl std::error::Error for Cut {}

impl Stream {
    /// A stream that ends cleanly whenever the sender is dropped.
    #[must_use]
    pub fn new(rx: mpsc::Receiver<Bytes>) -> Self {
        Self { rx, whole: None }
    }

    /// A stream that ends with [`Cut`] unless `whole` was set before the sender was
    /// dropped.
    fn checked(rx: mpsc::Receiver<Bytes>, whole: Arc<AtomicBool>) -> Self {
        Self {
            rx,
            whole: Some(whole),
        }
    }

    /// The next chunk; `Err(Cut)` once, at the end of a body that stopped early.
    pub fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<Bytes, Cut>>> {
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(b)) => Poll::Ready(Some(Ok(b))),
            Poll::Ready(None) => Poll::Ready(match self.whole.take() {
                // The sender stores before it is dropped; the channel's close orders it.
                Some(w) if !w.load(Ordering::Acquire) => Some(Err(Cut)),
                _ => None,
            }),
            Poll::Pending => Poll::Pending,
        }
    }

    /// The next chunk; see [`Stream::poll_next`].
    pub async fn next(&mut self) -> Option<Result<Bytes, Cut>> {
        std::future::poll_fn(|cx| self.poll_next(cx)).await
    }
}

/// The answer to a request.
#[derive(Debug)]
pub struct Reply {
    /// HTTP status code.
    pub status: u16,
    /// Media type.
    pub content_type: &'static str,
    /// More headers.
    pub headers: Vec<(&'static str, String)>,
    /// Body.
    pub body: Body,
}

impl Reply {
    fn json(status: u16, v: &Json) -> Self {
        Self {
            status,
            content_type: "application/json",
            headers: Vec::new(),
            body: Body::Full(Bytes::from(serde_json::to_vec(v).unwrap_or_default())),
        }
    }

    fn json_bytes(body: Vec<u8>) -> Self {
        Self {
            status: 200,
            content_type: "application/json",
            headers: Vec::new(),
            body: Body::Full(Bytes::from(body)),
        }
    }

    /// An error answer: `{"error": {"code", "message"}}` (Langfuse routes answer
    /// `{"message"}` as Langfuse does).
    #[must_use]
    pub fn error(status: u16, code: &str, message: &str) -> Self {
        Self::json(
            status,
            &json!({"error": {"code": code, "message": message}}),
        )
    }

    fn busy(reason: &str) -> Self {
        let mut reply = Self::error(503, "busy", reason);
        reply
            .headers
            .push(("retry-after", RETRY_AFTER_SECS.to_string()));
        reply
    }

    fn text(content_type: &'static str, s: String) -> Self {
        Self {
            status: 200,
            content_type,
            headers: Vec::new(),
            body: Body::Full(Bytes::from(s)),
        }
    }
}

/// Who is asking: the project the key (or the keyless local mode) gives access to.
#[derive(Debug, Clone)]
pub struct Caller {
    /// Project id.
    pub project: i64,
    /// Project name.
    pub project_name: String,
    /// Effective project key scope or anonymous access mode.
    pub access: &'static str,
}

/// The API over a store.
#[derive(Debug, Clone)]
pub struct Api {
    update: Arc<std::sync::RwLock<Json>>,
    store: Arc<Engine>,
    slots: Arc<Semaphore>,
    // At most one list can wait inside the store for a WAL catch-up.
    list_sync: Arc<Semaphore>,
    sync_wait: Duration,
    row_reads: Arc<Semaphore>,
    row_wait: Duration,
    counts: Arc<Counts>,
    exports: Arc<Semaphore>,
    tail: Arc<tail::Hub>,
    stall: Duration,
    view_limit: usize,
    hooks: WriteHooks,
    /// One delete or purge at a time.
    deletes: Arc<Semaphore>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

fn openapi_text() -> &'static Bytes {
    static DOC: OnceLock<Bytes> = OnceLock::new();
    DOC.get_or_init(|| {
        Bytes::from(serde_json::to_vec_pretty(&openapi::document()).unwrap_or_default())
    })
}

impl From<QueryError> for Reply {
    fn from(e: QueryError) -> Self {
        match e {
            QueryError::Bad(m) => Self::error(400, "bad_request", &m.0),
            QueryError::TooLarge(m) => Self::error(
                413,
                "too_large",
                m.strip_prefix(query::TOO_LARGE).unwrap_or(&m),
            ),
            QueryError::Busy => Self::busy("more days now need row reads; try again shortly"),
            QueryError::Store(e) => {
                let id = log::error_with_id(format_args!("query failed: {e}"));
                Self::error(
                    500,
                    "storage_error",
                    &format!("the query failed; error id {id} in the server log"),
                )
            }
        }
    }
}

impl From<BadParam> for Reply {
    fn from(e: BadParam) -> Self {
        Self::error(400, "bad_request", &e.0)
    }
}

/// Whether a path belongs to this API (the server routes it here).
#[must_use]
pub fn owns(path: &str) -> bool {
    path.starts_with("/api/")
}

/// Whether the route of a path needs a key; `None` for an unknown path.
#[must_use]
pub fn needs_key(path: &str) -> Option<bool> {
    routes::find(path).map(|(r, _)| r.auth)
}

impl Api {
    /// An API over `store`. Registers the live tail as the store's observer (replacing
    /// any other), so make one `Api` per store.
    #[must_use]
    pub fn new(store: Arc<Engine>) -> Self {
        let hub = Arc::new(tail::Hub::default());
        let h = Arc::clone(&hub);
        store.set_observer(Some(Arc::new(move |project, span| h.span(project, span))));
        Self {
            store,
            update: Arc::default(),
            slots: Arc::new(Semaphore::new(QUERY_SLOTS)),
            list_sync: Arc::new(Semaphore::new(1)),
            sync_wait: ROW_READ_WAIT,
            row_reads: Arc::new(Semaphore::new(ROW_READ_SLOTS)),
            row_wait: ROW_READ_WAIT,
            counts: Arc::default(),
            exports: Arc::new(Semaphore::new(EXPORT_SLOTS)),
            tail: hub,
            stall: MAX_STALL,
            view_limit: MAX_VIEW_BYTES,
            hooks: WriteHooks::default(),
            deletes: Arc::new(Semaphore::new(1)),
        }
    }

    /// Publish the last local release check. Reading /me never contacts a third party.
    pub fn set_update_info(&self, info: Json) {
        if let Ok(mut update) = self.update.write() {
            *update = info;
        }
    }

    /// Sets what runs around a delete: the audit log and the step before data changes.
    pub fn set_write_hooks(&mut self, hooks: WriteHooks) {
        self.hooks = hooks;
    }

    /// Answers a request that deletes data (`DELETE /api/v1/traces`, `POST
    /// /api/v1/purge`). The server has already checked that `caller` may delete; `who`
    /// names the caller in the audit log (a key's listed prefix, never the key).
    pub async fn handle_write(
        &self,
        caller: &Caller,
        who: &str,
        method: &str,
        path: &str,
        raw_query: &str,
    ) -> Reply {
        let Some((route, _)) = routes::find_method(method, path) else {
            return Reply::error(
                404,
                "not_found",
                "no such API route; see /api/v1/openapi.json",
            );
        };
        let q = Query::parse(raw_query);
        if let Some(unknown) = q.keys().find(|k| !known_param(route, k)) {
            return Reply::error(
                400,
                "bad_request",
                &format!("unknown parameter '{unknown}'"),
            );
        }
        let Ok(permit) = Arc::clone(&self.deletes).acquire_owned().await else {
            return Reply::error(503, "unavailable", "server is shutting down");
        };
        let store = Arc::clone(&self.store);
        let hooks = self.hooks.clone();
        let caller = caller.clone();
        let who = who.to_owned();
        let id = route.id;
        let res = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let (action, res) = if id == RouteId::Purge {
                ("purge", delete::purge(&store, &hooks, &caller, &q))
            } else {
                ("delete", delete::delete_traces(&store, &hooks, &caller, &q))
            };
            delete::finish(&hooks, &caller, &who, action, &q, res)
        })
        .await;
        res.unwrap_or_else(|e| {
            let id = log::error_with_id(format_args!("delete task failed: {e}"));
            Reply::error(
                500,
                "internal",
                &format!("the delete failed; error id {id} in the server log"),
            )
        })
    }

    /// Sets how long an export or tail waits for a client that stopped reading (for
    /// tests; [`MAX_STALL`] by default).
    #[doc(hidden)]
    pub fn set_stall_limit(&mut self, stall: Duration) {
        self.stall = stall;
    }

    /// Sets the most bytes a trace or session view answers with (for tests;
    /// [`MAX_VIEW_BYTES`] by default).
    #[doc(hidden)]
    pub fn set_view_limit(&mut self, bytes: usize) {
        self.view_limit = bytes;
    }

    /// Sets the list catch-up budget for tests.
    #[doc(hidden)]
    pub fn set_sync_wait(&mut self, wait: Duration) {
        self.sync_wait = wait;
    }

    /// Holds list catch-up while a test exercises concurrent requests.
    #[doc(hidden)]
    pub async fn take_list_sync_slot(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        Arc::clone(&self.list_sync).acquire_owned().await.ok()
    }

    /// Takes the slot of the list or usage query that reads several days not sealed yet,
    /// and sets how long others wait for it (for tests).
    #[doc(hidden)]
    pub async fn take_row_read_slot(
        &mut self,
        wait: Duration,
    ) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.row_wait = wait;
        Arc::clone(&self.row_reads).acquire_owned().await.ok()
    }

    /// Queries stopped because their client went away, and queries refused as busy
    /// (`503`), since the server started.
    #[must_use]
    pub fn query_counts(&self) -> (u64, u64) {
        (
            self.counts.cancelled.load(Ordering::Relaxed),
            self.counts.busy.load(Ordering::Relaxed),
        )
    }

    /// Ends every live tail and refuses new ones (call on shutdown, so open browser tabs
    /// do not hold the server up).
    pub fn close(&self) {
        self.tail.close();
    }

    /// Live tail listeners now.
    #[must_use]
    pub fn tail_listeners(&self) -> usize {
        self.tail.listeners()
    }

    /// Answers a GET request. `caller` is `None` only for routes that need no key.
    pub async fn handle(&self, caller: Option<&Caller>, path: &str, raw_query: &str) -> Reply {
        let Some((route, arg)) = routes::find(path) else {
            return Reply::error(
                404,
                "not_found",
                "no such API route; see /api/v1/openapi.json",
            );
        };
        let q = Query::parse(raw_query);
        match route.id {
            RouteId::OpenApi => {
                return Reply {
                    status: 200,
                    content_type: "application/json",
                    headers: Vec::new(),
                    body: Body::Full(openapi_text().clone()),
                };
            }
            RouteId::LangfuseHealth => {
                return Reply::json(
                    200,
                    &json!({"status": "OK", "version": env!("CARGO_PKG_VERSION")}),
                );
            }
            _ => {}
        }
        let Some(caller) = caller.cloned() else {
            return Reply::error(401, "unauthenticated", "API key required");
        };
        // Langfuse clients may send parameters of the full API; those routes ignore them.
        let strict = route.tag != "langfuse";
        if let Some(unknown) = q.keys().find(|k| strict && !known_param(route, k)) {
            return Reply::error(
                400,
                "bad_request",
                &format!("unknown parameter '{unknown}'"),
            );
        }
        match route.id {
            RouteId::Export => return self.export(&caller, &q).await,
            RouteId::Tail => return self.tail(&caller, &q),
            RouteId::Me => {
                return Reply::json(
                    200,
                    &json!({
                        "project": caller.project_name,
                        "access":caller.access,
                        "project_id": caller.project,
                        "version": env!("CARGO_PKG_VERSION"),
                        "revision": REVISION,
                        "update": self.update.read().ok().as_deref(),
                    }),
                );
            }
            _ => {}
        }
        self.read(caller, route.id, arg, q).await
    }

    async fn read(&self, caller: Caller, id: RouteId, arg: Option<String>, q: Query) -> Reply {
        // Pin the relative range before queueing so admission and the eventual
        // read use the same dates even across a UTC day boundary.
        let requested = now();
        let (row_permit, prepared) = match self.prepare_list(&caller, id, &q, requested).await {
            Ok(p) => p,
            Err(r) => return r,
        };
        let Ok(permit) = Arc::clone(&self.slots).acquire_owned().await else {
            return Reply::error(503, "unavailable", "server is shutting down");
        };
        let store = Arc::clone(&self.store);
        // When the client goes away the server drops this future: the guard then tells
        // the query to stop.
        let token = cancel::Token::new();
        let guard = token.guard();
        let counts = Arc::clone(&self.counts);
        let limit = self.view_limit;
        let res = tokio::task::spawn_blocking(move || {
            let r = cancel::with(&token, || {
                let plan = ReadPlan {
                    requested,
                    single_row_day: row_permit.is_none(),
                };
                let read =
                    |engine: &Engine| run(engine, &caller, id, arg.as_deref(), &q, limit, plan);
                match prepared {
                    Some(ready) => ready.run(plan.single_row_day, read),
                    None => read(&store),
                }
            });
            drop(permit);
            drop(row_permit);
            let cancelled = r.is_err() && token.is_cancelled();
            if cancelled {
                counts.cancelled.fetch_add(1, Ordering::Relaxed);
            }
            (r, cancelled)
        })
        .await;
        guard.disarm();
        match res {
            Ok((Ok(r), _)) => r,
            // The client went away: nobody reads the answer, and nothing failed.
            Ok((Err(_), true)) => Reply::error(499, "cancelled", "the client went away"),
            Ok((Err(e), false)) => {
                if matches!(e, QueryError::Busy) {
                    self.counts.busy.fetch_add(1, Ordering::Relaxed);
                }
                e.into()
            }
            Err(e) => Self::task_error(&e),
        }
    }

    fn task_error(e: &tokio::task::JoinError) -> Reply {
        let id = log::error_with_id(format_args!("query task failed: {e}"));
        Reply::error(
            500,
            "internal",
            &format!("the query failed; error id {id} in the server log"),
        )
    }

    fn busy(&self, reason: &str) -> Reply {
        self.counts.busy.fetch_add(1, Ordering::Relaxed);
        Reply::busy(reason)
    }

    /// Hold the row-read slot and the heavy gate only for lists requiring both.
    async fn row_read_slot(&self) -> Result<RowPass, Reply> {
        let deadline = tokio::time::Instant::now() + self.row_wait;
        let busy = || {
            self.busy("another query is reading days not sealed yet, or the store is building the digest of a past day; try again shortly")
        };
        let permit =
            match tokio::time::timeout_at(deadline, Arc::clone(&self.row_reads).acquire_owned())
                .await
            {
                Ok(Ok(p)) => p,
                Ok(Err(_)) => {
                    return Err(Reply::error(503, "unavailable", "server is shutting down"));
                }
                Err(_) => return Err(busy()),
            };
        // Then the store's heavy gate, in what is left of the wait.
        let gate = self.store.heavy_gate();
        if self.row_wait.is_zero() {
            return gate
                .enter_within(Duration::ZERO)
                .map(|pass| (permit, pass))
                .ok_or_else(busy);
        }
        // The blocking pool may itself have a queue. A worker starting late
        // must not take the gate or restart the wait on a fresh budget.
        let mut task = tokio::task::spawn_blocking(move || {
            let left = deadline.checked_duration_since(tokio::time::Instant::now())?;
            let pass = gate.enter_within(left)?;
            (tokio::time::Instant::now() <= deadline).then_some((permit, pass))
        });
        if let Ok(Ok(Some(pair))) = tokio::time::timeout_at(deadline, &mut task).await {
            Ok(pair)
        } else {
            task.abort();
            Err(busy())
        }
    }

    /// Classify the list and take in the log before taking any of the query slots.
    async fn prepare_list(
        &self,
        caller: &Caller,
        id: RouteId,
        q: &Query,
        requested: u64,
    ) -> Result<(Option<RowPass>, Option<PreparedRead>), Reply> {
        if !matches!(
            id,
            RouteId::ListTraces | RouteId::ListSessions | RouteId::Usage
        ) {
            return Ok((None, None));
        }
        let f = Filter::parse(q, requested)?;
        let project = caller.project;
        let start = std::time::Instant::now();
        let (ready, rows) = self
            .sync_list(self.sync_wait, move |store| {
                let several = || {
                    let days = f.known_days(store, project);
                    days.len() >= 2 && store.row_days(project, &days).len() >= 2
                };
                if several() {
                    // If the heavy gate will refuse us, leave the log alone.
                    return Ok((None, true));
                }
                let ready = store.prepare_read()?;
                Ok((Some(ready), several()))
            })
            .await?;
        let left = self.sync_wait.saturating_sub(start.elapsed());
        let permit = if rows {
            Some(self.row_read_slot().await?)
        } else {
            None
        };
        let ready = match ready {
            Some(read) => read,
            None => self.sync_list(left, Engine::prepare_read).await?,
        };
        Ok((permit, Some(ready)))
    }

    /// One budget covers queueing, waiting for the store and taking in the log.
    /// The blocking task keeps the permit until it actually stops, including
    /// after a timeout or disconnect. Do not tie up a thread per waiting list.
    async fn sync_list<R: Send + 'static>(
        &self,
        wait: Duration,
        read: impl FnOnce(&Arc<Engine>) -> qulight_store::Result<R> + Send + 'static,
    ) -> Result<R, Reply> {
        let token = cancel::Token::new();
        let guard = token.guard();
        let work = async {
            let permit = Arc::clone(&self.list_sync)
                .acquire_owned()
                .await
                .map_err(|_| Reply::error(503, "unavailable", "server is shutting down"))?;
            let store = Arc::clone(&self.store);
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                cancel::with(&token, || {
                    cancel::check()?;
                    read(&store)
                })
            })
            .await
            .map_err(|e| Self::task_error(&e))?
            .map_err(|e| Reply::from(QueryError::Store(e)))
        };
        if let Ok(result) = tokio::time::timeout(wait, work).await {
            guard.disarm();
            result
        } else {
            Err(self.busy("the store is catching up on new data; try again shortly"))
        }
    }

    fn tail(&self, caller: &Caller, q: &Query) -> Reply {
        let mut f = match Filter::parse(q, now()) {
            Ok(f) => f,
            Err(e) => return e.into(),
        };
        // Every new span, whatever its start time (late spans included).
        f.from = 0;
        f.to = u64::MAX;
        let Some(rx) = self.tail.subscribe(caller.project, f, self.stall) else {
            return Reply::error(
                503,
                "unavailable",
                &format!("too many live tails (at most {})", tail::MAX_LISTENERS),
            );
        };
        Reply {
            status: 200,
            content_type: "text/event-stream",
            headers: Vec::new(),
            body: Body::Stream(Stream::new(rx)),
        }
    }

    async fn export(&self, caller: &Caller, q: &Query) -> Reply {
        let format = match Format::parse(q.get("format")) {
            Ok(f) => f,
            Err(e) => return e.into(),
        };
        let mut f = match Filter::parse(q, now()) {
            Ok(f) => f,
            Err(e) => return e.into(),
        };
        let (traces, sessions) = match export_ids(q, &mut f) {
            Ok(ids) => ids,
            Err(r) => return r,
        };
        let Ok(permit) = Arc::clone(&self.exports).acquire_owned().await else {
            return Reply::error(503, "unavailable", "server is shutting down");
        };
        let (tx, rx) = mpsc::channel::<Bytes>(CHUNKS_QUEUED);
        let store = Arc::clone(&self.store);
        let project = caller.project;
        let runtime = tokio::runtime::Handle::current();
        let stall = self.stall;
        let whole = Arc::new(AtomicBool::new(false));
        let done = Arc::clone(&whole);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let mut out = Vec::with_capacity(CHUNK_BYTES * 2);
            let mut ex = Exporter::new(format, &mut out);
            let send = |out: &mut Vec<u8>, force: bool| -> qulight_store::Result<()> {
                if out.len() >= CHUNK_BYTES || (force && !out.is_empty()) {
                    let chunk =
                        Bytes::from(std::mem::replace(out, Vec::with_capacity(CHUNK_BYTES * 2)));
                    // Bounded: a client that stops reading gives the slot back.
                    runtime
                        .block_on(tokio::time::timeout(stall, tx.send(chunk)))
                        .ok()
                        .and_then(Result::ok)
                        .ok_or_else(|| qulight_store::Error::Invalid(CLIENT_GONE.into()))?;
                }
                Ok(())
            };
            let mut sink = |r: SharedSpan| -> qulight_store::Result<()> {
                // Noticed even when nothing matches, so the scan does not run on alone.
                if tx.is_closed() {
                    return Err(qulight_store::Error::Invalid(CLIENT_GONE.into()));
                }
                if !f.span_selected(&r.rec)
                    || !f.content_matches(&r.items)
                    || !f.terms.span_ok(&r.items)
                {
                    return Ok(());
                }
                ex.span(r, &mut out)
                    .map_err(|e| qulight_store::Error::Invalid(e.to_string()))?;
                send(&mut out, false)
            };
            let res = if !traces.is_empty() {
                traces
                    .iter()
                    .try_for_each(|id| store.trace_shared(project, id, &mut sink))
            } else if !sessions.is_empty() {
                sessions
                    .iter()
                    .try_for_each(|s| store.session_shared(project, s, &mut sink))
            } else {
                f.days(&store, project).and_then(|days| {
                    days.into_iter().rev().try_for_each(|d| {
                        store.scan_day(project, d, &|r| f.span_selected(r), true, &mut sink)
                    })
                })
            };
            drop(sink);
            let res = res.and_then(|()| {
                ex.finish(&mut out)
                    .map_err(|e| qulight_store::Error::Invalid(e.to_string()))
            });
            export_end(res.and_then(|()| send(&mut out, true)), &done, &tx);
        });
        Reply {
            status: 200,
            content_type: format.content_type(),
            headers: vec![(
                "content-disposition",
                format!(
                    "attachment; filename=\"qulight-export.{}\"",
                    format.extension()
                ),
            )],
            body: Body::Stream(Stream::checked(rx, whole)),
        }
    }
}

/// Most trace ids, and most session ids, one export takes.
pub const MAX_EXPORT_IDS: usize = 500;

/// Why an export stopped when its client closed the connection or stopped reading.
const CLIENT_GONE: &str = "client went away";

/// The trace and session ids of an export. With ids and no time range the whole traces or
/// sessions are exported; several sessions are each read by their id, not filtered by one.
fn export_ids(q: &Query, f: &mut Filter) -> Result<(Vec<[u8; 16]>, Vec<String>), Reply> {
    let mut traces: Vec<[u8; 16]> = Vec::new();
    for t in q.all("trace_id") {
        let Some(id) = params::trace_id(&t) else {
            return Err(Reply::error(
                400,
                "bad_request",
                "trace_id must be 32 hex characters",
            ));
        };
        traces.push(id);
    }
    let sessions = q.all("session_id");
    if traces.len() > MAX_EXPORT_IDS || sessions.len() > MAX_EXPORT_IDS {
        return Err(Reply::error(
            400,
            "bad_request",
            &format!("export takes at most {MAX_EXPORT_IDS} trace or session ids"),
        ));
    }
    if traces.is_empty() && !sessions.is_empty() {
        f.session = None;
    }
    if (!traces.is_empty() || !sessions.is_empty())
        && q.get("from").is_none()
        && q.get("to").is_none()
    {
        f.from = 0;
        f.to = u64::MAX;
    }
    Ok((traces, sessions))
}

/// Marks an export whole, or logs why it is not. A failure mid-stream cannot change the
/// status any more: the body then ends with [`Cut`] (the server aborts the response, so
/// the client sees a failed download, not a short file).
fn export_end(res: qulight_store::Result<()>, whole: &AtomicBool, tx: &mpsc::Sender<Bytes>) {
    match res {
        Ok(()) => whole.store(true, Ordering::Release),
        // A client that went away or stopped reading needs no log line.
        Err(qulight_store::Error::Invalid(m)) if m == CLIENT_GONE => {}
        Err(e) if !tx.is_closed() => {
            log::error_with_id(format_args!("export failed: {e}"));
        }
        Err(_) => {}
    }
}

fn known_param(route: &Route, k: &str) -> bool {
    route
        .params
        .iter()
        .flat_map(|g| g.iter())
        .any(|p| p.name == k && p.at == routes::In::Query)
}

fn page_args(q: &Query) -> Result<(Option<Cursor>, usize), BadParam> {
    let limit = match q.u64("limit")? {
        None => DEFAULT_LIMIT,
        Some(n) if (1..=MAX_LIMIT as u64).contains(&n) => usize::try_from(n).unwrap_or(MAX_LIMIT),
        Some(_) => return Err(BadParam(format!("limit must be 1 to {MAX_LIMIT}"))),
    };
    let cursor = q.get("cursor").map(Cursor::decode).transpose()?;
    Ok((cursor.map(|c| c.for_limit(limit)), limit))
}

fn view_format(q: &Query) -> Result<bool, BadParam> {
    match q.get("format") {
        None | Some("json") => Ok(false),
        Some("markdown" | "md") => Ok(true),
        Some(o) => Err(BadParam(format!(
            "format must be json or markdown, not '{o}'"
        ))),
    }
}

fn gather(
    limit: usize,
    f: impl FnOnce(&mut SharedSink<'_>) -> qulight_store::Result<()>,
) -> Result<Gathered, QueryError> {
    let mut g = Gathered::new(limit);
    f(&mut |r| g.add(r))?;
    g.finish();
    Ok(g)
}

fn not_found(what: &str, lf: bool) -> Reply {
    if lf {
        Reply::json(404, &json!({"message": format!("{what} not found")}))
    } else {
        Reply::error(404, "not_found", &format!("{what} not found"))
    }
}

#[derive(Clone, Copy)]
struct ReadPlan {
    requested: u64,
    single_row_day: bool,
}

impl ReadPlan {
    fn filter(self, q: &Query) -> Result<Filter, BadParam> {
        let mut f = Filter::parse(q, self.requested)?;
        f.single_row_day = self.single_row_day;
        Ok(f)
    }
}

/// Lists traces or sessions. A text search gets a time limit and may
/// return a partial page.
fn list(
    store: &Engine,
    p: i64,
    id: RouteId,
    q: &Query,
    plan: ReadPlan,
) -> Result<Reply, QueryError> {
    let f = plan.filter(q)?;
    let (cursor, limit) = page_args(q)?;
    let (data, next, partial) = if id == RouteId::ListTraces {
        let deadline = f
            .text
            .is_some()
            .then(|| std::time::Instant::now() + query::SEARCH_TIME);
        let page = query::list_traces_until(store, p, &f, cursor.as_ref(), limit, deadline)?;
        let mut data = page
            .rows
            .iter()
            .map(query::TraceSummary::to_json)
            .collect::<Vec<_>>();
        let prompts = match q.get("preview") {
            None => false,
            Some("prompt") => true,
            Some(_) => return Err(BadParam("preview must be prompt".into()).into()),
        };
        view::add_previews(store, p, &page.rows, &mut data, prompts)?;
        (data, page.next, page.partial)
    } else {
        let page = query::list_sessions(store, p, &f, cursor.as_ref(), limit)?;
        (
            page.rows
                .iter()
                .map(query::SessionSummary::to_json)
                .collect(),
            page.next,
            page.partial,
        )
    };
    // Session lists read the content of their candidates whatever the match.
    let path = if id == RouteId::ListTraces {
        f.search_path()
    } else {
        f.text.as_ref().map(|_| query::SearchPath::Read)
    };
    Ok(Reply::json(
        200,
        &json!({
            "data": data,
            "next_cursor": next.map(|c| c.encode()),
            "partial": partial,
            "search_path": path.map(query::SearchPath::as_str),
        }),
    ))
}

/// Most traces one page of a session view holds.
const MAX_PAGE_TRACES: usize = 10_000;

/// A page of a session view keeps at most this share of the view bound (8 MiB of the
/// 24 MiB) of content and span fields, unless it holds one trace only.
const PAGE_SHARE: usize = 3;

/// One page of a session view. Reads the session twice: its spans without content, to
/// put its traces in start order and pick the page's, then everything, keeping the
/// content of the page's traces only (the conversations need every message's identity,
/// not its bytes). Memory: the span fields of the session, a few bytes per content item,
/// and the page's content.
fn session_page(
    store: &Engine,
    p: i64,
    sid: &str,
    q: &Query,
    limit: usize,
) -> Result<Reply, QueryError> {
    let traces = match q.u64("limit")? {
        None => MAX_PAGE_TRACES,
        Some(n) if (1..=MAX_PAGE_TRACES as u64).contains(&n) => {
            usize::try_from(n).unwrap_or(MAX_PAGE_TRACES)
        }
        Some(_) => {
            return Err(BadParam(format!("limit must be 1 to {MAX_PAGE_TRACES}")).into());
        }
    };
    let after =
        match q.get("cursor") {
            None => None,
            Some(c) => Some(page_cursor(c).ok_or_else(|| {
                BadParam("cursor must be a next_cursor of this session view".into())
            })?),
        };
    let mut starts: HashMap<[u8; 16], u64> = HashMap::new();
    store.session_rows(p, sid, &mut |s| {
        cancel::check()?;
        let r = &s.rec;
        let e = starts.entry(r.trace_id).or_insert(0);
        if r.start > 0 && (*e == 0 || r.start < *e) {
            *e = r.start;
        }
        Ok(())
    })?;
    if starts.is_empty() {
        return Ok(not_found("session", false));
    }
    let mut order: Vec<(u64, [u8; 16])> = starts.into_iter().map(|(t, s)| (s, t)).collect();
    order.sort_unstable();
    let from = after.map_or(0, |c| order.partition_point(|x| *x < c));
    let window: Vec<[u8; 16]> = order.iter().skip(from).take(traces).map(|x| x.1).collect();
    let mut g = Gathered::page(limit, limit / PAGE_SHARE, &window);
    store.session_shared(p, sid, &mut |r| {
        cancel::check()?;
        g.add(r)
    })?;
    g.finish();
    let mut body = g.session_page_json(sid)?;
    let held = g.page_end().unwrap_or(window.len()).max(1);
    let next = order
        .get(from + held)
        .map(|(s, t)| format!("{s}-{}", qulight_store::record::to_hex(t)));
    if let Json::Object(m) = &mut body {
        m.insert("next_cursor".into(), json!(next));
    }
    Ok(Reply::json(200, &body))
}

/// The (start, trace id) a session page cursor names.
fn page_cursor(c: &str) -> Option<(u64, [u8; 16])> {
    let (s, t) = c.split_once('-')?;
    Some((s.parse().ok()?, params::trace_id(t)?))
}

/// Runs a non-streaming route (on a blocking thread).
fn run(
    store: &Engine,
    caller: &Caller,
    id: RouteId,
    arg: Option<&str>,
    q: &Query,
    limit: usize,
    plan: ReadPlan,
) -> Result<Reply, QueryError> {
    let p = caller.project;
    Ok(match id {
        RouteId::ListTraces | RouteId::ListSessions => list(store, p, id, q, plan)?,
        RouteId::GetTrace | RouteId::LangfuseTrace => {
            let lf = id == RouteId::LangfuseTrace;
            let markdown = !lf && view_format(q)?;
            let raw = arg.unwrap_or_default();
            let Some(tid) = params::trace_id(raw) else {
                return Ok(if lf {
                    not_found("trace", true)
                } else {
                    Reply::error(400, "bad_request", "trace id must be 32 hex characters")
                });
            };
            let g = gather(limit, |sink| store.trace_shared(p, &tid, sink))?;
            if g.spans.is_empty() {
                return Ok(not_found("trace", lf));
            }
            if lf {
                langfuse::check_trace(&g)?;
                Reply::json(200, &langfuse::trace(&g, tid))
            } else if markdown {
                Reply::text(
                    "text/markdown; charset=utf-8",
                    g.markdown(&format!("Trace {raw}"))?,
                )
            } else {
                g.check_expanded()?;
                Reply::json(200, &g.trace_json())
            }
        }
        RouteId::GetSession | RouteId::LangfuseSession => {
            let lf = id == RouteId::LangfuseSession;
            let markdown = !lf && view_format(q)?;
            let sid = arg.unwrap_or_default();
            if !lf && (q.get("limit").is_some() || q.get("cursor").is_some()) {
                if markdown {
                    return Err(
                        BadParam("limit and cursor work with format=json only".into()).into(),
                    );
                }
                return session_page(store, p, sid, q, limit);
            }
            let g = gather(limit, |sink| store.session_shared(p, sid, sink))?;
            if g.spans.is_empty() {
                return Ok(not_found("session", lf));
            }
            if lf {
                langfuse::check_session(&g)?;
                Reply::json(200, &langfuse::session(&g, sid, &caller.project_name))
            } else if markdown {
                Reply::text(
                    "text/markdown; charset=utf-8",
                    g.markdown(&format!("Session {sid}"))?,
                )
            } else {
                g.check_expanded()?;
                Reply::json(200, &g.session_json(sid))
            }
        }
        RouteId::Usage => {
            let f = plan.filter(q)?;
            if f.text.is_some() || !f.terms.is_empty() {
                return Err(BadParam(
                    "q, q_all, q_not and q_regex are not supported for usage".into(),
                )
                .into());
            }
            let (by, then) = GroupBy::parse_pair(q.get("group_by"))?;
            Reply::json_bytes(query::usage_body(store, p, &f, by, then)?)
        }
        RouteId::Export
        | RouteId::Tail
        | RouteId::Me
        | RouteId::OpenApi
        | RouteId::LangfuseHealth
        | RouteId::DeleteTraces
        | RouteId::Purge => Reply::error(500, "internal", "route handled elsewhere"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_wait_includes_time_in_the_blocking_pool_queue() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let mut cfg =
                qulight_store::StoreConfig::new(dir.path().join("store"), dir.path().join("wal"));
            cfg.background = false;
            let mut api = Api::new(Arc::new(Engine::open(cfg).unwrap().0));
            api.row_wait = Duration::from_millis(50);
            let (release, wait) = std::sync::mpsc::channel::<()>();
            let (started, ready) = tokio::sync::oneshot::channel();
            let worker = tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                let _ = wait.recv_timeout(Duration::from_secs(5));
            });
            ready.await.unwrap();
            let result = tokio::time::timeout(Duration::from_secs(2), api.row_read_slot()).await;
            drop(release);
            worker.await.unwrap();
            assert!(matches!(result, Ok(Err(Reply { status: 503, .. }))));
            assert_eq!(api.query_counts(), (0, 1));
            api.row_wait = Duration::from_secs(2);
            assert!(api.row_read_slot().await.is_ok());
        });
    }
}
