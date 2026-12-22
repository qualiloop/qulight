//! Request body reading under limits, decompression, and the response body type.

use std::cell::Cell;
use std::collections::VecDeque;
use std::io::{BufRead, Read};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::task::{Context, Poll};

use bytes::{Bytes, BytesMut};
use http::HeaderMap;
use http_body::{Body, Frame, SizeHint};
use http_body_util::BodyExt;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Largest zstd window accepted (2^23 = 8 MiB, the most zstd uses below its ultra levels).
/// Bounds decoder memory against frames that ask for a huge window.
const ZSTD_WINDOW_LOG_MAX: u32 = 23;
const DECOMPRESS_CHUNK: usize = 64 * 1024;
/// Most a stated decompressed size may exceed the compressed size by and still be used to
/// size the output buffer up front. Deflate tops out at about 1032 to 1, so a false
/// claim never sizes a buffer beyond what a real body of the same compressed size could
/// fill (and every byte of it is reserved from the budget first).
const MAX_RATIO: usize = 1024;

/// Why a body could not be read.
#[derive(Debug)]
pub(crate) enum BodyError {
    /// Over a size limit.
    TooLarge(String),
    /// The in-flight byte budget is used up.
    Busy,
    /// The body took too long to arrive.
    Timeout,
    /// The connection failed while reading.
    Io(String),
    /// The compressed body is damaged.
    Corrupt(String),
}

/// Bytes reserved from the shared in-flight budget for one request; released on drop.
pub(crate) struct Reservation {
    budget: Arc<Semaphore>,
    /// The whole budget. A request that alone would need more can never fit, so it is
    /// refused as too large instead of being told to retry.
    total: usize,
    permit: Option<OwnedSemaphorePermit>,
}

impl Reservation {
    pub(crate) fn new(budget: Arc<Semaphore>, total: usize) -> Self {
        Self {
            budget,
            total,
            permit: None,
        }
    }

    /// Reserves `n` more bytes, or fails without waiting: busy when other requests hold
    /// the budget, too large when this request alone would need more than all of it.
    pub(crate) fn grow(&mut self, n: usize) -> Result<(), BodyError> {
        if n == 0 {
            return Ok(());
        }
        if self.held().saturating_add(n) > self.total {
            return Err(BodyError::TooLarge(format!(
                "request needs more than the max_inflight_bytes budget of {} bytes at once",
                self.total
            )));
        }
        let n = u32::try_from(n).map_err(|_| BodyError::Busy)?;
        let permit = Arc::clone(&self.budget)
            .try_acquire_many_owned(n)
            .map_err(|_| BodyError::Busy)?;
        match &mut self.permit {
            Some(existing) => existing.merge(permit),
            None => self.permit = Some(permit),
        }
        Ok(())
    }

    /// Gives back up to `n` reserved bytes (for data already dropped).
    pub(crate) fn release(&mut self, n: usize) {
        if let Some(permit) = &mut self.permit {
            let n = n.min(permit.num_permits());
            drop(permit.split(n));
        }
    }

    /// Bytes reserved now.
    pub(crate) fn held(&self) -> usize {
        self.permit
            .as_ref()
            .map_or(0, OwnedSemaphorePermit::num_permits)
    }
}

/// A request body as received: the network frames in order, not copied into one buffer.
///
/// A compressed body is kept this way so that each frame can be dropped, and its bytes
/// given back to the in-flight budget, as soon as the decompressor has read it. Then a
/// request holds about `max(compressed, decompressed)` bytes at its peak instead of both
/// sizes added up.
#[derive(Debug, Default)]
pub(crate) struct Chunks {
    parts: VecDeque<Bytes>,
    len: usize,
}

impl Chunks {
    /// A body that is already one buffer.
    pub(crate) fn whole(b: Bytes) -> Self {
        let mut c = Self::default();
        c.push(b);
        c
    }

    fn push(&mut self, b: Bytes) {
        if !b.is_empty() {
            self.len += b.len();
            self.parts.push_back(b);
        }
    }

    /// Bytes in the body.
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// Up to the first `n` bytes, copied.
    pub(crate) fn head(&self, n: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(n.min(self.len));
        for p in &self.parts {
            if out.len() >= n {
                break;
            }
            let take = (n - out.len()).min(p.len());
            out.extend_from_slice(&p[..take]);
        }
        out
    }

    /// The last `n` bytes, copied; `None` when the body is shorter.
    fn tail(&self, n: usize) -> Option<Vec<u8>> {
        if self.len < n {
            return None;
        }
        let mut out = Vec::with_capacity(n);
        for p in self.parts.iter().rev() {
            let take = (n - out.len()).min(p.len());
            let mut piece = p[p.len() - take..].to_vec();
            piece.extend_from_slice(&out);
            out = piece;
            if out.len() == n {
                break;
            }
        }
        Some(out)
    }

    /// Drops the first `n` bytes (a frame header).
    pub(crate) fn advance(&mut self, mut n: usize) {
        while n > 0 {
            let Some(front) = self.parts.front_mut() else {
                return;
            };
            if front.len() <= n {
                n -= front.len();
                self.len -= front.len();
                self.parts.pop_front();
            } else {
                bytes::Buf::advance(front, n);
                self.len -= n;
                n = 0;
            }
        }
    }

    /// The body as one buffer. Free when it came in one frame; otherwise the frames are
    /// copied into one buffer and each is dropped once copied, so the bytes held stay at
    /// about the body size (the new buffer's pages are only touched as they are filled).
    pub(crate) fn into_bytes(mut self) -> Bytes {
        if self.parts.len() <= 1 {
            return self.parts.pop_front().unwrap_or_default();
        }
        let mut buf = Vec::with_capacity(self.len);
        while let Some(p) = self.parts.pop_front() {
            buf.extend_from_slice(&p);
        }
        Bytes::from(buf)
    }
}

/// Reads a body's frames in order and drops each one as soon as it has been read whole,
/// adding its size to `freed` so the caller can give the bytes back to the budget.
struct ChunkReader {
    parts: VecDeque<Bytes>,
    pos: usize,
    freed: Rc<Cell<usize>>,
}

impl ChunkReader {
    fn new(chunks: Chunks, freed: Rc<Cell<usize>>) -> Self {
        Self {
            parts: chunks.parts,
            pos: 0,
            freed,
        }
    }
}

impl Read for ChunkReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let avail = self.fill_buf()?;
        let n = avail.len().min(buf.len());
        buf[..n].copy_from_slice(&avail[..n]);
        self.consume(n);
        Ok(n)
    }
}

impl BufRead for ChunkReader {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        match self.parts.front() {
            Some(front) => Ok(&front[self.pos..]),
            None => Ok(&[]),
        }
    }

    fn consume(&mut self, amt: usize) {
        self.pos += amt;
        if let Some(front) = self.parts.front()
            && self.pos >= front.len()
        {
            self.freed.set(self.freed.get() + front.len());
            self.parts.pop_front();
            self.pos = 0;
        }
    }
}

/// Length of a gRPC message prefix: compressed flag and a 4-byte big-endian length.
const GRPC_PREFIX: usize = 5;

/// Reads a whole body, refusing more than `limit` bytes and reserving every byte read.
///
/// With `keep_frames` the frames are kept apart as they arrive (for a compressed body,
/// see [`Chunks`]); otherwise a body of a declared length is collected into one buffer
/// of that size. With `grpc` the body starts with a gRPC message prefix, whose length is
/// taken as the declared length when the request has none (gRPC clients send no
/// content-length): without it the buffer would grow by doubling, up to twice the body
/// and a copy of it while it grows.
pub(crate) async fn read_limited<B>(
    body: B,
    limit: u64,
    reservation: &mut Reservation,
    keep_frames: bool,
    grpc: bool,
) -> Result<Chunks, BodyError>
where
    B: Body<Data = Bytes> + Unpin,
    B::Error: std::fmt::Display,
{
    let mut body = body;
    let mut frames = Chunks::default();
    let mut buf = BytesMut::new();
    // With a declared length, reserve it at once and collect into one buffer of that size
    // instead of growing (and copying) it frame by frame.
    let mut reserved = 0usize;
    let declared = body.size_hint().exact().is_some();
    if let Some(n) = body.size_hint().exact().filter(|&n| n <= limit) {
        let n = usize::try_from(n).map_err(|_| BodyError::Busy)?;
        reservation.grow(n)?;
        reserved = n;
    }
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|e| BodyError::Io(e.to_string()))?;
        let Ok(data) = frame.into_data() else {
            continue;
        };
        let total = frames.len() + buf.len() + data.len();
        if total as u64 > limit {
            return Err(BodyError::TooLarge(format!(
                "request body is over the {limit} byte limit"
            )));
        }
        if total > reserved {
            reservation.grow(total - reserved)?;
            reserved = total;
        }
        if keep_frames {
            frames.push(data);
            continue;
        }
        if grpc && !declared && buf.is_empty() && data.len() >= GRPC_PREFIX {
            let n = GRPC_PREFIX as u64
                + u64::from(u32::from_be_bytes([data[1], data[2], data[3], data[4]]));
            if n > limit {
                return Err(BodyError::TooLarge(format!(
                    "request body is over the {limit} byte limit"
                )));
            }
            let n = usize::try_from(n).map_err(|_| BodyError::Busy)?;
            if n > reserved {
                reservation.grow(n - reserved)?;
                reserved = n;
            }
        }
        if buf.is_empty() && body.is_end_stream() {
            // A body sent in one piece: keep it without copying.
            return Ok(Chunks::whole(data));
        }
        if buf.capacity() == 0 {
            buf.reserve(reserved);
        }
        buf.extend_from_slice(&data);
    }
    if keep_frames {
        let unused = reserved - frames.len();
        reservation.release(unused);
        return Ok(frames);
    }
    let unused = reserved - buf.len();
    reservation.release(unused);
    Ok(Chunks::whole(buf.freeze()))
}

/// Transport compression of a request body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Compression {
    None,
    Gzip,
    Zstd,
}

impl Compression {
    /// Parses a `Content-Encoding` or `grpc-encoding` value. `None` for an unsupported one.
    pub(crate) fn parse(value: Option<&str>) -> Option<Self> {
        match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            None | Some("" | "identity") => Some(Self::None),
            Some("gzip" | "x-gzip") => Some(Self::Gzip),
            Some("zstd") => Some(Self::Zstd),
            _ => None,
        }
    }
}

/// Removes the transport compression, refusing output over `limit` bytes and reserving
/// every byte produced.
///
/// On entry the reservation holds the body as sent (`input.len()` bytes). Each frame of a
/// compressed body is dropped and released as soon as the decoder has read it, so on
/// return the reservation holds exactly the returned bytes.
pub(crate) fn decompress(
    input: Chunks,
    compression: Compression,
    limit: u64,
    reservation: &mut Reservation,
) -> Result<Bytes, BodyError> {
    let compressed = input.len();
    let freed = Rc::new(Cell::new(0));
    let (out, released) = match compression {
        Compression::None => {
            if compressed as u64 > limit {
                return Err(BodyError::TooLarge(format!(
                    "request body is over the {limit} byte limit"
                )));
            }
            return Ok(input.into_bytes());
        }
        Compression::Gzip => {
            let hint = gzip_size(&input);
            let decoder =
                flate2::bufread::MultiGzDecoder::new(ChunkReader::new(input, Rc::clone(&freed)));
            read_all(
                decoder,
                compressed,
                hint,
                limit,
                reservation,
                "gzip",
                &freed,
            )?
        }
        Compression::Zstd => {
            let hint = zstd::zstd_safe::get_frame_content_size(&input.head(ZSTD_HEADER_MAX))
                .ok()
                .flatten();
            let mut decoder = zstd::stream::read::Decoder::with_buffer(ChunkReader::new(
                input,
                Rc::clone(&freed),
            ))
            .map_err(|e| BodyError::Corrupt(format!("zstd: {e}")))?;
            decoder
                .window_log_max(ZSTD_WINDOW_LOG_MAX)
                .map_err(|e| BodyError::Corrupt(format!("zstd: {e}")))?;
            read_all(
                decoder,
                compressed,
                hint,
                limit,
                reservation,
                "zstd",
                &freed,
            )?
        }
    };
    // The decoder and any frames it did not read are gone by now.
    reservation.release(compressed.saturating_sub(released));
    Ok(out)
}

/// Longest zstd frame header (magic, descriptor, window, dictionary id, content size).
const ZSTD_HEADER_MAX: usize = 18;

/// The size a gzip body says it decompresses to (the ISIZE trailer, modulo 2^32, and of
/// the last member only). A hint, not trusted.
fn gzip_size(input: &Chunks) -> Option<u64> {
    let tail: [u8; 4] = input.tail(4)?.try_into().ok()?;
    Some(u64::from(u32::from_le_bytes(tail)))
}

/// Decompresses straight into one buffer, sized up front from the size the body states
/// (when it states one within `limit`), so a body of any size usually takes a single
/// allocation instead of a chain of growing copies.
///
/// The budget is charged for the part of the buffer in use, a window of at most
/// [`DECOMPRESS_CHUNK`] at a time, not for its whole capacity: pages of a large
/// allocation are only taken from the system once written. Input bytes the decoder has
/// finished with (counted in `freed`) are released as it goes. Returns the body and the
/// input bytes released.
fn read_all(
    mut reader: impl Read,
    compressed: usize,
    hint: Option<u64>,
    limit: u64,
    reservation: &mut Reservation,
    name: &str,
    freed: &Cell<usize>,
) -> Result<(Bytes, usize), BodyError> {
    // One byte over the limit, so a body that is too large shows itself.
    let cap = usize::try_from(limit.saturating_add(1)).unwrap_or(usize::MAX);
    // A claim far beyond any real compression ratio is not taken up front: a tiny body
    // must not make the server allocate a large buffer.
    let believable = compressed.saturating_mul(MAX_RATIO).max(DECOMPRESS_CHUNK);
    let first = hint
        .and_then(|h| usize::try_from(h).ok())
        .filter(|&h| h < believable)
        // One byte more than claimed, so the end of the body is seen without a regrow.
        .map_or(
            compressed.saturating_mul(8).clamp(1024, DECOMPRESS_CHUNK),
            |h| h + 1,
        )
        .min(cap);
    let mut out: Vec<u8> = Vec::with_capacity(first);
    let mut filled = 0;
    let mut released = 0;
    loop {
        if filled == out.len() {
            if out.len() >= cap {
                return Err(BodyError::TooLarge(format!(
                    "decompressed request body is over the {limit} byte limit"
                )));
            }
            if out.len() == out.capacity() {
                // Full: double it. The old buffer is held while it is copied.
                let more = out.len().max(DECOMPRESS_CHUNK).min(cap - out.len());
                reservation.grow(out.len())?;
                out.reserve_exact(more);
                reservation.release(out.len());
            }
            let window = DECOMPRESS_CHUNK
                .min(out.capacity() - out.len())
                .min(cap - out.len());
            reservation.grow(window)?;
            out.resize(out.len() + window, 0);
        }
        let read = reader.read(&mut out[filled..]);
        // Input frames the decoder has finished with are gone: give their bytes back.
        let f = freed.replace(0);
        reservation.release(f);
        released += f;
        let n = match read {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                return Err(BodyError::Corrupt(format!(
                    "{name} body could not be decompressed: {e}"
                )));
            }
        };
        filled += n;
    }
    drop(reader);
    if filled as u64 > limit {
        return Err(BodyError::TooLarge(format!(
            "decompressed request body is over the {limit} byte limit"
        )));
    }
    let spare = out.len() - filled;
    out.truncate(filled);
    reservation.release(spare);
    if out.capacity() - filled > filled / 8 {
        // Grown by doubling, or sized on a claim that was false: give the unused part
        // back rather than hold it until the log has the body.
        out.shrink_to_fit();
    }
    Ok((Bytes::from(out), released))
}

/// Response body: at most one data frame, then optional trailers (for gRPC); or a stream
/// of data frames (query API exports).
#[derive(Debug, Default)]
pub(crate) struct RespBody {
    data: Option<Bytes>,
    trailers: Option<HeaderMap>,
    stream: Option<qulight_api::Stream>,
}

impl RespBody {
    pub(crate) fn empty() -> Self {
        Self::default()
    }

    pub(crate) fn data(data: impl Into<Bytes>) -> Self {
        let data = data.into();
        Self {
            data: (!data.is_empty()).then_some(data),
            trailers: None,
            stream: None,
        }
    }

    /// Data frames as they arrive on `rx`. A stream that stops before its end gives an
    /// error, so hyper aborts the response instead of ending it cleanly.
    pub(crate) fn stream(rx: qulight_api::Stream) -> Self {
        Self {
            data: None,
            trailers: None,
            stream: Some(rx),
        }
    }

    pub(crate) fn with_trailers(data: impl Into<Bytes>, trailers: HeaderMap) -> Self {
        Self {
            data: Some(data.into()),
            trailers: Some(trailers),
            stream: None,
        }
    }
}

impl Body for RespBody {
    type Data = Bytes;
    type Error = qulight_api::Cut;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, qulight_api::Cut>>> {
        let this = self.get_mut();
        if let Some(rx) = &mut this.stream {
            return match rx.poll_next(cx) {
                Poll::Ready(Some(Ok(b))) => Poll::Ready(Some(Ok(Frame::data(b)))),
                Poll::Ready(Some(Err(e))) => {
                    this.stream = None;
                    Poll::Ready(Some(Err(e)))
                }
                Poll::Ready(None) => {
                    this.stream = None;
                    Poll::Ready(None)
                }
                Poll::Pending => Poll::Pending,
            };
        }
        if let Some(data) = this.data.take() {
            return Poll::Ready(Some(Ok(Frame::data(data))));
        }
        if let Some(trailers) = this.trailers.take() {
            return Poll::Ready(Some(Ok(Frame::trailers(trailers))));
        }
        Poll::Ready(None)
    }

    fn is_end_stream(&self) -> bool {
        self.data.is_none() && self.trailers.is_none() && self.stream.is_none()
    }

    fn size_hint(&self) -> SizeHint {
        if self.stream.is_some() {
            return SizeHint::default();
        }
        match (&self.data, &self.trailers) {
            (Some(d), None) => SizeHint::with_exact(d.len() as u64),
            (None, None) => SizeHint::with_exact(0),
            _ => SizeHint::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code fails loudly")]
    use super::*;
    use std::io::Write;

    fn reservation(bytes: usize) -> (Arc<Semaphore>, Reservation) {
        let budget = Arc::new(Semaphore::new(bytes));
        (Arc::clone(&budget), Reservation::new(budget, bytes))
    }

    fn gzip(data: &[u8]) -> Bytes {
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        enc.write_all(data).unwrap();
        Bytes::from(enc.finish().unwrap())
    }

    /// A body as received in frames of `frame` bytes, reserved like `read_limited` does.
    fn received(body: &Bytes, frame: usize, res: &mut Reservation) -> Chunks {
        res.grow(body.len()).unwrap();
        let mut c = Chunks::default();
        for start in (0..body.len()).step_by(frame) {
            c.push(body.slice(start..(start + frame).min(body.len())));
        }
        c
    }

    /// Text that gzip only shrinks to a bit over half.
    fn noise(n: usize) -> Vec<u8> {
        let mut x: u64 = 7;
        (0..n)
            .map(|_| {
                x = x
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                b"0123456789abcdef"[usize::try_from(x >> 60).unwrap()]
            })
            .collect()
    }

    #[test]
    fn gzip_and_zstd_round_trip() {
        let data = b"hello otlp ".repeat(1000);
        let (budget, mut res) = reservation(1 << 20);
        let input = received(&gzip(&data), 100, &mut res);
        let out = decompress(input, Compression::Gzip, 1 << 20, &mut res).unwrap();
        assert_eq!(&out[..], &data[..]);
        let z = Bytes::from(zstd::encode_all(&data[..], 3).unwrap());
        let input = received(&z, 7, &mut res);
        let out = decompress(input, Compression::Zstd, 1 << 20, &mut res).unwrap();
        assert_eq!(&out[..], &data[..]);
        // Only the two output bodies are still reserved: every input byte was released.
        assert_eq!((1 << 20) - budget.available_permits(), 2 * data.len());
        drop(res);
        assert_eq!(budget.available_permits(), 1 << 20);

        // A stated size is used to size the buffer once; a false one is trimmed back.
        let z = zstd::bulk::compress(&data[..], 3).unwrap();
        let hint = zstd::zstd_safe::get_frame_content_size(&z).unwrap();
        assert_eq!(hint, Some(data.len() as u64));
        let freed = Cell::new(0);
        let (budget, mut res) = reservation(1 << 20);
        let (out, _) = read_all(
            &data[..],
            data.len(),
            hint,
            1 << 20,
            &mut res,
            "test",
            &freed,
        )
        .unwrap();
        assert_eq!(&out[..], &data[..]);
        assert_eq!((1 << 20) - budget.available_permits(), data.len());
        drop(res);
        let lie = Some(4 * data.len() as u64);
        let (budget, mut res) = reservation(1 << 20);
        let (out, _) = read_all(
            &data[..],
            data.len(),
            lie,
            1 << 20,
            &mut res,
            "test",
            &freed,
        )
        .unwrap();
        assert_eq!(&out[..], &data[..]);
        assert_eq!((1 << 20) - budget.available_permits(), data.len());
        drop(res);
        assert_eq!(budget.available_permits(), 1 << 20);
    }

    #[test]
    fn compressed_and_decoded_sizes_need_not_fit_the_budget_together() {
        // 400 KB that gzip shrinks to about 220 KB: 620 KB together, over a 512 KiB
        // budget that each fits alone. The input is dropped as it is read.
        let data = noise(400_000);
        let gz = gzip(&data);
        let total = 512 << 10;
        assert!(gz.len() < total && data.len() < total);
        assert!(gz.len() + data.len() > total, "{}", gz.len());
        let (budget, mut res) = reservation(total);
        let input = received(&gz, 16 << 10, &mut res);
        let out = decompress(input, Compression::Gzip, total as u64, &mut res).unwrap();
        assert_eq!(&out[..], &data[..]);
        assert_eq!(total - budget.available_permits(), data.len());
        // Arriving in one frame, it cannot be dropped as it is read: then it does not fit.
        let (_b, mut res) = reservation(total);
        let input = received(&gz, gz.len(), &mut res);
        let err = decompress(input, Compression::Gzip, total as u64, &mut res).unwrap_err();
        assert!(matches!(err, BodyError::TooLarge(_)), "{err:?}");
    }

    #[test]
    fn decompression_bomb_stops_at_the_limit() {
        let bomb = gzip(&vec![0u8; 10 << 20]);
        assert!(bomb.len() < 64 * 1024);
        let (_b, mut res) = reservation(64 << 20);
        let input = received(&bomb, 1 << 10, &mut res);
        let err = decompress(input, Compression::Gzip, 1 << 20, &mut res).unwrap_err();
        assert!(matches!(err, BodyError::TooLarge(_)));
    }

    #[test]
    fn budget_used_by_others_is_busy_and_too_much_alone_is_too_large() {
        let gz = gzip(&noise(100_000));
        let (budget, mut other) = reservation(256 << 10);
        other.grow(200 << 10).unwrap();
        let mut res = Reservation::new(Arc::clone(&budget), 256 << 10);
        let input = received(&gz, 4096, &mut res);
        let err = decompress(input, Compression::Gzip, 1 << 20, &mut res).unwrap_err();
        assert!(matches!(err, BodyError::Busy), "{err:?}");
        drop((other, res));
        let (_b, mut res) = reservation(100);
        let err = res.grow(101).unwrap_err();
        assert!(matches!(err, BodyError::TooLarge(_)));
    }

    #[test]
    fn chunks_head_tail_advance_and_join() {
        let (_b, mut res) = reservation(1 << 10);
        let mut c = received(&Bytes::from_static(b"0123456789"), 3, &mut res);
        assert_eq!(c.head(4), b"0123");
        assert_eq!(c.tail(5).unwrap(), b"56789");
        assert!(c.tail(11).is_none());
        c.advance(4);
        assert_eq!(c.len(), 6);
        assert_eq!(&c.into_bytes()[..], b"456789");
    }

    #[test]
    fn corrupt_input_is_reported() {
        let (_b, mut res) = reservation(1 << 20);
        let err = decompress(
            Chunks::whole(Bytes::from_static(b"\x1f\x8b\x08\x00garbage")),
            Compression::Gzip,
            1 << 20,
            &mut res,
        )
        .unwrap_err();
        assert!(matches!(err, BodyError::Corrupt(_)));
        let err = decompress(
            Chunks::whole(Bytes::from_static(b"nope")),
            Compression::Zstd,
            1 << 20,
            &mut res,
        )
        .unwrap_err();
        assert!(matches!(err, BodyError::Corrupt(_)));
    }

    #[test]
    fn encodings() {
        assert_eq!(Compression::parse(None), Some(Compression::None));
        assert_eq!(
            Compression::parse(Some("identity")),
            Some(Compression::None)
        );
        assert_eq!(Compression::parse(Some("GZIP")), Some(Compression::Gzip));
        assert_eq!(Compression::parse(Some("zstd")), Some(Compression::Zstd));
        assert_eq!(Compression::parse(Some("br")), None);
    }

    /// A gRPC body without a declared length is read into one buffer of the size its
    /// prefix gives, not grown by doubling.
    #[tokio::test]
    async fn a_grpc_body_is_read_into_a_buffer_of_its_message_size() {
        let msg = noise(100_000);
        let mut framed = vec![0u8];
        framed.extend_from_slice(&u32::try_from(msg.len()).unwrap().to_be_bytes());
        framed.extend_from_slice(&msg);
        let framed = Bytes::from(framed);
        for grpc in [false, true] {
            let (tx, rx) = tokio::sync::mpsc::channel(64);
            for start in (0..framed.len()).step_by(16_384) {
                tx.send(framed.slice(start..(start + 16_384).min(framed.len())))
                    .await
                    .unwrap();
            }
            drop(tx);
            let (budget, mut res) = reservation(1 << 20);
            let got = read_limited(
                RespBody::stream(qulight_api::Stream::new(rx)),
                1 << 20,
                &mut res,
                false,
                grpc,
            )
            .await
            .unwrap();
            assert_eq!(got.len(), framed.len());
            assert_eq!(res.held(), framed.len());
            assert_eq!(budget.available_permits(), (1 << 20) - framed.len());
            assert_eq!(got.parts.len(), 1);
            assert_eq!(got.parts.front().unwrap()[..], framed[..]);
        }
        // A prefix that names more than the limit is refused at once.
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        let mut big = vec![0u8];
        big.extend_from_slice(&u32::MAX.to_be_bytes());
        big.extend_from_slice(b"abc");
        tx.send(Bytes::from(big)).await.unwrap();
        tx.send(Bytes::from_static(b"more")).await.unwrap();
        drop(tx);
        let (_budget, mut res) = reservation(1 << 20);
        let e = read_limited(
            RespBody::stream(qulight_api::Stream::new(rx)),
            1 << 20,
            &mut res,
            false,
            true,
        )
        .await;
        assert!(matches!(e, Err(BodyError::TooLarge(_))), "{e:?}");
    }
}
