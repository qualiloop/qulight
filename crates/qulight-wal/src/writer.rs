//! The writer: one thread, group commit, torn-tail recovery on open.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, IoSlice, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use bytes::Bytes;
use tokio::sync::oneshot;

use crate::format::{
    FRAME_HEADER_LEN, Next, SEGMENT_HEADER_LEN, check_frame, check_header, frame_crc,
    list_segments, segment_header, segment_path, sync_dir,
};
use crate::{Position, WalConfig, WalError, WalFaults};

/// Stop adding appends to a group once it holds this many payload bytes.
const GROUP_BYTES: u64 = 8 * 1024 * 1024;
/// After a failed write or sync, appends are refused for this long before the writer
/// tries again (a full disk is not checked on every request).
pub const RETRY_INTERVAL: Duration = Duration::from_secs(1);
const READ_BUFFER: usize = 64 * 1024;
const LOCK_FILE: &str = "LOCK";

/// Where an acknowledged record was written. It is on stable storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Appended {
    /// Where the frame starts.
    pub position: Position,
    /// Payload length in bytes.
    pub len: u32,
}

/// What recovery found when the log was opened.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Recovery {
    /// Number of segment files after recovery.
    pub segments: usize,
    /// Sequence number of the active segment.
    pub active_segment: u64,
    /// Complete frames found in the active segment.
    pub records_in_active_segment: u64,
    /// Bytes cut from the end of the active segment.
    pub truncated_bytes: u64,
    /// Why bytes were cut, when they were.
    pub truncated_reason: Option<String>,
}

/// Why the writer is refusing appends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stopped {
    /// The last write or sync failed because the disk (or the quota) is full.
    pub disk_full: bool,
    /// The error, as text.
    pub reason: String,
}

enum Request {
    Append {
        records: Vec<Vec<Bytes>>,
        reply: Reply,
    },
    /// Start a new segment (when the active one holds a record).
    Rotate(oneshot::Sender<Result<(), WalError>>),
    Shutdown,
}

/// Handle to an open log. Clone it freely; all clones feed the same writer thread.
#[derive(Clone)]
pub struct Wal {
    tx: mpsc::Sender<Request>,
    thread: Arc<Mutex<Option<JoinHandle<()>>>>,
    dir: PathBuf,
    max_record_bytes: u32,
    shared: Arc<Shared>,
}

/// What the writer thread shares with the handles.
#[derive(Debug, Default)]
struct Shared {
    records: AtomicU64,
    syncs: AtomicU64,
    /// Bytes written to segment files since open (frames and segment headers).
    written: AtomicU64,
    /// End of the data known to be on stable storage.
    durable: Arc<Mutex<Position>>,
    /// Set while the writer refuses appends after a failed write or sync.
    stopped: Mutex<Option<Stopped>>,
    /// Size of the log folder at the last scan, and `written` at that time.
    scan: Mutex<(u64, u64)>,
}

/// The end of the durable part of a log, for readers that must not see records before
/// their append was acknowledged (see [`crate::WalReader::with_limit`]). Cheap to clone.
#[derive(Debug, Clone)]
pub struct DurableEnd(Arc<Mutex<Position>>);

impl DurableEnd {
    /// The position just after the last synced frame.
    #[must_use]
    pub fn get(&self) -> Position {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// What the writer has done since the log was opened.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WalStats {
    /// Records written and acknowledged.
    pub records: u64,
    /// Syncs to stable storage. Fewer syncs than records means appends were grouped.
    pub syncs: u64,
}

impl std::fmt::Debug for Wal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Wal")
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

impl Wal {
    /// Opens (or creates) the log in `config.dir`, recovers the active segment and starts
    /// the writer thread.
    ///
    /// # Errors
    ///
    /// [`WalError::Locked`] when another process has the folder open, [`WalError::Corrupt`]
    /// when the last segment is not a log segment, and I/O errors.
    pub fn open(config: &WalConfig) -> Result<(Self, Recovery), WalError> {
        let dir = config.dir.clone();
        crate::create_private_dir_all(&dir)
            .map_err(|e| WalError::io(format!("creating {}", dir.display()), e))?;
        let lock = lock_dir(&dir)?;
        let (state, recovery) = recover(&dir)?;
        let on_disk = folder_bytes(&dir)
            .map_err(|e| WalError::io(format!("listing {}", dir.display()), e))?;
        let shared = Arc::new(Shared {
            durable: Arc::new(Mutex::new(Position {
                segment: state.seq,
                offset: state.len,
            })),
            scan: Mutex::new((on_disk, 0)),
            ..Shared::default()
        });
        let mut writer = Writer {
            dir: dir.clone(),
            file: state.file,
            seq: state.seq,
            len: state.len,
            synced_len: state.len,
            segment_bytes: config.segment_bytes.max(SEGMENT_HEADER_LEN + 1),
            max_record_bytes: config.max_record_bytes,
            failed: None,
            shared: Arc::clone(&shared),
            faults: config.faults.clone(),
            _lock: lock,
        };
        let (tx, rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("qulight-wal".to_owned())
            .spawn(move || writer.run(&rx))
            .map_err(|e| WalError::io("starting the write-ahead log thread", e))?;
        Ok((
            Self {
                tx,
                thread: Arc::new(Mutex::new(Some(thread))),
                dir,
                max_record_bytes: config.max_record_bytes,
                shared,
            },
            recovery,
        ))
    }

    /// The log folder.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Records written and syncs done since the log was opened.
    #[must_use]
    pub fn stats(&self) -> WalStats {
        WalStats {
            records: self.shared.records.load(Ordering::Relaxed),
            syncs: self.shared.syncs.load(Ordering::Relaxed),
        }
    }

    /// Why appends are refused right now, or `None` when the writer takes them. After a
    /// failed write or sync the writer cuts what was not synced and refuses appends; the
    /// first append at least [`RETRY_INTERVAL`] later tries again, so the log comes back
    /// by itself once the disk has room.
    #[must_use]
    pub fn stopped(&self) -> Option<Stopped> {
        self.shared
            .stopped
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// A handle to the end of the durable data, for readers (see [`DurableEnd`]).
    #[must_use]
    pub fn durable_end(&self) -> DurableEnd {
        DurableEnd(Arc::clone(&self.shared.durable))
    }

    /// Bytes the log takes on disk: the size at the last [`Wal::rescan`] plus everything
    /// written since. Segments deleted since the last scan still count until the next one,
    /// so this errs on the high side. Cheap: no system call.
    #[must_use]
    pub fn disk_bytes(&self) -> u64 {
        let (bytes, at) = *self
            .shared
            .scan
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        bytes
            + self
                .shared
                .written
                .load(Ordering::Relaxed)
                .saturating_sub(at)
    }

    /// Measures the log folder again (segments deleted by a consumer, cut tails) and
    /// returns [`Wal::disk_bytes`].
    ///
    /// # Errors
    ///
    /// When the folder cannot be listed.
    pub fn rescan(&self) -> io::Result<u64> {
        let at = self.shared.written.load(Ordering::Relaxed);
        let bytes = folder_bytes(&self.dir)?;
        *self
            .shared
            .scan
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = (bytes, at);
        Ok(self.disk_bytes())
    }

    /// Largest payload accepted.
    #[must_use]
    pub fn max_record_bytes(&self) -> u32 {
        self.max_record_bytes
    }

    /// Appends one record made of `parts` (written back to back as one payload). Resolves
    /// once the record is on stable storage. The future does not need a Tokio runtime.
    ///
    /// # Errors
    ///
    /// [`WalError::TooLarge`] for a payload over the limit, [`WalError::Failed`] after an
    /// earlier write or sync error, [`WalError::Closed`] after [`Wal::close`].
    pub fn append(
        &self,
        parts: Vec<Bytes>,
    ) -> impl Future<Output = Result<Appended, WalError>> + Send + 'static {
        let all = self.append_all(vec![parts]);
        async move { all.await?.into_iter().next().ok_or(WalError::Closed) }
    }

    /// Appends several records as one unit: they are written back to back in the same
    /// group and acknowledged together, or all refused. (As with any record, a crash
    /// before the sync may keep some of them; none was acknowledged.)
    ///
    /// # Errors
    ///
    /// As for [`Wal::append`]; one record over the limit refuses them all.
    pub fn append_all(
        &self,
        records: Vec<Vec<Bytes>>,
    ) -> impl Future<Output = Result<Vec<Appended>, WalError>> + Send + 'static {
        let (reply, rx) = oneshot::channel();
        let sent = self.tx.send(Request::Append { records, reply }).is_ok();
        async move {
            if !sent {
                return Err(WalError::Closed);
            }
            rx.await.unwrap_or(Err(WalError::Closed))
        }
    }

    /// Blocking form of [`Wal::append`], for plain threads. Do not call it on an async
    /// runtime thread.
    ///
    /// # Errors
    ///
    /// As for [`Wal::append`].
    pub fn append_blocking(&self, parts: Vec<Bytes>) -> Result<Appended, WalError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(Request::Append {
                records: vec![parts],
                reply,
            })
            .map_err(|_| WalError::Closed)?;
        rx.blocking_recv()
            .unwrap_or(Err(WalError::Closed))?
            .into_iter()
            .next()
            .ok_or(WalError::Closed)
    }

    /// Starts a new segment file now, when the active one holds any record: the records
    /// written so far can then be deleted as soon as the store has taken them in (see
    /// `remove_segments_before`), instead of when the segment fills. Used after a delete,
    /// so deleted spans do not stay in the log. Blocks until done; do not call it on an
    /// async runtime thread.
    ///
    /// # Errors
    ///
    /// When syncing the old segment or creating the new one fails (the writer then
    /// refuses appends until a retry works, as after any failed write), or after
    /// [`Wal::close`].
    pub fn rotate_blocking(&self) -> Result<(), WalError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(Request::Rotate(reply))
            .map_err(|_| WalError::Closed)?;
        rx.blocking_recv().unwrap_or(Err(WalError::Closed))
    }

    /// Writes everything queued so far, then stops the writer thread and releases the
    /// folder lock. Appends sent afterwards fail with [`WalError::Closed`]. Blocks until the
    /// thread has finished.
    pub fn close(&self) {
        let _ = self.tx.send(Request::Shutdown);
        let handle = self
            .thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

fn lock_dir(dir: &Path) -> Result<File, WalError> {
    let path = dir.join(LOCK_FILE);
    let file = crate::private_open_options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|e| WalError::io(format!("opening {}", path.display()), e))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(fs::TryLockError::WouldBlock) => Err(WalError::Locked(dir.to_path_buf())),
        Err(fs::TryLockError::Error(e)) => {
            Err(WalError::io(format!("locking {}", path.display()), e))
        }
    }
}

struct OpenSegment {
    file: File,
    seq: u64,
    len: u64,
}

fn create_segment(dir: &Path, seq: u64) -> Result<OpenSegment, WalError> {
    let path = segment_path(dir, seq);
    let ctx = |what: &str| format!("{what} {}", path.display());
    let mut file = crate::private_open_options()
        .create_new(true)
        .read(true)
        .write(true)
        .open(&path)
        .map_err(|e| WalError::io(ctx("creating"), e))?;
    let written = file
        .write_all(&segment_header(seq))
        .map_err(|e| WalError::io(ctx("writing header of"), e))
        .and_then(|()| file.sync_all().map_err(|e| WalError::io(ctx("syncing"), e)));
    if let Err(e) = written {
        // Nothing was acknowledged in it: remove it, so a later try can create it again
        // (a full disk often fails right here).
        drop(file);
        let _ = fs::remove_file(&path);
        return Err(e);
    }
    sync_dir(dir).map_err(|e| WalError::io(format!("syncing {}", dir.display()), e))?;
    Ok(OpenSegment {
        file,
        seq,
        len: SEGMENT_HEADER_LEN,
    })
}

/// Total size of the segment files in `dir`.
fn folder_bytes(dir: &Path) -> io::Result<u64> {
    let mut total = 0;
    for seq in list_segments(dir)? {
        match fs::metadata(segment_path(dir, seq)) {
            Ok(m) => total += m.len(),
            // Deleted by a consumer while listing.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

/// Whether an I/O error means the disk or the quota is full.
fn is_disk_full(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
    ) || matches!(
        e.raw_os_error(),
        // ENOSPC, EDQUOT (Linux); ERROR_HANDLE_DISK_FULL, ERROR_DISK_FULL (Windows).
        Some(28 | 122) if cfg!(unix)
    ) || matches!(e.raw_os_error(), Some(39 | 112) if cfg!(windows))
}

/// Scans the last segment, cuts a torn tail and opens it for appending.
fn recover(dir: &Path) -> Result<(OpenSegment, Recovery), WalError> {
    let seqs =
        list_segments(dir).map_err(|e| WalError::io(format!("listing {}", dir.display()), e))?;
    let Some(&seq) = seqs.last() else {
        let segment = create_segment(dir, 1)?;
        let recovery = Recovery {
            segments: 1,
            active_segment: 1,
            ..Recovery::default()
        };
        return Ok((segment, recovery));
    };

    let path = segment_path(dir, seq);
    let ctx = |what: &str| format!("{what} {}", path.display());
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .map_err(|e| WalError::io(ctx("opening"), e))?;
    let file_len = file
        .metadata()
        .map_err(|e| WalError::io(ctx("reading size of"), e))?
        .len();

    let mut recovery = Recovery {
        segments: seqs.len(),
        active_segment: seq,
        ..Recovery::default()
    };

    if file_len < SEGMENT_HEADER_LEN {
        // The crash hit while the segment was being created: write the header again.
        file.set_len(0)
            .map_err(|e| WalError::io(ctx("truncating"), e))?;
        file.seek(SeekFrom::Start(0))
            .map_err(|e| WalError::io(ctx("seeking in"), e))?;
        file.write_all(&segment_header(seq))
            .map_err(|e| WalError::io(ctx("writing header of"), e))?;
        file.sync_all()
            .map_err(|e| WalError::io(ctx("syncing"), e))?;
        recovery.truncated_bytes = file_len;
        recovery.truncated_reason = Some("segment header cut short".to_owned());
        return Ok((
            OpenSegment {
                file,
                seq,
                len: SEGMENT_HEADER_LEN,
            },
            recovery,
        ));
    }

    let mut header = [0u8; 16];
    {
        let mut reader = BufReader::with_capacity(READ_BUFFER, &mut file);
        reader
            .read_exact(&mut header)
            .map_err(|e| WalError::io(ctx("reading header of"), e))?;
        check_header(&header, seq).map_err(|reason| WalError::Corrupt {
            segment: seq,
            offset: 0,
            reason,
        })?;
        let mut offset = SEGMENT_HEADER_LEN;
        // Every frame is checked (a torn or damaged one is cut), without keeping payloads.
        let mut scratch = vec![0u8; READ_BUFFER];
        loop {
            match check_frame(&mut reader, crate::MAX_FRAME_BYTES, &mut scratch)
                .map_err(|e| WalError::io(ctx("reading"), e))?
            {
                (Next::Frame(_), len) => {
                    offset += FRAME_HEADER_LEN + len;
                    recovery.records_in_active_segment += 1;
                }
                (Next::End, _) => break,
                (Next::Bad(reason), _) => {
                    recovery.truncated_bytes = file_len - offset;
                    recovery.truncated_reason = Some(reason);
                    break;
                }
            }
        }
        if recovery.truncated_bytes > 0 {
            drop(reader);
            file.set_len(offset)
                .map_err(|e| WalError::io(ctx("truncating torn tail of"), e))?;
            file.sync_all()
                .map_err(|e| WalError::io(ctx("syncing"), e))?;
        }
    }
    let len = file_len - recovery.truncated_bytes;
    file.seek(SeekFrom::Start(len))
        .map_err(|e| WalError::io(ctx("seeking in"), e))?;
    Ok((OpenSegment { file, seq, len }, recovery))
}

struct Writer {
    dir: PathBuf,
    file: File,
    seq: u64,
    /// End of the last frame written (may not be synced yet).
    len: u64,
    /// End of the last frame known to be on stable storage.
    synced_len: u64,
    segment_bytes: u64,
    max_record_bytes: u32,
    failed: Option<Failure>,
    shared: Arc<Shared>,
    faults: Option<Arc<WalFaults>>,
    _lock: File,
}

/// A failed write or sync: appends are refused until a retry works.
struct Failure {
    reason: String,
    disk_full: bool,
    at: Instant,
}

impl Failure {
    fn error(&self) -> WalError {
        if self.disk_full {
            WalError::DiskFull(self.reason.clone())
        } else {
            WalError::Failed(self.reason.clone())
        }
    }
}

type Reply = oneshot::Sender<Result<Vec<Appended>, WalError>>;

impl Writer {
    fn run(&mut self, rx: &mpsc::Receiver<Request>) {
        let mut batch: Vec<(Vec<Vec<Bytes>>, Reply)> = Vec::new();
        loop {
            let mut shutdown = false;
            match rx.recv() {
                Ok(Request::Append { records, reply }) => batch.push((records, reply)),
                Ok(Request::Rotate(reply)) => {
                    let _ = reply.send(self.rotate_now());
                    continue;
                }
                Ok(Request::Shutdown) | Err(_) => shutdown = true,
            }
            let mut group_bytes: u64 = batch.iter().map(|(r, _)| records_len(r)).sum();
            while !shutdown && group_bytes < GROUP_BYTES {
                match rx.try_recv() {
                    Ok(Request::Append { records, reply }) => {
                        group_bytes += records_len(&records);
                        batch.push((records, reply));
                    }
                    Ok(Request::Rotate(reply)) => {
                        // After the appends before it.
                        if !batch.is_empty() {
                            self.commit(&mut batch);
                        }
                        let _ = reply.send(self.rotate_now());
                    }
                    Ok(Request::Shutdown) => shutdown = true,
                    Err(_) => break,
                }
            }
            if !batch.is_empty() {
                self.commit(&mut batch);
            }
            if shutdown {
                break;
            }
        }
        // Answer anything still queued after a shutdown request.
        while let Ok(request) = rx.try_recv() {
            match request {
                Request::Append { reply, .. } => {
                    let _ = reply.send(Err(WalError::Closed));
                }
                Request::Rotate(reply) => {
                    let _ = reply.send(Err(WalError::Closed));
                }
                Request::Shutdown => {}
            }
        }
    }

    fn commit(&mut self, batch: &mut Vec<(Vec<Vec<Bytes>>, Reply)>) {
        if let Some(failure) = &self.failed
            && (failure.at.elapsed() < RETRY_INTERVAL || !self.recover())
        {
            for (_, reply) in batch.drain(..) {
                let _ = reply.send(Err(self.failure_error()));
            }
            return;
        }
        let mut pending: Vec<(Reply, Vec<Appended>)> = Vec::with_capacity(batch.len());
        'requests: for (records, reply) in batch.drain(..) {
            if let Some(failure) = &self.failed {
                let _ = reply.send(Err(failure.error()));
                continue;
            }
            let mut lens = Vec::with_capacity(records.len());
            for parts in &records {
                let total = parts_len(parts);
                match u32::try_from(total) {
                    Ok(len) if len <= self.max_record_bytes => lens.push(len),
                    _ => {
                        let _ = reply.send(Err(WalError::TooLarge {
                            len: total,
                            max: self.max_record_bytes,
                        }));
                        continue 'requests;
                    }
                }
            }
            // A new segment starts only between requests: rotating syncs the old segment,
            // and doing that half way through a request would make its first records
            // durable (and later read by the store) even when the request then fails.
            let need: u64 = lens.iter().map(|&l| FRAME_HEADER_LEN + u64::from(l)).sum();
            if self.len > SEGMENT_HEADER_LEN && self.len + need > self.segment_bytes {
                // Earlier requests of this group become durable with the old segment's
                // sync, so they are answered now: they must not be reported as refused.
                if !pending.is_empty() {
                    match self.sync() {
                        Ok(()) => self.acknowledge(pending.drain(..)),
                        Err(e) => {
                            self.fail(&e);
                            let _ = reply.send(Err(self.failure_error()));
                            for (reply, _) in pending.drain(..) {
                                let _ = reply.send(Err(self.failure_error()));
                            }
                            continue 'requests;
                        }
                    }
                }
                if let Err(e) = self.rotate() {
                    self.fail(&e);
                    let _ = reply.send(Err(self.failure_error()));
                    continue 'requests;
                }
            }
            let mut done = Vec::with_capacity(records.len());
            for (parts, len) in records.iter().zip(lens) {
                match self.write_frame(parts, len) {
                    Ok(position) => done.push(Appended { position, len }),
                    Err(e) => {
                        self.fail(&e);
                        let _ = reply.send(Err(self.failure_error()));
                        for (reply, _) in pending.drain(..) {
                            let _ = reply.send(Err(self.failure_error()));
                        }
                        continue 'requests;
                    }
                }
            }
            pending.push((reply, done));
        }
        if pending.is_empty() {
            return;
        }
        match self.sync() {
            Ok(()) => self.acknowledge(pending.drain(..)),
            Err(e) => {
                self.fail(&e);
                for (reply, _) in pending {
                    let _ = reply.send(Err(self.failure_error()));
                }
            }
        }
    }

    /// Answers requests whose records were just synced.
    fn acknowledge(&self, synced: impl Iterator<Item = (Reply, Vec<Appended>)>) {
        for (reply, appended) in synced {
            self.shared
                .records
                .fetch_add(appended.len() as u64, Ordering::Relaxed);
            let _ = reply.send(Ok(appended));
        }
    }

    /// Writes one frame to the active segment. The caller starts a new segment first when
    /// needed (between requests only), so one request may take a segment past its size.
    fn write_frame(&mut self, parts: &[Bytes], len: u32) -> Result<Position, WalError> {
        let frame_len = FRAME_HEADER_LEN + u64::from(len);
        let crc = frame_crc(len, parts.iter().map(Bytes::as_ref));
        if let Some(faults) = &self.faults
            && faults.disk_full.load(Ordering::Relaxed)
        {
            // Like a real full disk: part of the frame lands, then the write fails.
            let half = [0u8; 4];
            let _ = self.file.write_all(&half);
            return Err(WalError::io(
                self.ctx("writing"),
                io::Error::from(io::ErrorKind::StorageFull),
            ));
        }
        let position = Position {
            segment: self.seq,
            offset: self.len,
        };
        // Written straight to the file (no user-space buffer), so readers see the frame
        // at once and a failed write leaves nothing behind to be flushed later. One
        // vectored write per frame. Durability comes from the group sync.
        let mut header = [0u8; 8];
        header[..4].copy_from_slice(&len.to_le_bytes());
        header[4..].copy_from_slice(&crc.to_le_bytes());
        let mut slices: Vec<IoSlice<'_>> = Vec::with_capacity(parts.len() + 1);
        slices.push(IoSlice::new(&header));
        slices.extend(parts.iter().map(|p| IoSlice::new(p)));
        write_all_vectored(&mut self.file, &mut slices)
            .map_err(|e| WalError::io(self.ctx("writing"), e))?;
        self.len += frame_len;
        self.shared.written.fetch_add(frame_len, Ordering::Relaxed);
        Ok(position)
    }

    fn sync(&mut self) -> Result<(), WalError> {
        if let Some(faults) = &self.faults
            && faults.sync_error.load(Ordering::Relaxed)
        {
            return Err(WalError::io(
                self.ctx("syncing"),
                io::Error::other("injected sync failure"),
            ));
        }
        self.file
            .sync_data()
            .map_err(|e| WalError::io(self.ctx("syncing"), e))?;
        self.synced_len = self.len;
        self.set_durable();
        self.shared.syncs.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn set_durable(&self) {
        *self
            .shared
            .durable
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Position {
            segment: self.seq,
            offset: self.synced_len,
        };
    }

    /// [`Wal::rotate_blocking`]: a new segment unless the active one is empty.
    fn rotate_now(&mut self) -> Result<(), WalError> {
        if let Some(failure) = &self.failed
            && (failure.at.elapsed() < RETRY_INTERVAL || !self.recover())
        {
            return Err(self.failure_error());
        }
        if self.len <= SEGMENT_HEADER_LEN {
            return Ok(());
        }
        self.rotate().inspect_err(|e| self.fail(e))
    }

    fn rotate(&mut self) -> Result<(), WalError> {
        self.sync()?;
        let next_path = segment_path(&self.dir, self.seq + 1);
        // Left by a creation that failed half way (only this writer creates segments).
        if next_path.exists() {
            fs::remove_file(&next_path)
                .map_err(|e| WalError::io(format!("removing {}", next_path.display()), e))?;
        }
        let next = create_segment(&self.dir, self.seq + 1)?;
        self.file = next.file;
        self.seq = next.seq;
        self.len = next.len;
        self.synced_len = next.len;
        self.shared
            .written
            .fetch_add(SEGMENT_HEADER_LEN, Ordering::Relaxed);
        self.set_durable();
        Ok(())
    }

    /// Refuses appends from now on (until [`Writer::recover`] works) and cuts anything
    /// not synced, so that later frames never sit behind a partial one. Nothing past the
    /// synced length was acknowledged, and readers with a limit never read past it.
    fn fail(&mut self, error: &WalError) {
        let disk_full = match error {
            WalError::Io { source, .. } => is_disk_full(source),
            WalError::DiskFull(_) => true,
            _ => false,
        };
        let reason = error.to_string();
        self.failed = Some(Failure {
            reason: reason.clone(),
            disk_full,
            at: Instant::now(),
        });
        *self
            .shared
            .stopped
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Stopped { disk_full, reason });
        let _ = self.cut_unsynced();
    }

    /// Cuts the active segment back to its synced length and syncs that.
    fn cut_unsynced(&mut self) -> io::Result<()> {
        self.file.set_len(self.synced_len)?;
        self.file.seek(SeekFrom::Start(self.synced_len))?;
        self.file.sync_data()?;
        self.len = self.synced_len;
        Ok(())
    }

    /// After a failure: cuts what was not synced (again: the first try may have failed
    /// too) and takes appends again. False, with the failure time reset, when that does
    /// not work; the appends then wait for the next try.
    fn recover(&mut self) -> bool {
        match self.cut_unsynced() {
            Ok(()) => {
                self.failed = None;
                *self
                    .shared
                    .stopped
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = None;
                true
            }
            Err(e) => {
                if let Some(f) = self.failed.as_mut() {
                    f.at = Instant::now();
                    f.disk_full |= is_disk_full(&e);
                }
                false
            }
        }
    }

    fn failure_error(&self) -> WalError {
        self.failed
            .as_ref()
            .map_or(WalError::Closed, Failure::error)
    }

    fn ctx(&self, what: &str) -> String {
        format!("{what} {}", segment_path(&self.dir, self.seq).display())
    }
}

/// `Write::write_all_vectored`, which is not stable yet.
fn write_all_vectored(file: &mut File, mut slices: &mut [IoSlice<'_>]) -> io::Result<()> {
    while !slices.is_empty() {
        match file.write_vectored(slices) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
            Ok(n) => IoSlice::advance_slices(&mut slices, n),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn parts_len(parts: &[Bytes]) -> u64 {
    parts.iter().map(|p| p.len() as u64).sum()
}

fn records_len(records: &[Vec<Bytes>]) -> u64 {
    records.iter().map(|r| parts_len(r)).sum()
}
