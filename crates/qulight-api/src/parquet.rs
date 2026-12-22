//! A small Parquet writer for span exports: flat schema, required columns, PLAIN
//! encoding, one zstd-compressed data page per column chunk, row groups flushed as they
//! fill so the file streams out with bounded memory. Enough for `DuckDB`, pandas, Polars,
//! Spark and arrow readers; no arrow dependency (that would add megabytes to the binary).
//!
//! Format reference: the Apache Parquet `parquet.thrift` definitions (file metadata in
//! the Thrift compact protocol).

use qulight_store::SpanRecord;
use qulight_store::engine::SharedSpan;
use qulight_store::record::to_hex;

use crate::view::{CleanCache, status_name, write_content};

/// Uncompressed column bytes after which a row group is written out.
pub const ROW_GROUP_BYTES: usize = 4 << 20;
/// zstd level of data pages.
const LEVEL: i32 = 3;

const MAGIC: &[u8; 4] = b"PAR1";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phys {
    Int64,
    Double,
    ByteArray,
}

impl Phys {
    fn code(self) -> i32 {
        match self {
            Self::Int64 => 2,
            Self::Double => 5,
            Self::ByteArray => 6,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Logical {
    None,
    String,
    TimestampNanos,
}

struct Column {
    name: &'static str,
    phys: Phys,
    logical: Logical,
}

const fn col(name: &'static str, phys: Phys, logical: Logical) -> Column {
    Column {
        name,
        phys,
        logical,
    }
}

const COLUMNS: &[Column] = &[
    col("trace_id", Phys::ByteArray, Logical::String),
    col("span_id", Phys::ByteArray, Logical::String),
    col("parent_span_id", Phys::ByteArray, Logical::String),
    col("session_id", Phys::ByteArray, Logical::String),
    col("name", Phys::ByteArray, Logical::String),
    col("kind", Phys::ByteArray, Logical::String),
    col("model", Phys::ByteArray, Logical::String),
    col("provider", Phys::ByteArray, Logical::String),
    col("operation", Phys::ByteArray, Logical::String),
    col("service", Phys::ByteArray, Logical::String),
    col("source", Phys::ByteArray, Logical::String),
    col("status", Phys::ByteArray, Logical::String),
    col("start_time", Phys::Int64, Logical::TimestampNanos),
    col("end_time", Phys::Int64, Logical::TimestampNanos),
    col("input_tokens", Phys::Int64, Logical::None),
    col("output_tokens", Phys::Int64, Logical::None),
    col("cache_read_tokens", Phys::Int64, Logical::None),
    col("cache_write_tokens", Phys::Int64, Logical::None),
    col("reasoning_tokens", Phys::Int64, Logical::None),
    col("usage_billable", Phys::Int64, Logical::None),
    col("cost_usd", Phys::Double, Logical::None),
    col("metadata", Phys::ByteArray, Logical::String),
    col("content", Phys::ByteArray, Logical::String),
    col("cost_known", Phys::Int64, Logical::None),
];

/// Thrift compact protocol writer (only what the Parquet footer needs).
#[derive(Default)]
struct Thrift {
    out: Vec<u8>,
    last: Vec<i16>,
    cur: i16,
}

const T_BOOL_TRUE: u8 = 1;
const T_I32: u8 = 5;
const T_I64: u8 = 6;
const T_BINARY: u8 = 8;
const T_LIST: u8 = 9;
const T_STRUCT: u8 = 12;

impl Thrift {
    fn var(&mut self, mut v: u64) {
        while v >= 0x80 {
            self.out.push(u8::try_from(v & 0x7f).unwrap_or(0) | 0x80);
            v >>= 7;
        }
        self.out.push(u8::try_from(v).unwrap_or(0));
    }

    fn zig(&mut self, v: i64) {
        self.var(((v << 1) ^ (v >> 63)).cast_unsigned());
    }

    fn header(&mut self, id: i16, ty: u8) {
        let delta = id - self.cur;
        if (1..=15).contains(&delta) {
            self.out.push((u8::try_from(delta).unwrap_or(0) << 4) | ty);
        } else {
            self.out.push(ty);
            self.zig(i64::from(id));
        }
        self.cur = id;
    }

    fn i32(&mut self, id: i16, v: i32) {
        self.header(id, T_I32);
        self.zig(i64::from(v));
    }

    fn i64(&mut self, id: i16, v: i64) {
        self.header(id, T_I64);
        self.zig(v);
    }

    fn bin(&mut self, id: i16, v: &[u8]) {
        self.header(id, T_BINARY);
        self.raw_bin(v);
    }

    fn raw_bin(&mut self, v: &[u8]) {
        self.var(v.len() as u64);
        self.out.extend_from_slice(v);
    }

    fn bool_true(&mut self, id: i16) {
        self.header(id, T_BOOL_TRUE);
    }

    /// Starts a struct field (or, with `id` None, a struct list element).
    fn begin(&mut self, id: Option<i16>) {
        if let Some(id) = id {
            self.header(id, T_STRUCT);
        }
        self.last.push(self.cur);
        self.cur = 0;
    }

    fn end(&mut self) {
        self.out.push(0);
        self.cur = self.last.pop().unwrap_or(0);
    }

    fn list(&mut self, id: i16, elem: u8, n: usize) {
        self.header(id, T_LIST);
        if n < 15 {
            self.out.push((u8::try_from(n).unwrap_or(0) << 4) | elem);
        } else {
            self.out.push(0xf0 | elem);
            self.var(n as u64);
        }
    }
}

struct ChunkMeta {
    offset: u64,
    uncompressed: u64,
    compressed: u64,
}

struct GroupMeta {
    rows: u64,
    bytes: u64,
    chunks: Vec<ChunkMeta>,
}

/// Streams spans into a Parquet file. Bytes to send appear in the `out` buffer given to
/// each call; the caller drains it.
pub struct Writer {
    cols: Vec<Vec<u8>>,
    rows: u64,
    total_rows: u64,
    pos: u64,
    groups: Vec<GroupMeta>,
    buffered: usize,
}

impl Default for Writer {
    fn default() -> Self {
        Self::new()
    }
}

#[allow(
    clippy::cast_possible_wrap,
    reason = "sizes and counts are far below i64::MAX"
)]
impl Writer {
    /// A new writer.
    #[must_use]
    pub fn new() -> Self {
        Self {
            cols: COLUMNS.iter().map(|_| Vec::new()).collect(),
            rows: 0,
            total_rows: 0,
            pos: 0,
            groups: Vec::new(),
            buffered: 0,
        }
    }

    /// Writes the file header.
    pub fn begin(&mut self, out: &mut Vec<u8>) {
        out.extend_from_slice(MAGIC);
        self.pos = MAGIC.len() as u64;
    }

    fn put_str(&mut self, c: usize, s: &[u8]) {
        let b = &mut self.cols[c];
        b.extend_from_slice(&u32::try_from(s.len()).unwrap_or(u32::MAX).to_le_bytes());
        b.extend_from_slice(s);
    }

    fn put_i64(&mut self, c: usize, v: i64) {
        self.cols[c].extend_from_slice(&v.to_le_bytes());
    }

    /// Adds one span (with its content inline).
    ///
    /// # Errors
    ///
    /// When compressing a page fails.
    pub fn span(
        &mut self,
        s: &SharedSpan,
        cache: &mut CleanCache,
        out: &mut Vec<u8>,
    ) -> std::io::Result<()> {
        let r = &s.rec;
        let parent = if r.parent_id == [0; 8] {
            String::new()
        } else {
            to_hex(&r.parent_id)
        };
        let mut content = vec![b'{'];
        write_content(&mut content, &s.items, cache, false);
        content.push(b'}');
        self.put_row(r, &parent, &content);
        if self.buffered >= ROW_GROUP_BYTES {
            self.flush_group(out)?;
        }
        Ok(())
    }

    fn put_row(&mut self, r: &SpanRecord, parent: &str, content: &[u8]) {
        let before: usize = self.cols.iter().map(Vec::len).sum();
        let strs: [String; 12] = [
            to_hex(&r.trace_id),
            to_hex(&r.span_id),
            parent.to_owned(),
            r.session.clone(),
            r.name.clone(),
            r.kind.clone(),
            r.model.clone(),
            r.provider.clone(),
            r.operation.clone(),
            r.service.clone(),
            r.source.clone(),
            status_name(r.status).to_owned(),
        ];
        for (i, s) in strs.iter().enumerate() {
            self.put_str(i, s.as_bytes());
        }
        self.put_i64(12, r.start as i64);
        self.put_i64(13, r.end as i64);
        for (k, t) in r.tokens.iter().enumerate() {
            self.put_i64(14 + k, *t as i64);
        }
        self.put_i64(19, i64::from(r.usage_role == 0));
        self.cols[20].extend_from_slice(&r.cost.to_le_bytes());
        self.put_str(21, r.attrs.as_bytes());
        self.put_str(22, content);
        self.put_i64(23, i64::from(r.cost_known()));
        self.rows += 1;
        let after: usize = self.cols.iter().map(Vec::len).sum();
        self.buffered += after - before;
    }

    fn flush_group(&mut self, out: &mut Vec<u8>) -> std::io::Result<()> {
        if self.rows == 0 {
            return Ok(());
        }
        let mut chunks = Vec::with_capacity(COLUMNS.len());
        let mut bytes = 0u64;
        for c in &mut self.cols {
            let z = zstd::bulk::compress(c, LEVEL)?;
            let mut h = Thrift::default();
            // PageHeader
            h.i32(1, 0); // DATA_PAGE
            h.i32(2, i32::try_from(c.len()).unwrap_or(i32::MAX));
            h.i32(3, i32::try_from(z.len()).unwrap_or(i32::MAX));
            h.begin(Some(5)); // DataPageHeader
            h.i32(1, i32::try_from(self.rows).unwrap_or(i32::MAX));
            h.i32(2, 0); // PLAIN
            h.i32(3, 3); // RLE
            h.i32(4, 3); // RLE
            h.end();
            h.out.push(0);
            let offset = self.pos;
            out.extend_from_slice(&h.out);
            out.extend_from_slice(&z);
            let compressed = (h.out.len() + z.len()) as u64;
            let uncompressed = (h.out.len() + c.len()) as u64;
            self.pos += compressed;
            bytes += uncompressed;
            chunks.push(ChunkMeta {
                offset,
                uncompressed,
                compressed,
            });
            c.clear();
        }
        self.groups.push(GroupMeta {
            rows: self.rows,
            bytes,
            chunks,
        });
        self.total_rows += self.rows;
        self.rows = 0;
        self.buffered = 0;
        Ok(())
    }

    /// Writes the last row group and the footer.
    ///
    /// # Errors
    ///
    /// When compressing a page fails.
    pub fn finish(&mut self, out: &mut Vec<u8>) -> std::io::Result<()> {
        self.flush_group(out)?;
        let mut t = Thrift::default();
        t.i32(1, 1);
        t.list(2, T_STRUCT, COLUMNS.len() + 1);
        t.begin(None);
        t.bin(4, b"span");
        t.i32(5, i32::try_from(COLUMNS.len()).unwrap_or(0));
        t.end();
        for c in COLUMNS {
            t.begin(None);
            t.i32(1, c.phys.code());
            t.i32(3, 0); // REQUIRED
            t.bin(4, c.name.as_bytes());
            match c.logical {
                Logical::String => {
                    t.i32(6, 0); // converted type UTF8
                    t.begin(Some(10));
                    t.begin(Some(1)); // STRING
                    t.end();
                    t.end();
                }
                Logical::TimestampNanos => {
                    t.begin(Some(10));
                    t.begin(Some(8)); // TIMESTAMP
                    t.bool_true(1); // isAdjustedToUTC
                    t.begin(Some(2)); // unit
                    t.begin(Some(3)); // NANOS
                    t.end();
                    t.end();
                    t.end();
                    t.end();
                }
                Logical::None => {}
            }
            t.end();
        }
        t.i64(3, self.total_rows as i64);
        t.list(4, T_STRUCT, self.groups.len());
        for g in &self.groups {
            t.begin(None);
            t.list(1, T_STRUCT, g.chunks.len());
            for (c, m) in COLUMNS.iter().zip(&g.chunks) {
                t.begin(None); // ColumnChunk
                t.i64(2, m.offset as i64);
                t.begin(Some(3)); // ColumnMetaData
                t.i32(1, c.phys.code());
                t.list(2, T_I32, 2);
                t.zig(0); // PLAIN
                t.zig(3); // RLE
                t.list(3, T_BINARY, 1);
                t.raw_bin(c.name.as_bytes());
                t.i32(4, 6); // ZSTD
                t.i64(5, g.rows as i64);
                t.i64(6, m.uncompressed as i64);
                t.i64(7, m.compressed as i64);
                t.i64(9, m.offset as i64);
                t.end();
                t.end();
            }
            t.i64(2, g.bytes as i64);
            t.i64(3, g.rows as i64);
            t.end();
        }
        t.bin(6, b"qulight");
        t.out.push(0);
        out.extend_from_slice(&t.out);
        out.extend_from_slice(&u32::try_from(t.out.len()).unwrap_or(0).to_le_bytes());
        out.extend_from_slice(MAGIC);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "test code fails loudly")]
    use super::*;

    #[test]
    fn thrift_compact_basics() {
        let mut t = Thrift::default();
        t.i32(1, 1);
        t.i64(3, -2);
        t.bin(20, b"ab");
        t.out.push(0);
        // field 1 i32 (delta 1): 0x15, zigzag(1) = 2; field 3 i64 (delta 2): 0x26,
        // zigzag(-2) = 3; field 20 binary (delta 17): long form 0x08, zigzag(20) = 40.
        assert_eq!(t.out, [0x15, 2, 0x26, 3, 0x08, 40, 2, b'a', b'b', 0]);
    }

    #[test]
    fn file_frame() {
        let mut w = Writer::new();
        let mut out = Vec::new();
        w.begin(&mut out);
        for i in 0..3u64 {
            let r = SharedSpan {
                rec: SpanRecord {
                    start: i,
                    name: format!("s{i}"),
                    ..SpanRecord::default()
                },
                items: Vec::new(),
            };
            w.span(&r, &mut CleanCache::default(), &mut out).unwrap();
        }
        w.finish(&mut out).unwrap();
        assert_eq!(&out[..4], MAGIC);
        assert_eq!(&out[out.len() - 4..], MAGIC);
        let n = u32::from_le_bytes(out[out.len() - 8..out.len() - 4].try_into().unwrap());
        assert!((n as usize) < out.len());
    }
}
