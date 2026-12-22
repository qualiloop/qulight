//! Segment files: one per flush (a part) or per sealed day, per project.
//!
//! ```text
//! header     8 bytes  "PLSEG\0\0\x01"
//! hashes     16 bytes per content item, in ordinal order (to rebuild dedup on restart)
//! blocks     content items, zstd frames (sealed: per-project dictionary)
//! groups     span rows, column by column, zstd frames
//! index      block and group directories, with a fuse filter on trace ids and one on
//!            session ids per row group
//! summary    kind, project, day, sequence, merged inputs, dictionary id, item ordinal
//!            range, fuse filters on every trace and session id in the file, and the
//!            content hash algorithm id (absent in files written before it was added:
//!            those are BLAKE3-128)
//! trailer    40 bytes: summary offset u64, length u32, CRC u32, index offset u64,
//!            length u32, CRC u32, "PLSEGEND"
//! ```
//!
//! Every block and group carries a CRC-32 in the index, the index and summary carry one
//! in the trailer, so damage is found on read instead of returning wrong data. Files are
//! written under a temporary name, synced, then renamed: a file with its final name is
//! always complete.
//!
//! The content hash algorithm id says how the hash list was made, so the hash can be
//! replaced by a new id later without rewriting old files. A reader refuses ids it does not
//! know instead of mixing hashes from two algorithms in one dedup set.

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, PoisonError, RwLock};

use crate::codec::{Reader, put_var, unzigzag, zigzag};
use crate::error::{Error, Result};
use crate::fault::Faults;
use crate::filter::{KeyFilter, session_key, trace_key};
use crate::handles::Handle;
use crate::record::{HASH_ALG_BLAKE3_128, HASH_LEN, Hash};
use crate::remote::Remote;
use crate::rows::{self, Row};
use crate::textidx::{Flavor, TextIndexWriter};

const MAGIC: [u8; 8] = *b"PLSEG\0\0\x01";
const END_MAGIC: [u8; 8] = *b"PLSEGEND";
const TRAILER_LEN: u64 = 40;
/// Content item kinds.
pub(crate) const ITEM_BODY: u8 = 0;
/// A chunk of a body over the chunking threshold.
pub(crate) const ITEM_CHUNK: u8 = 1;
/// A body stored as chunks: varint count, then the chunk ordinals.
pub(crate) const ITEM_CHUNKED: u8 = 2;
/// Upper bound for counts read from an index.
const MAX_ENTRIES: usize = 1 << 26;

/// Part (one flush of the write buffer) or sealed (a whole day, recompressed).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Kind {
    /// Written by a flush; `seq` is the flush sequence number.
    Part,
    /// Written by sealing a day; `seq` is the generation.
    Sealed,
}

impl Kind {
    pub(crate) fn code(self) -> u8 {
        match self {
            Self::Part => 0,
            Self::Sealed => 1,
        }
    }

    pub(crate) fn from_code(c: u8) -> Result<Self> {
        match c {
            0 => Ok(Self::Part),
            1 => Ok(Self::Sealed),
            _ => Err(Error::Corrupt(format!("unknown segment kind {c}"))),
        }
    }

    /// File name of a segment of this kind.
    pub(crate) fn file_name(self, seq: u64) -> String {
        match self {
            Self::Part => format!("part-{seq:016}.pls"),
            Self::Sealed => format!("seal-{seq:08}.pls"),
        }
    }

    /// Parses a segment file name.
    pub(crate) fn parse_name(name: &str) -> Option<(Self, u64)> {
        let stem = name.strip_suffix(".pls")?;
        let (kind, num) = if let Some(n) = stem.strip_prefix("part-") {
            (Self::Part, n)
        } else {
            (Self::Sealed, stem.strip_prefix("seal-")?)
        };
        if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        Some((kind, num.parse().ok()?))
    }
}

/// What a segment holds, read when it is opened and kept in memory.
#[derive(Debug, Clone)]
pub(crate) struct Summary {
    pub(crate) kind: Kind,
    pub(crate) project: i64,
    pub(crate) day: u32,
    pub(crate) seq: u64,
    /// Files this one replaces (sealed only).
    pub(crate) inputs: Vec<(Kind, u64)>,
    /// Dictionary id of the content blocks, 0 for none.
    pub(crate) dict: u32,
    /// First content item ordinal held here.
    pub(crate) first_ord: u32,
    /// Number of content items held here.
    pub(crate) items: u32,
    /// Fuse filters on every trace and session id in the file, read on first use (a
    /// store with thousands of files starts without reading them).
    filters: OnceLock<Arc<(KeyFilter, KeyFilter)>>,
    /// Where this summary is in the file (to read the filters later).
    self_off: u64,
    self_len: u32,
    self_crc: u32,
    hashes_off: u64,
    hashes_crc: u32,
    index_off: u64,
    index_len: u32,
    index_crc: u32,
}

impl Summary {
    /// End of the ordinal range held here.
    pub(crate) fn end_ord(&self) -> u32 {
        self.first_ord + self.items
    }
}

/// A content block's place in the file.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BlockRef {
    off: u64,
    zlen: u32,
    raw: u32,
    /// First ordinal in the block.
    pub(crate) first: u32,
    crc: u32,
}

impl BlockRef {
    /// Size before compression.
    pub(crate) fn raw_len(&self) -> u32 {
        self.raw
    }
}

/// A row group's place in the file and its filters.
#[derive(Debug, Clone)]
pub(crate) struct GroupRef {
    off: u64,
    zlen: u32,
    raw: u32,
    crc: u32,
    pub(crate) traces: KeyFilter,
    pub(crate) sessions: KeyFilter,
}

/// Block and group directories, read on demand.
#[derive(Debug, Clone, Default)]
pub(crate) struct Index {
    pub(crate) blocks: Vec<BlockRef>,
    pub(crate) groups: Vec<GroupRef>,
}

/// Where a segment's bytes are.
pub(crate) enum Source {
    /// A whole local file.
    Local(Handle),
    /// Tiered: the object is remote; the local stub holds its tail (index, summary and
    /// trailer) from `tail_off` on, starting at `stub_off` in the stub file.
    Tiered {
        stub: Handle,
        stub_off: u64,
        tail_off: u64,
        key: String,
        remote: Option<Arc<dyn Remote>>,
    },
}

impl std::fmt::Debug for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Local(_) => f.write_str("Local"),
            Self::Tiered { key, .. } => write!(f, "Tiered({key})"),
        }
    }
}

/// An open segment.
#[derive(Debug)]
pub(crate) struct Segment {
    /// The local file: the segment itself, or its stub when tiered.
    pub(crate) path: PathBuf,
    src: Source,
    pub(crate) summary: Summary,
    /// Size of the whole segment (local or remote).
    pub(crate) size: u64,
    /// Bytes on local disk (the stub's size when tiered).
    pub(crate) local_size: u64,
    /// Traces deleted but still in this file until its day is written again (see
    /// `engine::delete`): their rows are left out of every read. `None` for most files.
    gone: RwLock<Option<Arc<Gone>>>,
}

/// Trace ids whose rows a file no longer gives out: one sorted list per delete that
/// covers the file.
#[derive(Debug, Default)]
pub(crate) struct Gone(pub(crate) Vec<Arc<Vec<[u8; 16]>>>);

impl Gone {
    /// Whether rows of trace `t` are deleted.
    pub(crate) fn has(&self, t: &[u8; 16]) -> bool {
        self.0.iter().any(|ids| ids.binary_search(t).is_ok())
    }
}

fn crc(b: &[u8]) -> u32 {
    crc32fast::hash(b)
}

/// Reads the content hash algorithm id at the end of a summary. It was added after the
/// first files were written; those end before it and are BLAKE3-128.
fn read_hash_alg(r: &mut Reader<'_>) -> std::result::Result<u8, String> {
    let id = if r.is_empty() {
        HASH_ALG_BLAKE3_128
    } else {
        r.byte().map_err(|e| e.to_string())?
    };
    if id == HASH_ALG_BLAKE3_128 {
        Ok(id)
    } else {
        Err(format!(
            "content hash algorithm {id} is not known to this version of qulight"
        ))
    }
}

fn ioe(path: &Path, what: &str) -> impl FnOnce(std::io::Error) -> Error {
    let ctx = format!("{what} {}", path.display());
    move |e| Error::io(ctx, e)
}

#[cfg(unix)]
pub(crate) fn read_at(f: &File, buf: &mut [u8], off: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(f, buf, off)
}

#[cfg(windows)]
pub(crate) fn read_at(f: &File, mut buf: &mut [u8], mut off: u64) -> std::io::Result<()> {
    while !buf.is_empty() {
        match std::os::windows::fs::FileExt::seek_read(f, buf, off) {
            Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                buf = &mut buf[n..];
                off += n as u64;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

impl Segment {
    /// Opens a segment and checks its trailer and summary.
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let file = File::open(path).map_err(ioe(path, "opening"))?;
        let size = file.metadata().map_err(ioe(path, "reading size of"))?.len();
        if size < MAGIC.len() as u64 + TRAILER_LEN {
            return Err(Error::Corrupt(format!("{}: too short", path.display())));
        }
        let mut head = [0u8; 8];
        read_at(&file, &mut head, 0).map_err(ioe(path, "reading"))?;
        if head != MAGIC {
            return Err(Error::Corrupt(format!("{}: bad magic", path.display())));
        }
        Self::from_source(path, Source::Local(Handle::new(file)), size, size)
    }

    /// Opens a tiered segment from its stub: `size` is the remote object's size and the
    /// stub holds the object's bytes from `tail_off` on, starting at `stub_off`.
    pub(crate) fn open_tiered(
        path: &Path,
        stub_off: u64,
        size: u64,
        tail_off: u64,
        key: String,
        remote: Option<Arc<dyn Remote>>,
    ) -> Result<Self> {
        let stub = File::open(path).map_err(ioe(path, "opening"))?;
        let local = stub.metadata().map_err(ioe(path, "reading size of"))?.len();
        if tail_off > size || size - tail_off < TRAILER_LEN || stub_off + (size - tail_off) > local
        {
            return Err(Error::Corrupt(format!(
                "{}: stub does not fit its object",
                path.display()
            )));
        }
        let src = Source::Tiered {
            stub: Handle::new(stub),
            stub_off,
            tail_off,
            key,
            remote,
        };
        Self::from_source(path, src, size, local)
    }

    /// Byte offset where the footer (index, summary, trailer) starts: what a stub keeps.
    pub(crate) fn footer_offset(&self) -> u64 {
        self.summary.index_off
    }

    /// The remote object key when tiered.
    pub(crate) fn remote_key(&self) -> Option<&str> {
        match &self.src {
            Source::Local(_) => None,
            Source::Tiered { key, .. } => Some(key),
        }
    }

    fn read_src(src: &Source, path: &Path, buf: &mut [u8], off: u64) -> Result<()> {
        match src {
            Source::Local(h) => {
                let f = h.file(path).map_err(ioe(path, "opening"))?;
                read_at(&f, buf, off).map_err(ioe(path, "reading"))
            }
            Source::Tiered {
                stub,
                stub_off,
                tail_off,
                key,
                remote,
            } => {
                if off >= *tail_off {
                    let f = stub.file(path).map_err(ioe(path, "opening"))?;
                    return read_at(&f, buf, off - tail_off + stub_off)
                        .map_err(ioe(path, "reading"));
                }
                if off + buf.len() as u64 > *tail_off {
                    return Err(Error::Corrupt(format!(
                        "{}: read spans the stub edge",
                        path.display()
                    )));
                }
                let r = remote.as_ref().ok_or_else(|| {
                    Error::Remote(format!(
                        "{} is in remote storage ({key}) but no remote storage is set up",
                        path.display()
                    ))
                })?;
                let b = r.read(key, off, buf.len())?;
                if b.len() != buf.len() {
                    return Err(Error::Remote(format!("{key}: short read")));
                }
                buf.copy_from_slice(&b);
                Ok(())
            }
        }
    }

    fn from_source(path: &Path, src: Source, size: u64, local_size: u64) -> Result<Self> {
        let bad = |what: &str| Error::Corrupt(format!("{}: {what}", path.display()));
        let mut t = [0u8; 40];
        Self::read_src(&src, path, &mut t, size - TRAILER_LEN)?;
        if t[32..] != END_MAGIC {
            return Err(bad("bad magic"));
        }
        let mut r = Reader::new(&t, "trailer");
        let s_off = u64::from_le_bytes(r.array()?);
        let s_len = u32::from_le_bytes(r.array()?);
        let s_crc = u32::from_le_bytes(r.array()?);
        let i_off = u64::from_le_bytes(r.array()?);
        let i_len = u32::from_le_bytes(r.array()?);
        let i_crc = u32::from_le_bytes(r.array()?);
        if s_off.checked_add(u64::from(s_len)) != Some(size - TRAILER_LEN)
            || i_off.checked_add(u64::from(i_len)) != Some(s_off)
        {
            return Err(bad("trailer offsets out of range"));
        }
        let mut s = vec![0u8; s_len as usize];
        Self::read_src(&src, path, &mut s, s_off)?;
        if crc(&s) != s_crc {
            return Err(bad("summary CRC does not match"));
        }
        let mut r = Reader::new(&s, "segment summary");
        let kind = Kind::from_code(r.byte()?)?;
        let project = unzigzag(r.var()?);
        let day = r.u32()?;
        let seq = r.var()?;
        let n = r.len(MAX_ENTRIES)?;
        let mut inputs = Vec::with_capacity(n);
        for _ in 0..n {
            inputs.push((Kind::from_code(r.byte()?)?, r.var()?));
        }
        let dict = r.u32()?;
        let first_ord = r.u32()?;
        let items = r.u32()?;
        let _rows = r.var()?;
        let hashes_off = r.var()?;
        let hashes_crc = u32::from_le_bytes(r.array()?);
        KeyFilter::skip(&mut r)?;
        KeyFilter::skip(&mut r)?;
        read_hash_alg(&mut r).map_err(|e| bad(&e))?;
        if first_ord.checked_add(items).is_none()
            || hashes_off
                .checked_add(u64::from(items) * HASH_LEN as u64)
                .is_none_or(|end| end > i_off)
        {
            return Err(bad("item range out of bounds"));
        }
        Ok(Self {
            path: path.to_path_buf(),
            src,
            size,
            local_size,
            gone: RwLock::new(None),
            summary: Summary {
                kind,
                project,
                day,
                seq,
                inputs,
                dict,
                first_ord,
                items,
                filters: OnceLock::new(),
                self_off: s_off,
                self_len: s_len,
                self_crc: s_crc,
                hashes_off,
                hashes_crc,
                index_off: i_off,
                index_len: i_len,
                index_crc: i_crc,
            },
        })
    }

    fn filters(&self) -> &(KeyFilter, KeyFilter) {
        self.summary.filters.get_or_init(|| {
            // A file that cannot be read now may hold anything: lookups then read it and
            // report the error.
            Arc::new(
                self.load_filters()
                    .unwrap_or((KeyFilter::All, KeyFilter::All)),
            )
        })
    }

    fn load_filters(&self) -> Result<(KeyFilter, KeyFilter)> {
        let s = &self.summary;
        let b = self.read(s.self_off, s.self_len as usize)?;
        if crc(&b) != s.self_crc {
            return Err(self.bad("summary CRC does not match"));
        }
        let mut r = Reader::new(&b, "segment summary");
        r.byte()?;
        r.var()?;
        r.u32()?;
        r.var()?;
        let n = r.len(MAX_ENTRIES)?;
        for _ in 0..n {
            r.byte()?;
            r.var()?;
        }
        r.u32()?;
        r.u32()?;
        r.u32()?;
        r.var()?;
        r.var()?;
        r.array::<4>()?;
        Ok((KeyFilter::decode(&mut r)?, KeyFilter::decode(&mut r)?))
    }

    /// The fuse filter on every trace id in the file.
    pub(crate) fn traces(&self) -> &KeyFilter {
        &self.filters().0
    }

    /// The fuse filter on every session id in the file.
    pub(crate) fn sessions(&self) -> &KeyFilter {
        &self.filters().1
    }

    /// Bytes of the filters held in memory (0 when not read yet).
    pub(crate) fn filter_bytes(&self) -> usize {
        self.summary
            .filters
            .get()
            .map_or(0, |f| f.0.heap_bytes() + f.1.heap_bytes())
    }

    pub(crate) fn read(&self, off: u64, len: usize) -> Result<Vec<u8>> {
        let mut b = vec![0u8; len];
        Self::read_src(&self.src, &self.path, &mut b, off)?;
        Ok(b)
    }

    fn bad(&self, what: &str) -> Error {
        Error::Corrupt(format!("{}: {what}", self.path.display()))
    }

    /// The content hashes, in ordinal order.
    pub(crate) fn hashes(&self) -> Result<Vec<Hash>> {
        let s = &self.summary;
        let b = self.read(s.hashes_off, s.items as usize * HASH_LEN)?;
        if crc(&b) != s.hashes_crc {
            return Err(self.bad("hash list CRC does not match"));
        }
        Ok(b.as_chunks::<HASH_LEN>().0.to_vec())
    }

    /// Reads the block and group directories.
    pub(crate) fn index(&self) -> Result<Index> {
        let s = &self.summary;
        let b = self.read(s.index_off, s.index_len as usize)?;
        if crc(&b) != s.index_crc {
            return Err(self.bad("index CRC does not match"));
        }
        let mut r = Reader::new(&b, "segment index");
        let nb = r.len(MAX_ENTRIES)?;
        let mut blocks = Vec::with_capacity(nb);
        let mut off = MAGIC.len() as u64 + u64::from(s.items) * HASH_LEN as u64;
        let mut first = s.first_ord;
        for _ in 0..nb {
            let zlen = r.u32()?;
            let raw = r.u32()?;
            let n = r.u32()?;
            let crc = u32::from_le_bytes(r.array()?);
            blocks.push(BlockRef {
                off,
                zlen,
                raw,
                first,
                crc,
            });
            off += u64::from(zlen);
            first = first
                .checked_add(n)
                .ok_or_else(|| self.bad("block ordinals"))?;
        }
        if first != s.end_ord() {
            return Err(self.bad("blocks do not cover the item range"));
        }
        let ng = r.len(MAX_ENTRIES)?;
        let mut groups = Vec::with_capacity(ng);
        for _ in 0..ng {
            let zlen = r.u32()?;
            let raw = r.u32()?;
            let crc = u32::from_le_bytes(r.array()?);
            let traces = KeyFilter::decode(&mut r)?;
            let sessions = KeyFilter::decode(&mut r)?;
            groups.push(GroupRef {
                off,
                zlen,
                raw,
                crc,
                traces,
                sessions,
            });
            off += u64::from(zlen);
        }
        if off != s.index_off {
            return Err(self.bad("directories do not match the file layout"));
        }
        Ok(Index { blocks, groups })
    }

    fn frame(&self, off: u64, zlen: u32, want_crc: u32) -> Result<Vec<u8>> {
        let z = self.read(off, zlen as usize)?;
        if crc(&z) != want_crc {
            return Err(self.bad("block CRC does not match"));
        }
        Ok(z)
    }

    /// Decompresses a content block: `(kind, body)` per item.
    pub(crate) fn block(
        &self,
        b: &BlockRef,
        dict: Option<&zstd::dict::DecoderDictionary<'static>>,
    ) -> Result<Vec<u8>> {
        let z = self.frame(b.off, b.zlen, b.crc)?;
        let raw = match dict {
            Some(d) => zstd::bulk::Decompressor::with_prepared_dictionary(d)
                .and_then(|mut dc| dc.decompress(&z, b.raw as usize)),
            None => zstd::bulk::decompress(&z, b.raw as usize),
        }
        .map_err(|e| self.bad(&format!("content block does not decompress: {e}")))?;
        if raw.len() != b.raw as usize {
            return Err(self.bad("content block size"));
        }
        Ok(raw)
    }

    /// The (trace id, span id) of every row of a group (see [`rows::keys`]), deleted
    /// traces left out.
    pub(crate) fn group_keys(&self, g: &GroupRef) -> Result<Vec<([u8; 16], [u8; 8])>> {
        let z = self.frame(g.off, g.zlen, g.crc)?;
        let raw = zstd::bulk::decompress(&z, g.raw as usize)
            .map_err(|e| self.bad(&format!("row group does not decompress: {e}")))?;
        let mut keys = rows::keys(&raw)?;
        if let Some(gone) = self.gone() {
            keys.retain(|(t, _)| !gone.has(t));
        }
        Ok(keys)
    }

    fn group_bytes(&self, g: &GroupRef) -> Result<Vec<u8>> {
        let z = self.frame(g.off, g.zlen, g.crc)?;
        zstd::bulk::decompress(&z, g.raw as usize)
            .map_err(|e| self.bad(&format!("row group does not decompress: {e}")))
    }

    /// Adds traces that reference any matching item, excluding deleted traces.
    pub(crate) fn content_hits(
        &self,
        g: &GroupRef,
        wanted: &std::collections::HashSet<u32>,
        hits: &mut std::collections::HashSet<[u8; 16]>,
    ) -> Result<()> {
        let gone = self.gone();
        rows::content_hits(&self.group_bytes(g)?, wanted, &mut |tid| {
            if !gone.as_ref().is_some_and(|del| del.has(&tid)) {
                hits.insert(tid);
            }
        })
    }

    /// Reads a row group and returns the rows `keep` selects. Rows of deleted traces
    /// (see [`Segment::set_gone`]) are never returned.
    pub(crate) fn group(
        &self,
        g: &GroupRef,
        keep: &dyn Fn(&[u8; 16], &str) -> bool,
    ) -> Result<Vec<Row>> {
        let raw = self.group_bytes(g)?;
        match self.gone() {
            None => rows::decode(&raw, keep),
            Some(gone) => rows::decode(&raw, &|t, s| !gone.has(t) && keep(t, s)),
        }
    }

    /// The traces deleted from this file but still in it, if any.
    pub(crate) fn gone(&self) -> Option<Arc<Gone>> {
        self.gone
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Sets the traces whose rows reads leave out (`None`: none).
    pub(crate) fn set_gone(&self, gone: Option<Arc<Gone>>) {
        *self.gone.write().unwrap_or_else(PoisonError::into_inner) = gone;
    }
}

/// Splits a decompressed block into `(kind, body)` items.
pub(crate) fn block_items(raw: &[u8]) -> Result<Vec<(u8, &[u8])>> {
    let mut r = Reader::new(raw, "content block");
    let n = r.len(raw.len())?;
    let mut meta = Vec::with_capacity(n);
    for _ in 0..n {
        let kind = r.byte()?;
        meta.push((kind, r.len(raw.len())?));
    }
    let mut out = Vec::with_capacity(n);
    for (kind, len) in meta {
        out.push((kind, r.take(len)?));
    }
    if !r.is_empty() {
        return Err(Error::Corrupt("content block: trailing bytes".to_owned()));
    }
    Ok(out)
}

/// Settings of one segment write.
#[derive(Debug, Clone)]
pub(crate) struct WriteOptions {
    pub(crate) kind: Kind,
    pub(crate) project: i64,
    pub(crate) day: u32,
    pub(crate) seq: u64,
    pub(crate) inputs: Vec<(Kind, u64)>,
    pub(crate) level: i32,
    /// Dictionary id and bytes for content blocks.
    pub(crate) dict: Option<(u32, Arc<Vec<u8>>)>,
    pub(crate) first_ord: u32,
    pub(crate) block_bytes: usize,
    pub(crate) group_bytes: usize,
    pub(crate) group_rows: usize,
    /// Explicit zstd window log, to bound compressor memory (0: zstd's choice).
    pub(crate) window_log: u32,
    /// Write the text search index and the word index next to the file (see
    /// [`crate::textidx`]).
    pub(crate) text_index: bool,
}

/// Writes a segment: [`SegmentWriter::hashes`], then every item, then every row, then
/// [`SegmentWriter::finish`].
pub(crate) struct SegmentWriter {
    o: WriteOptions,
    path: PathBuf,
    tmp: PathBuf,
    w: BufWriter<File>,
    pos: u64,
    comp: zstd::bulk::Compressor<'static>,
    items: u32,
    expect_items: u32,
    hashes_crc: crc32fast::Hasher,
    cur_meta: Vec<(u8, usize)>,
    cur_body: Vec<u8>,
    blocks: Vec<u8>,
    nblocks: u64,
    rows: Vec<Row>,
    rows_bytes: usize,
    nrows: u64,
    groups: Vec<u8>,
    ngroups: u64,
    traces: Vec<u64>,
    sessions: Vec<u64>,
    /// When `traces` and `sessions` are deduplicated next (see [`add_keys`]).
    keys_mark: (usize, usize),
    items_done: bool,
    /// The text search index and the word index, when written.
    text: Vec<TextIndexWriter>,
}

/// Adds a group's distinct keys to a file's, deduplicating them whenever they pass
/// `mark` (then set to twice what is left), so they stay near the number of distinct keys.
fn add_keys(all: &mut Vec<u64>, group: &[u64], mark: &mut usize) {
    all.extend_from_slice(group);
    if all.len() >= *mark {
        all.sort_unstable();
        all.dedup();
        *mark = (2 * all.len()).max(1 << 12);
    }
}

impl SegmentWriter {
    /// Starts writing `dir/<name>` (under a temporary name until finished).
    pub(crate) fn create(dir: &Path, o: WriteOptions) -> Result<Self> {
        let name = o.kind.file_name(o.seq);
        let path = dir.join(&name);
        let tmp = dir.join(format!("{name}.tmp"));
        let f = qulight_wal::private_open_options()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)
            .map_err(ioe(&tmp, "creating"))?;
        let mut w = BufWriter::with_capacity(64 * 1024, f);
        w.write_all(&MAGIC).map_err(ioe(&tmp, "writing"))?;
        let mut comp =
            zstd::bulk::Compressor::new(o.level).map_err(ioe(&tmp, "starting zstd for"))?;
        if o.window_log > 0 {
            // The match tables, not the window, are most of zstd's memory at high levels
            // (two tables of 4 bytes per entry): cap them at the window size too.
            use zstd::stream::raw::CParameter;
            for p in [
                CParameter::WindowLog(o.window_log),
                CParameter::HashLog(o.window_log),
                CParameter::ChainLog(o.window_log),
            ] {
                comp.set_parameter(p)
                    .map_err(ioe(&tmp, "setting zstd window for"))?;
            }
        }
        if let Some((_, d)) = &o.dict {
            comp.set_dictionary(o.level, d)
                .map_err(ioe(&tmp, "loading dictionary for"))?;
        }
        let text = if o.text_index {
            vec![
                TextIndexWriter::create(dir, o.seq, o.first_ord, Flavor::Text)?,
                TextIndexWriter::create(dir, o.seq, o.first_ord, Flavor::Words)?,
            ]
        } else {
            Vec::new()
        };
        Ok(Self {
            o,
            path,
            tmp,
            w,
            pos: MAGIC.len() as u64,
            comp,
            items: 0,
            expect_items: 0,
            hashes_crc: crc32fast::Hasher::new(),
            cur_meta: Vec::new(),
            cur_body: Vec::new(),
            blocks: Vec::new(),
            nblocks: 0,
            rows: Vec::new(),
            rows_bytes: 0,
            nrows: 0,
            groups: Vec::new(),
            ngroups: 0,
            traces: Vec::new(),
            sessions: Vec::new(),
            keys_mark: (1 << 12, 1 << 12),
            items_done: false,
            text,
        })
    }

    fn write(&mut self, b: &[u8]) -> Result<()> {
        self.w.write_all(b).map_err(ioe(&self.tmp, "writing"))?;
        self.pos += b.len() as u64;
        Ok(())
    }

    /// Writes hashes of the items that follow, in ordinal order (call as often as
    /// needed, before the first item).
    pub(crate) fn push_hashes(&mut self, hashes: &[Hash]) -> Result<()> {
        if self.items > 0 || self.items_done {
            return Err(Error::Invalid(
                "segment writer: hashes after items".to_owned(),
            ));
        }
        let n = u32::try_from(hashes.len())
            .ok()
            .and_then(|n| self.expect_items.checked_add(n))
            .ok_or_else(|| Error::Invalid("segment writer: too many items".to_owned()))?;
        for x in hashes {
            self.hashes_crc.update(x);
            self.write(x)?;
        }
        self.expect_items = n;
        Ok(())
    }

    /// Adds a content item (the next ordinal).
    pub(crate) fn item(&mut self, kind: u8, body: &[u8]) -> Result<()> {
        if self.items_done || self.items >= self.expect_items {
            return Err(Error::Invalid(
                "segment writer: more items than hashes".to_owned(),
            ));
        }
        self.cur_meta.push((kind, body.len()));
        self.cur_body.extend_from_slice(body);
        for t in &mut self.text {
            t.item(kind, body);
        }
        self.items += 1;
        if self.cur_body.len() >= self.o.block_bytes {
            self.close_block()?;
        }
        Ok(())
    }

    fn close_block(&mut self) -> Result<()> {
        if self.cur_meta.is_empty() {
            return Ok(());
        }
        let mut raw = Vec::with_capacity(self.cur_body.len() + 4 * self.cur_meta.len() + 8);
        put_var(&mut raw, self.cur_meta.len() as u64);
        for &(k, l) in &self.cur_meta {
            raw.push(k);
            put_var(&mut raw, l as u64);
        }
        raw.extend_from_slice(&self.cur_body);
        let z = self
            .comp
            .compress(&raw)
            .map_err(ioe(&self.tmp, "compressing"))?;
        let n = self.cur_meta.len();
        self.cur_meta.clear();
        self.cur_body.clear();
        put_var(&mut self.blocks, z.len() as u64);
        put_var(&mut self.blocks, raw.len() as u64);
        put_var(&mut self.blocks, n as u64);
        self.blocks.extend_from_slice(&crc(&z).to_le_bytes());
        self.nblocks += 1;
        for t in &mut self.text {
            t.close_block()?;
        }
        self.write(&z)
    }

    /// Adds a span row. Rows are written in the order given.
    pub(crate) fn row(&mut self, row: Row) -> Result<()> {
        if !self.items_done {
            if self.items != self.expect_items {
                return Err(Error::Invalid(
                    "segment writer: fewer items than hashes".to_owned(),
                ));
            }
            self.close_block()?;
            self.items_done = true;
            // Rows compress better without the content dictionary.
            if self.o.dict.is_some() {
                self.comp
                    .set_dictionary(self.o.level, &[])
                    .map_err(ioe(&self.tmp, "resetting dictionary for"))?;
            }
        }
        self.rows_bytes += row.approx_bytes();
        self.rows.push(row);
        if self.rows.len() >= self.o.group_rows || self.rows_bytes >= self.o.group_bytes {
            self.close_group()?;
        }
        Ok(())
    }

    fn close_group(&mut self) -> Result<()> {
        if self.rows.is_empty() {
            return Ok(());
        }
        let rows = std::mem::take(&mut self.rows);
        self.rows_bytes = 0;
        let raw = rows::encode(&rows);
        let mut gt: Vec<u64> = rows.iter().map(|r| trace_key(&r.rec.trace_id)).collect();
        let mut gs: Vec<u64> = rows
            .iter()
            .filter(|r| !r.rec.session.is_empty())
            .map(|r| session_key(&r.rec.session))
            .collect();
        let z = self
            .comp
            .compress(&raw)
            .map_err(ioe(&self.tmp, "compressing"))?;
        put_var(&mut self.groups, z.len() as u64);
        put_var(&mut self.groups, raw.len() as u64);
        self.groups.extend_from_slice(&crc(&z).to_le_bytes());
        // The group filters sort and dedup the keys; the file's keys are kept that way
        // (a day's rows hold each trace and session many times).
        KeyFilter::build(&mut gt).encode(&mut self.groups);
        KeyFilter::build(&mut gs).encode(&mut self.groups);
        add_keys(&mut self.traces, &gt, &mut self.keys_mark.0);
        add_keys(&mut self.sessions, &gs, &mut self.keys_mark.1);
        for t in &mut self.text {
            t.group(&rows)?;
        }
        self.ngroups += 1;
        self.nrows += rows.len() as u64;
        self.write(&z)
    }

    /// Writes the directories, syncs the file and gives it its final name. Returns the
    /// path. `faults` can stop it between steps (tests).
    pub(crate) fn finish(mut self, faults: &Faults) -> Result<PathBuf> {
        if !self.items_done {
            if self.items != self.expect_items {
                return Err(Error::Invalid(
                    "segment writer: fewer items than hashes".to_owned(),
                ));
            }
            self.close_block()?;
        }
        self.close_group()?;
        let mut index = Vec::with_capacity(self.blocks.len() + self.groups.len() + 16);
        put_var(&mut index, self.nblocks);
        index.extend_from_slice(&self.blocks);
        put_var(&mut index, self.ngroups);
        index.extend_from_slice(&self.groups);
        let index_off = self.pos;
        self.write(&index)?;
        let mut s = Vec::new();
        s.push(self.o.kind.code());
        put_var(&mut s, zigzag(self.o.project));
        put_var(&mut s, u64::from(self.o.day));
        put_var(&mut s, self.o.seq);
        put_var(&mut s, self.o.inputs.len() as u64);
        for (k, q) in &self.o.inputs {
            s.push(k.code());
            put_var(&mut s, *q);
        }
        put_var(&mut s, u64::from(self.o.dict.as_ref().map_or(0, |d| d.0)));
        put_var(&mut s, u64::from(self.o.first_ord));
        put_var(&mut s, u64::from(self.items));
        put_var(&mut s, self.nrows);
        put_var(&mut s, MAGIC.len() as u64);
        s.extend_from_slice(&self.hashes_crc.clone().finalize().to_le_bytes());
        // Every file is asked about other days' traces and sessions in long lists: fewer
        // false hits there are worth a byte more per key (see the filter module).
        KeyFilter::build16(&mut self.traces).encode(&mut s);
        KeyFilter::build16(&mut self.sessions).encode(&mut s);
        s.push(HASH_ALG_BLAKE3_128);
        let summary_off = self.pos;
        self.write(&s)?;
        let mut t = Vec::with_capacity(40);
        t.extend_from_slice(&summary_off.to_le_bytes());
        t.extend_from_slice(&u32::try_from(s.len()).unwrap_or(u32::MAX).to_le_bytes());
        t.extend_from_slice(&crc(&s).to_le_bytes());
        t.extend_from_slice(&index_off.to_le_bytes());
        t.extend_from_slice(&u32::try_from(index.len()).unwrap_or(u32::MAX).to_le_bytes());
        t.extend_from_slice(&crc(&index).to_le_bytes());
        t.extend_from_slice(&END_MAGIC);
        faults.torn("segment.write", &mut self.w, &t)?;
        self.write(&t)?;
        let f = self
            .w
            .into_inner()
            .map_err(|e| Error::io(format!("writing {}", self.tmp.display()), e.into_error()))?;
        faults.check("segment.sync")?;
        f.sync_all().map_err(ioe(&self.tmp, "syncing"))?;
        drop(f);
        // The index first: one without its sealed file is deleted on open.
        for t in std::mem::take(&mut self.text) {
            t.finish(faults)?;
        }
        faults.check("segment.rename")?;
        fs::rename(&self.tmp, &self.path).map_err(ioe(&self.path, "renaming to"))?;
        Ok(self.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_alg_id_is_optional_and_checked() {
        assert_eq!(read_hash_alg(&mut Reader::new(&[], "t")), Ok(1));
        assert_eq!(read_hash_alg(&mut Reader::new(&[1], "t")), Ok(1));
        let e = read_hash_alg(&mut Reader::new(&[2], "t")).unwrap_err();
        assert!(e.contains("algorithm 2"), "{e}");
    }
}
