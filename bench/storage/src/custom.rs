//! Prototype of a columnar span store:
//!
//! - **Content pack** per day: every content item stored once, keyed by BLAKE3. New items
//!   go into blocks of about [`BLOCK_BYTES`] (or `--block-kb`), each compressed with zstd and one dictionary
//!   trained per store (per project in the product) on the first [`TRAIN_BYTES`] of items.
//!   The pack footer holds the block table and the item hashes (so dedup survives a
//!   restart).
//! - **Span segment** per day: rows sorted by session, trace and start, cut into row groups
//!   of [`ROW_GROUP`] rows. Each column of a row group is encoded on its own (dictionary
//!   codes for strings and trace ids, delta varints for times, parent as a row reference,
//!   content references as "shared prefix with the previous span + new refs") and
//!   compressed with zstd. References address items directly as (day, ordinal), so reads
//!   never need a hash index.
//! - **Footers**: a binary fuse filter (16-bit) on trace ids and on session ids per
//!   segment, an 8-bit fuse filter on trace ids and session min/max per row group.
//!
//! Not in the prototype: `FastLanes` bit-packing, FSST, pco, `FastCDC` chunking of bodies over
//! 64 KB, the WAL. The report says how much of the bytes they could still touch.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde_json::json;
use xorf::{BinaryFuse8, BinaryFuse16, Filter};

use crate::codec::{Reader, put_bytes, put_var, unzigzag, zigzag};
use crate::rec::{Hash, Rec, hash};
use crate::store::{Query, Sink, Writer, train_dict};

/// Rows per row group.
pub const ROW_GROUP: usize = 4_096;
/// Default target raw size of a content block.
pub const BLOCK_BYTES: usize = 64 * 1024;
/// Most item bytes buffered before the dictionary is trained (the writer's byte cap
/// lowers it).
pub const TRAIN_BYTES: usize = 8 * 1024 * 1024;
/// Dictionary size.
pub const DICT_SIZE: usize = 112 * 1024;

const SEG_MAGIC: &[u8; 4] = b"PLS1";
const PACK_MAGIC: &[u8; 4] = b"PLP1";
const N_COLS: usize = 22;

fn trace_key(t: &[u8; 16]) -> u64 {
    let mut b = [0u8; 8];
    b.copy_from_slice(&t[..8]);
    u64::from_le_bytes(b)
}

fn session_key(s: &str) -> u64 {
    let mut b = [0u8; 8];
    b.copy_from_slice(&blake3::hash(s.as_bytes()).as_bytes()[..8]);
    u64::from_le_bytes(b)
}

fn fuse8(keys: &mut Vec<u64>) -> Option<BinaryFuse8> {
    keys.sort_unstable();
    keys.dedup();
    BinaryFuse8::try_from(&keys[..]).ok()
}

fn fuse16(keys: &mut Vec<u64>) -> Option<BinaryFuse16> {
    keys.sort_unstable();
    keys.dedup();
    BinaryFuse16::try_from(&keys[..]).ok()
}

fn put_desc(out: &mut Vec<u8>, d: &xorf::Descriptor) {
    out.extend_from_slice(&d.seed.to_le_bytes());
    out.extend_from_slice(&d.segment_length.to_le_bytes());
    out.extend_from_slice(&d.segment_length_mask.to_le_bytes());
    out.extend_from_slice(&d.segment_count_length.to_le_bytes());
}

fn get_desc(r: &mut Reader<'_>) -> io::Result<xorf::Descriptor> {
    let b = r.take(20)?;
    let u32_at = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
    let mut s = [0u8; 8];
    s.copy_from_slice(&b[..8]);
    Ok(xorf::Descriptor {
        seed: u64::from_le_bytes(s),
        segment_length: u32_at(8),
        segment_length_mask: u32_at(12),
        segment_count_length: u32_at(16),
    })
}

fn put_fuse8(out: &mut Vec<u8>, f: Option<&BinaryFuse8>) {
    match f {
        None => out.push(0),
        Some(f) => {
            out.push(1);
            put_desc(out, &f.descriptor);
            put_bytes(out, &f.fingerprints);
        }
    }
}

fn get_fuse8(r: &mut Reader<'_>) -> io::Result<Option<BinaryFuse8>> {
    if r.take(1)?[0] == 0 {
        return Ok(None);
    }
    let descriptor = get_desc(r)?;
    let fingerprints = r.bytes()?.to_vec().into_boxed_slice();
    Ok(Some(BinaryFuse8 {
        descriptor,
        fingerprints,
    }))
}

fn put_fuse16(out: &mut Vec<u8>, f: Option<&BinaryFuse16>) {
    match f {
        None => out.push(0),
        Some(f) => {
            out.push(1);
            put_desc(out, &f.descriptor);
            put_var(out, f.fingerprints.len() as u64);
            for v in &f.fingerprints {
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
    }
}

fn get_fuse16(r: &mut Reader<'_>) -> io::Result<Option<BinaryFuse16>> {
    if r.take(1)?[0] == 0 {
        return Ok(None);
    }
    let descriptor = get_desc(r)?;
    let n = r.var()? as usize;
    let b = r.take(n * 2)?;
    let fingerprints = b
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect::<Vec<_>>()
        .into_boxed_slice();
    Ok(Some(BinaryFuse16 {
        descriptor,
        fingerprints,
    }))
}

fn write_tail(w: &mut impl Write, footer: &[u8], magic: [u8; 4]) -> io::Result<()> {
    w.write_all(footer)?;
    w.write_all(&(footer.len() as u32).to_le_bytes())?;
    w.write_all(&magic)
}

fn read_tail(path: &Path, magic: [u8; 4]) -> io::Result<Vec<u8>> {
    let mut f = File::open(path)?;
    let len = f.seek(SeekFrom::End(0))?;
    f.seek(SeekFrom::Start(len - 8))?;
    let mut t = [0u8; 8];
    f.read_exact(&mut t)?;
    if t[4..] != magic {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad magic"));
    }
    let n = u64::from(u32::from_le_bytes([t[0], t[1], t[2], t[3]]));
    f.seek(SeekFrom::Start(len - 8 - n))?;
    let mut b = vec![0u8; n as usize];
    f.read_exact(&mut b)?;
    Ok(b)
}

// ---------------------------------------------------------------------------------------
// Writer

struct PackWriter {
    w: BufWriter<File>,
    pos: u64,
    /// (offset, compressed length, raw length, first ordinal)
    blocks: Vec<(u64, u32, u32, u32)>,
    hashes: Vec<Hash>,
    cur: Vec<Vec<u8>>,
    cur_bytes: usize,
    cur_first: u32,
    next: u32,
}

/// Encodes a block: item count, item lengths, then the items.
fn block_raw(items: &[Vec<u8>]) -> Vec<u8> {
    let mut raw = Vec::with_capacity(items.iter().map(|i| i.len() + 3).sum::<usize>() + 4);
    put_var(&mut raw, items.len() as u64);
    for i in items {
        put_var(&mut raw, i.len() as u64);
    }
    for i in items {
        raw.extend_from_slice(i);
    }
    raw
}

/// The writer.
pub struct CustomWriter {
    dir: PathBuf,
    level: i32,
    block_bytes: usize,
    index: HashMap<Hash, u64>,
    dict: Option<zstd::dict::EncoderDictionary<'static>>,
    dict_tried: bool,
    /// Full blocks waiting for the dictionary.
    pending: Vec<Vec<Vec<u8>>>,
    pending_bytes: usize,
    pack: Option<PackWriter>,
    seg: Option<BufWriter<File>>,
    seg_pos: u64,
    day: u64,
    rows: Vec<(Rec, Vec<u64>)>,
    groups: Vec<Vec<u8>>,
    seg_traces: Vec<u64>,
    seg_sessions: Vec<u64>,
    stats: [u64; N_COLS],
    pack_bytes: u64,
    pack_index_bytes: u64,
    seg_footer_bytes: u64,
    /// Rows are written as a row group once they hold this many bytes, and the
    /// dictionary is trained on at most this many item bytes.
    cap_bytes: usize,
    rows_bytes: usize,
    distinct: usize,
}

impl CustomWriter {
    /// A new store in `dir` with content blocks of about `block_bytes`.
    pub fn create(
        dir: &Path,
        level: i32,
        block_bytes: usize,
        cap_bytes: usize,
    ) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        Ok(Self {
            dir: dir.to_path_buf(),
            level,
            block_bytes,
            index: HashMap::new(),
            dict: None,
            dict_tried: false,
            pending: Vec::new(),
            pending_bytes: 0,
            pack: None,
            seg: None,
            seg_pos: 0,
            day: 0,
            rows: Vec::new(),
            groups: Vec::new(),
            seg_traces: Vec::new(),
            seg_sessions: Vec::new(),
            stats: [0; N_COLS],
            pack_bytes: 0,
            pack_index_bytes: 0,
            seg_footer_bytes: 0,
            cap_bytes,
            rows_bytes: 0,
            distinct: 0,
        })
    }

    fn compress_block(&mut self, items: &[Vec<u8>]) -> io::Result<()> {
        let raw = block_raw(items);
        let z = match &self.dict {
            Some(d) => zstd::bulk::Compressor::with_prepared_dictionary(d)?.compress(&raw)?,
            None => zstd::bulk::compress(&raw, self.level)?,
        };
        let p = self
            .pack
            .as_mut()
            .ok_or_else(|| io::Error::other("no day"))?;
        p.w.write_all(&z)?;
        p.blocks
            .push((p.pos, z.len() as u32, raw.len() as u32, p.cur_first));
        p.cur_first += items.len() as u32;
        p.pos += z.len() as u64;
        self.pack_bytes += z.len() as u64;
        Ok(())
    }

    fn train(&mut self) -> io::Result<()> {
        self.dict_tried = true;
        let samples: Vec<&[u8]> = self.pending.iter().flatten().map(Vec::as_slice).collect();
        if let Some(d) = train_dict(&samples, DICT_SIZE) {
            fs::write(self.dir.join("dict.zd"), &d)?;
            self.dict = Some(zstd::dict::EncoderDictionary::copy(&d, self.level));
        }
        let pending = std::mem::take(&mut self.pending);
        self.pending_bytes = 0;
        for b in &pending {
            self.compress_block(b)?;
        }
        Ok(())
    }

    fn close_block(&mut self) -> io::Result<()> {
        let p = self
            .pack
            .as_mut()
            .ok_or_else(|| io::Error::other("no day"))?;
        if p.cur.is_empty() {
            return Ok(());
        }
        let items = std::mem::take(&mut p.cur);
        p.cur_bytes = 0;
        if self.dict_tried {
            self.compress_block(&items)
        } else {
            self.pending_bytes += items.iter().map(Vec::len).sum::<usize>();
            self.pending.push(items);
            if self.pending_bytes >= TRAIN_BYTES.min(self.cap_bytes) {
                self.train()?;
            }
            Ok(())
        }
    }

    fn add_item(&mut self, item: &[u8]) -> io::Result<u64> {
        let h = hash(item);
        if let Some(r) = self.index.get(&h) {
            return Ok(*r);
        }
        let p = self
            .pack
            .as_mut()
            .ok_or_else(|| io::Error::other("no day"))?;
        let r = (self.day << 32) | u64::from(p.next);
        p.next += 1;
        p.hashes.push(h);
        p.cur.push(item.to_vec());
        p.cur_bytes += item.len();
        let full = p.cur_bytes >= self.block_bytes;
        self.index.insert(h, r);
        if full {
            self.close_block()?;
        }
        Ok(r)
    }

    fn compress_col(&mut self, i: usize, raw: &[u8]) -> io::Result<Vec<u8>> {
        let z = zstd::bulk::compress(raw, self.level)?;
        self.stats[i] += z.len() as u64;
        Ok(z)
    }

    fn flush_group(&mut self) -> io::Result<()> {
        if self.rows.is_empty() {
            return Ok(());
        }
        let rows = std::mem::take(&mut self.rows);
        self.rows_bytes = 0;
        let mut cols: Vec<Vec<u8>> = vec![Vec::new(); N_COLS];
        // 0: trace id dictionary + codes; 1: span ids; 2: parents.
        let mut tdict: HashMap<[u8; 16], u64> = HashMap::new();
        let mut tlist: Vec<u8> = Vec::new();
        let mut tcodes = Vec::new();
        let mut row_of: HashMap<[u8; 8], u64> = HashMap::new();
        for (i, (r, _)) in rows.iter().enumerate() {
            row_of.insert(r.span_id, i as u64);
        }
        let mut sdicts: Vec<HashMap<&str, u64>> = vec![HashMap::new(); 8];
        let mut slists: Vec<Vec<u8>> = vec![Vec::new(); 8];
        let mut scodes: Vec<Vec<u8>> = vec![Vec::new(); 8];
        let mut prev_start = 0i64;
        let mut prev_refs: &[u64] = &[];
        let mut prev_ref = 0i64;
        let mut gtraces = Vec::new();
        let mut smin: Option<&str> = None;
        let mut smax: Option<&str> = None;
        for (r, refs) in &rows {
            let n = tdict.len() as u64;
            let code = *tdict.entry(r.trace_id).or_insert_with(|| {
                tlist.extend_from_slice(&r.trace_id);
                n
            });
            put_var(&mut tcodes, code);
            gtraces.push(trace_key(&r.trace_id));
            self.seg_traces.push(trace_key(&r.trace_id));
            if !r.session.is_empty() {
                self.seg_sessions.push(session_key(&r.session));
            }
            smin = Some(smin.map_or(r.session.as_str(), |m| m.min(r.session.as_str())));
            smax = Some(smax.map_or(r.session.as_str(), |m| m.max(r.session.as_str())));
            cols[1].extend_from_slice(&r.span_id);
            if r.parent_id == [0; 8] {
                put_var(&mut cols[2], 0);
            } else if let Some(row) = row_of.get(&r.parent_id) {
                put_var(&mut cols[2], row + 2);
            } else {
                put_var(&mut cols[2], 1);
                cols[2].extend_from_slice(&r.parent_id);
            }
            for (k, s) in r.strings().into_iter().enumerate() {
                let n = sdicts[k].len() as u64;
                let code = *sdicts[k].entry(s).or_insert_with(|| {
                    put_bytes(&mut slists[k], s.as_bytes());
                    n
                });
                put_var(&mut scodes[k], code);
            }
            cols[11].push(r.span_kind);
            cols[11].push(r.status);
            put_var(&mut cols[12], zigzag(r.start as i64 - prev_start));
            prev_start = r.start as i64;
            put_var(&mut cols[13], r.end.saturating_sub(r.start));
            for (k, t) in r.tokens.iter().enumerate() {
                put_var(&mut cols[14 + k], *t);
            }
            cols[19].extend_from_slice(&r.cost.to_le_bytes());
            put_bytes(&mut cols[20], r.attrs.as_bytes());
            let shared = prev_refs
                .iter()
                .zip(refs.iter())
                .take_while(|(a, b)| a == b)
                .count();
            put_var(&mut cols[21], shared as u64);
            put_var(&mut cols[21], (refs.len() - shared) as u64);
            for x in &refs[shared..] {
                put_var(&mut cols[21], zigzag(*x as i64 - prev_ref));
                prev_ref = *x as i64;
            }
            prev_refs = refs;
        }
        put_var(&mut cols[0], tdict.len() as u64);
        cols[0].extend_from_slice(&tlist);
        cols[0].extend_from_slice(&tcodes);
        for k in 0..8 {
            let mut c = Vec::new();
            put_var(&mut c, sdicts[k].len() as u64);
            c.extend_from_slice(&slists[k]);
            c.extend_from_slice(&scodes[k]);
            cols[3 + k] = c;
        }
        let mut dir = Vec::new();
        put_var(&mut dir, rows.len() as u64);
        let mut blobs = Vec::with_capacity(N_COLS);
        for (i, c) in cols.iter().enumerate() {
            blobs.push((self.compress_col(i, c)?, c.len()));
        }
        let seg = self
            .seg
            .as_mut()
            .ok_or_else(|| io::Error::other("no day"))?;
        for (z, raw_len) in &blobs {
            seg.write_all(z)?;
            put_var(&mut dir, self.seg_pos);
            put_var(&mut dir, z.len() as u64);
            put_var(&mut dir, *raw_len as u64);
            self.seg_pos += z.len() as u64;
        }
        put_bytes(&mut dir, smin.unwrap_or_default().as_bytes());
        put_bytes(&mut dir, smax.unwrap_or_default().as_bytes());
        put_fuse8(&mut dir, fuse8(&mut gtraces).as_ref());
        self.groups.push(dir);
        Ok(())
    }
}

impl Writer for CustomWriter {
    fn begin_day(&mut self, day: u64) -> io::Result<()> {
        self.day = day;
        // Dedup scope is one day, so retention can drop whole day files.
        self.distinct += self.index.len();
        self.index = HashMap::new();
        self.pack = Some(PackWriter {
            w: BufWriter::new(File::create(self.dir.join(format!("pack-{day}.plp")))?),
            pos: 0,
            blocks: Vec::new(),
            hashes: Vec::new(),
            cur: Vec::new(),
            cur_bytes: 0,
            cur_first: 0,
            next: 0,
        });
        self.seg = Some(BufWriter::new(File::create(
            self.dir.join(format!("seg-{day}.pls")),
        )?));
        self.seg_pos = 0;
        Ok(())
    }

    fn push(&mut self, rec: &Rec) -> io::Result<()> {
        let mut refs = Vec::with_capacity(rec.items.len());
        for it in &rec.items {
            refs.push(self.add_item(it)?);
        }
        let mut r = rec.clone();
        r.items = Vec::new();
        self.rows_bytes += r.attrs.len() + 8 * refs.len() + 200;
        self.rows.push((r, refs));
        if self.rows.len() >= ROW_GROUP || self.rows_bytes >= self.cap_bytes / 4 {
            self.flush_group()?;
        }
        Ok(())
    }

    fn end_day(&mut self) -> io::Result<()> {
        self.flush_group()?;
        self.close_block()?;
        // A day with too little content to train on: train (or give up) now, so the pack
        // is complete when the day is sealed.
        if !self.dict_tried {
            self.train()?;
        }
        let mut p = self.pack.take().ok_or_else(|| io::Error::other("no day"))?;
        let mut f = Vec::new();
        put_var(&mut f, p.blocks.len() as u64);
        for b in &p.blocks {
            put_var(&mut f, b.0);
            put_var(&mut f, u64::from(b.1));
            put_var(&mut f, u64::from(b.2));
            put_var(&mut f, u64::from(b.3));
        }
        put_var(&mut f, p.hashes.len() as u64);
        for h in &p.hashes {
            f.extend_from_slice(h);
        }
        self.pack_index_bytes += f.len() as u64 + 8;
        write_tail(&mut p.w, &f, *PACK_MAGIC)?;
        p.w.flush()?;
        let mut seg = self.seg.take().ok_or_else(|| io::Error::other("no day"))?;
        let mut f = Vec::new();
        put_var(&mut f, self.groups.len() as u64);
        for g in self.groups.drain(..) {
            put_bytes(&mut f, &g);
        }
        put_fuse16(&mut f, fuse16(&mut self.seg_traces).as_ref());
        put_fuse16(&mut f, fuse16(&mut self.seg_sessions).as_ref());
        self.seg_traces.clear();
        self.seg_sessions.clear();
        let footer_len = f.len() as u64 + 8;
        write_tail(&mut seg, &f, *SEG_MAGIC)?;
        seg.flush()?;
        self.seg_footer_bytes += footer_len;
        Ok(())
    }

    fn finish(&mut self) -> io::Result<serde_json::Value> {
        let names = [
            "trace_id",
            "span_id",
            "parent_id",
            "session",
            "name",
            "service",
            "source",
            "obs_kind",
            "operation",
            "provider",
            "model",
            "kind_status",
            "start",
            "duration",
            "input_tokens",
            "output_tokens",
            "cache_read",
            "cache_write",
            "reasoning",
            "cost",
            "attrs",
            "refs",
        ];
        let cols: serde_json::Map<String, serde_json::Value> = names
            .iter()
            .zip(self.stats)
            .map(|(n, b)| ((*n).to_owned(), json!(b)))
            .collect();
        let dict = fs::metadata(self.dir.join("dict.zd")).map_or(0, |m| m.len());
        Ok(json!({
            "distinct_items": self.distinct + self.index.len(),
            "dedup_scope": "day",
            "cap_bytes": self.cap_bytes,
            "bytes": {
                "pack_blocks": self.pack_bytes,
                "pack_index_and_hashes": self.pack_index_bytes,
                "segment_columns": self.stats.iter().sum::<u64>(),
                "segment_footers": self.seg_footer_bytes,
                "dictionary": dict,
            },
            "segment_column_bytes": cols,
            "row_group_rows": ROW_GROUP,
            "block_bytes": self.block_bytes,
        }))
    }
}

// ---------------------------------------------------------------------------------------
// Reader

struct Group {
    rows: usize,
    cols: Vec<(u64, u64, u64)>,
    smin: String,
    smax: String,
    traces: Option<BinaryFuse8>,
}

struct Segment {
    file: File,
    groups: Vec<Group>,
    traces: Option<BinaryFuse16>,
    sessions: Option<BinaryFuse16>,
}

struct Pack {
    file: File,
    /// (offset, compressed length, raw length, first ordinal)
    blocks: Vec<(u64, u32, u32, u32)>,
}

/// The reader. Keeps every footer in memory, plus the dictionary.
pub struct CustomQuery {
    segs: Vec<Segment>,
    packs: HashMap<u64, Pack>,
    dict: Option<zstd::dict::DecoderDictionary<'static>>,
}

fn day_of(p: &Path, prefix: &str, suffix: &str) -> Option<u64> {
    p.file_name()?
        .to_str()?
        .strip_prefix(prefix)?
        .strip_suffix(suffix)?
        .parse()
        .ok()
}

impl CustomQuery {
    /// Opens the store in `dir`.
    pub fn open(dir: &Path) -> io::Result<Self> {
        let mut segs = Vec::new();
        let mut packs = HashMap::new();
        let mut entries: Vec<PathBuf> = fs::read_dir(dir)?
            .filter_map(Result::ok)
            .map(|e| e.path())
            .collect();
        entries.sort();
        for p in entries {
            if day_of(&p, "seg-", ".pls").is_some() {
                let f = read_tail(&p, *SEG_MAGIC)?;
                let mut r = Reader::new(&f);
                let n = r.var()?;
                let mut groups = Vec::new();
                for _ in 0..n {
                    let g = r.bytes()?;
                    let mut g = Reader::new(g);
                    let rows = g.var()? as usize;
                    let mut cols = Vec::with_capacity(N_COLS);
                    for _ in 0..N_COLS {
                        cols.push((g.var()?, g.var()?, g.var()?));
                    }
                    let smin = g.string()?;
                    let smax = g.string()?;
                    let traces = get_fuse8(&mut g)?;
                    groups.push(Group {
                        rows,
                        cols,
                        smin,
                        smax,
                        traces,
                    });
                }
                let traces = get_fuse16(&mut r)?;
                let sessions = get_fuse16(&mut r)?;
                segs.push(Segment {
                    file: File::open(&p)?,
                    groups,
                    traces,
                    sessions,
                });
            } else if let Some(day) = day_of(&p, "pack-", ".plp") {
                let f = read_tail(&p, *PACK_MAGIC)?;
                let mut r = Reader::new(&f);
                let n = r.var()?;
                let mut blocks = Vec::with_capacity(n as usize);
                for _ in 0..n {
                    blocks.push((r.var()?, r.var()? as u32, r.var()? as u32, r.var()? as u32));
                }
                // The hashes that follow are only needed to rebuild the dedup index on
                // restart; lookups address items by (day, ordinal).
                packs.insert(
                    day,
                    Pack {
                        file: File::open(&p)?,
                        blocks,
                    },
                );
            }
        }
        let dict = fs::read(dir.join("dict.zd"))
            .ok()
            .map(|d| zstd::dict::DecoderDictionary::copy(&d));
        Ok(Self { segs, packs, dict })
    }

    fn decompress(&self, z: &[u8], raw_len: usize) -> io::Result<Vec<u8>> {
        match &self.dict {
            Some(d) => {
                zstd::bulk::Decompressor::with_prepared_dictionary(d)?.decompress(z, raw_len)
            }
            None => zstd::bulk::decompress(z, raw_len),
        }
    }

    /// Decodes a row group and returns the rows `keep` selects, with their refs.
    fn read_group(
        mut f: &File,
        g: &Group,
        keep: &dyn Fn(&[u8; 16], &str) -> bool,
    ) -> io::Result<Vec<(Rec, Vec<u64>)>> {
        let mut raw = Vec::with_capacity(N_COLS);
        for &(off, len, raw_len) in &g.cols {
            f.seek(SeekFrom::Start(off))?;
            let mut z = vec![0u8; len as usize];
            f.read_exact(&mut z)?;
            raw.push(zstd::bulk::decompress(&z, raw_len as usize)?);
        }
        let n = g.rows;
        // Trace ids.
        let mut c0 = Reader::new(&raw[0]);
        let nt = c0.var()? as usize;
        let tlist = c0.take(nt * 16)?;
        let mut tids = Vec::with_capacity(n);
        for _ in 0..n {
            let c = c0.var()? as usize;
            let mut t = [0u8; 16];
            t.copy_from_slice(&tlist[c * 16..c * 16 + 16]);
            tids.push(t);
        }
        // Strings.
        let mut strs: Vec<Vec<String>> = Vec::with_capacity(8);
        for k in 0..8 {
            let mut c = Reader::new(&raw[3 + k]);
            let nd = c.var()? as usize;
            let mut d = Vec::with_capacity(nd);
            for _ in 0..nd {
                d.push(c.string()?);
            }
            let mut v = Vec::with_capacity(n);
            for _ in 0..n {
                v.push(d[c.var()? as usize].clone());
            }
            strs.push(v);
        }
        let mut c2 = Reader::new(&raw[2]);
        let mut c12 = Reader::new(&raw[12]);
        let mut c13 = Reader::new(&raw[13]);
        let mut toks: Vec<Reader<'_>> = (14..19).map(|i| Reader::new(&raw[i])).collect();
        let mut c20 = Reader::new(&raw[20]);
        let mut c21 = Reader::new(&raw[21]);
        let mut out = Vec::new();
        let mut prev_start = 0i64;
        let mut prev_refs: Vec<u64> = Vec::new();
        let mut prev_ref = 0i64;
        let mut parents = Vec::with_capacity(n);
        for i in 0..n {
            let p = c2.var()?;
            parents.push(match p {
                0 => None,
                1 => {
                    let mut x = [0u8; 8];
                    x.copy_from_slice(c2.take(8)?);
                    Some(x)
                }
                k => {
                    let row = (k - 2) as usize;
                    let mut x = [0u8; 8];
                    x.copy_from_slice(&raw[1][row * 8..row * 8 + 8]);
                    Some(x)
                }
            });
            let start = (prev_start + unzigzag(c12.var()?)) as u64;
            prev_start = start as i64;
            let dur = c13.var()?;
            let mut tk = [0u64; 5];
            for (t, c) in tk.iter_mut().zip(toks.iter_mut()) {
                *t = c.var()?;
            }
            let attrs = c20.bytes()?;
            let shared = c21.var()? as usize;
            let added = c21.var()? as usize;
            let mut refs: Vec<u64> = prev_refs[..shared].to_vec();
            for _ in 0..added {
                let x = prev_ref + unzigzag(c21.var()?);
                prev_ref = x;
                refs.push(x as u64);
            }
            let session = &strs[0][i];
            if keep(&tids[i], session) {
                let mut r = Rec::empty();
                r.trace_id = tids[i];
                r.span_id.copy_from_slice(&raw[1][i * 8..i * 8 + 8]);
                r.parent_id = parents[i].unwrap_or_default();
                r.set_strings(strs.iter().map(|v| v[i].clone()).collect());
                r.span_kind = raw[11][2 * i];
                r.status = raw[11][2 * i + 1];
                r.start = start;
                r.end = start + dur;
                r.tokens = tk;
                let mut c = [0u8; 8];
                c.copy_from_slice(&raw[19][i * 8..i * 8 + 8]);
                r.cost = f64::from_le_bytes(c);
                r.attrs = String::from_utf8(attrs.to_vec()).map_err(io::Error::other)?;
                out.push((r, refs.clone()));
            }
            prev_refs = refs;
        }
        Ok(out)
    }

    /// Fetches the items of `rows` (each needed block read once, only the needed items
    /// kept) and hands the records over one by one.
    fn resolve(&self, rows: Vec<(Rec, Vec<u64>)>, sink: &mut Sink<'_>) -> io::Result<()> {
        // Group refs by (day, block) so each block is read and decompressed once.
        let mut need: HashMap<(u64, usize), Vec<u32>> = HashMap::new();
        for (_, refs) in &rows {
            for &r in refs {
                let day = r >> 32;
                let ord = (r & 0xffff_ffff) as u32;
                let p = self
                    .packs
                    .get(&day)
                    .ok_or_else(|| io::Error::other("missing pack"))?;
                let b = p.blocks.partition_point(|b| b.3 <= ord) - 1;
                need.entry((day, b)).or_default().push(ord);
            }
        }
        let mut items: HashMap<u64, Vec<u8>> = HashMap::new();
        for ((day, b), ords) in need {
            let ords: std::collections::HashSet<u32> = ords.into_iter().collect();
            let p = &self.packs[&day];
            let (off, len, raw_len, first) = p.blocks[b];
            let mut f = &p.file;
            f.seek(SeekFrom::Start(off))?;
            let mut z = vec![0u8; len as usize];
            f.read_exact(&mut z)?;
            let raw = self.decompress(&z, raw_len as usize)?;
            let mut r = Reader::new(&raw);
            let n = r.var()? as usize;
            let mut lens = Vec::with_capacity(n);
            for _ in 0..n {
                lens.push(r.var()? as usize);
            }
            for (k, l) in lens.into_iter().enumerate() {
                let it = r.take(l)?;
                let ord = first + k as u32;
                // Only the items asked for are kept, not the whole block.
                if ords.contains(&ord) {
                    items.insert((day << 32) | u64::from(ord), it.to_vec());
                }
            }
        }
        for (mut r, refs) in rows {
            r.items = refs
                .iter()
                .map(|x| {
                    items
                        .get(x)
                        .cloned()
                        .ok_or_else(|| io::Error::other("missing item"))
                })
                .collect::<io::Result<_>>()?;
            sink(r)?;
        }
        Ok(())
    }
}

impl Query for CustomQuery {
    fn trace(&mut self, id: &[u8; 16], sink: &mut Sink<'_>) -> io::Result<()> {
        let key = trace_key(id);
        for s in &self.segs {
            if s.traces.as_ref().is_some_and(|f| !f.contains(&key)) {
                continue;
            }
            for g in &s.groups {
                if g.traces.as_ref().is_some_and(|f| !f.contains(&key)) {
                    continue;
                }
                let rows = Self::read_group(&s.file, g, &|t, _| t == id)?;
                self.resolve(rows, sink)?;
            }
        }
        Ok(())
    }

    fn session(&mut self, id: &str, sink: &mut Sink<'_>) -> io::Result<()> {
        let key = session_key(id);
        for s in &self.segs {
            if s.sessions.as_ref().is_some_and(|f| !f.contains(&key)) {
                continue;
            }
            for g in &s.groups {
                if id < g.smin.as_str() || id > g.smax.as_str() {
                    continue;
                }
                let rows = Self::read_group(&s.file, g, &|_, s| s == id)?;
                self.resolve(rows, sink)?;
            }
        }
        Ok(())
    }
}
