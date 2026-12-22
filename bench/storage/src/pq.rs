//! Parquet via arrow-rs: one span file per day, rows sorted by session, trace and start,
//! zstd, dictionary encoding, bloom filters on trace and session id, page statistics and
//! the page index. In the dedup layout spans keep a list of content hashes and the items
//! go once into a per-day message file with a bloom filter on the hash.
//!
//! Lookups keep every file's footer and bloom filters in memory, prune row groups with
//! the bloom filters (and session min/max statistics), then read the matching rows with a
//! row filter, so only pages that hold them are decoded.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arrow_array::builder::{
    BinaryBuilder, FixedSizeBinaryBuilder, Float64Builder, ListBuilder, StringBuilder,
    UInt8Builder, UInt64Builder,
};
use arrow_array::{
    Array, ArrayRef, BinaryArray, BooleanArray, FixedSizeBinaryArray, Float64Array, ListArray,
    RecordBatch, StringArray, UInt8Array, UInt64Array,
};
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use parquet::arrow::ArrowWriter;
use parquet::arrow::ProjectionMask;
use parquet::arrow::arrow_reader::{
    ArrowPredicateFn, ArrowReaderMetadata, ArrowReaderOptions, ParquetRecordBatchReaderBuilder,
    RowFilter,
};
use parquet::basic::{Compression, ZstdLevel};
use parquet::bloom_filter::Sbbf;
use parquet::file::properties::{EnabledStatistics, WriterProperties};
use parquet::schema::types::ColumnPath;
use serde_json::json;

use crate::rec::{HASH_LEN, Hash, Rec, STRING_FIELDS, hash};
use crate::store::{Layout, Query, Seen, Sink, Writer};

/// Most rows per row group. Row groups are also cut by bytes (`cap_bytes`), see
/// [`ParquetWriter::create`].
const ROW_GROUP: usize = 8_192;
/// Most rows per record batch handed to the writer.
const BATCH: usize = 1_024;
/// Rows per batch when reading, so a lookup holds few decoded rows at a time.
const READ_BATCH: usize = 64;

fn perr(e: impl std::error::Error + Send + Sync + 'static) -> io::Error {
    io::Error::other(e)
}

/// Arrow schema of the span files.
pub fn span_schema(layout: Layout) -> SchemaRef {
    let mut f = vec![
        Field::new("trace_id", DataType::FixedSizeBinary(16), false),
        Field::new("span_id", DataType::FixedSizeBinary(8), false),
        Field::new("parent_id", DataType::FixedSizeBinary(8), false),
    ];
    for s in STRING_FIELDS {
        f.push(Field::new(s, DataType::Utf8, false));
    }
    f.push(Field::new("span_kind", DataType::UInt8, false));
    f.push(Field::new("status", DataType::UInt8, false));
    f.push(Field::new("start", DataType::UInt64, false));
    f.push(Field::new("end", DataType::UInt64, false));
    for t in [
        "input_tokens",
        "output_tokens",
        "cache_read",
        "cache_write",
        "reasoning",
    ] {
        f.push(Field::new(t, DataType::UInt64, false));
    }
    f.push(Field::new("cost", DataType::Float64, false));
    f.push(Field::new("attrs", DataType::Utf8, false));
    match layout {
        Layout::Raw => f.push(Field::new("content", DataType::Binary, false)),
        Layout::Dedup => f.push(Field::new(
            "refs",
            DataType::List(Arc::new(Field::new(
                "item",
                DataType::FixedSizeBinary(HASH_LEN as i32),
                false,
            ))),
            false,
        )),
    }
    Arc::new(Schema::new(f))
}

fn msg_schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new("hash", DataType::FixedSizeBinary(HASH_LEN as i32), false),
        Field::new("body", DataType::Binary, false),
    ]))
}

fn props(level: i32, bloom: &[&str]) -> io::Result<WriterProperties> {
    let mut b = WriterProperties::builder()
        .set_compression(Compression::ZSTD(ZstdLevel::try_new(level).map_err(perr)?))
        .set_dictionary_enabled(true)
        .set_max_row_group_row_count(Some(ROW_GROUP))
        .set_statistics_enabled(EnabledStatistics::Page);
    for c in bloom {
        let p = ColumnPath::from(*c);
        b = b
            .set_column_bloom_filter_enabled(p.clone(), true)
            .set_column_bloom_filter_fpp(p.clone(), 0.01)
            .set_column_bloom_filter_max_ndv(p, ROW_GROUP as u64);
    }
    Ok(b.build())
}

/// Builds a span batch.
pub fn span_batch(recs: &[Rec], layout: Layout, schema: &SchemaRef) -> io::Result<RecordBatch> {
    let n = recs.len();
    let mut tid = FixedSizeBinaryBuilder::with_capacity(n, 16);
    let mut sid = FixedSizeBinaryBuilder::with_capacity(n, 8);
    let mut pid = FixedSizeBinaryBuilder::with_capacity(n, 8);
    let mut strs: Vec<StringBuilder> = (0..8).map(|_| StringBuilder::new()).collect();
    let mut kind = UInt8Builder::with_capacity(n);
    let mut status = UInt8Builder::with_capacity(n);
    let mut start = UInt64Builder::with_capacity(n);
    let mut end = UInt64Builder::with_capacity(n);
    let mut toks: Vec<UInt64Builder> = (0..5).map(|_| UInt64Builder::with_capacity(n)).collect();
    let mut cost = Float64Builder::with_capacity(n);
    let mut attrs = StringBuilder::new();
    let mut content = BinaryBuilder::new();
    let mut refs =
        ListBuilder::new(FixedSizeBinaryBuilder::new(HASH_LEN as i32)).with_field(Arc::new(
            Field::new("item", DataType::FixedSizeBinary(HASH_LEN as i32), false),
        ));
    for r in recs {
        tid.append_value(r.trace_id).map_err(perr)?;
        sid.append_value(r.span_id).map_err(perr)?;
        pid.append_value(r.parent_id).map_err(perr)?;
        for (b, s) in strs.iter_mut().zip(r.strings()) {
            b.append_value(s);
        }
        kind.append_value(r.span_kind);
        status.append_value(r.status);
        start.append_value(r.start);
        end.append_value(r.end);
        for (b, t) in toks.iter_mut().zip(r.tokens) {
            b.append_value(t);
        }
        cost.append_value(r.cost);
        attrs.append_value(&r.attrs);
        match layout {
            Layout::Raw => content.append_value(r.content_json()),
            Layout::Dedup => {
                for h in r.hashes() {
                    refs.values().append_value(h).map_err(perr)?;
                }
                refs.append(true);
            }
        }
    }
    let mut cols: Vec<ArrayRef> = vec![
        Arc::new(tid.finish()),
        Arc::new(sid.finish()),
        Arc::new(pid.finish()),
    ];
    cols.extend(strs.iter_mut().map(|b| Arc::new(b.finish()) as ArrayRef));
    cols.push(Arc::new(kind.finish()));
    cols.push(Arc::new(status.finish()));
    cols.push(Arc::new(start.finish()));
    cols.push(Arc::new(end.finish()));
    cols.extend(toks.iter_mut().map(|b| Arc::new(b.finish()) as ArrayRef));
    cols.push(Arc::new(cost.finish()));
    cols.push(Arc::new(attrs.finish()));
    cols.push(match layout {
        Layout::Raw => Arc::new(content.finish()),
        Layout::Dedup => Arc::new(refs.finish()),
    });
    RecordBatch::try_new(schema.clone(), cols).map_err(perr)
}

/// The writer.
pub struct ParquetWriter {
    dir: PathBuf,
    layout: Layout,
    level: i32,
    seen: Seen,
    spans: Option<ArrowWriter<File>>,
    msgs: Option<ArrowWriter<File>>,
    span_buf: Vec<Rec>,
    msg_buf: Vec<(Hash, Vec<u8>)>,
    msg_buf_bytes: usize,
    span_buf_bytes: usize,
    schema: SchemaRef,
    /// Row groups are closed once the writer holds this many bytes for them, and record
    /// batches are handed over at a quarter of it.
    cap_bytes: usize,
    distinct: usize,
    row_groups: usize,
}

impl ParquetWriter {
    /// A new store in `dir`. Dedup scope is one day: the seen set is reset per day.
    pub fn create(dir: &Path, layout: Layout, level: i32, cap_bytes: usize) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        Ok(Self {
            dir: dir.to_path_buf(),
            layout,
            level,
            msg_buf_bytes: 0,
            span_buf_bytes: 0,
            cap_bytes,
            distinct: 0,
            row_groups: 0,
            seen: Seen::default(),
            spans: None,
            msgs: None,
            span_buf: Vec::new(),
            msg_buf: Vec::new(),
            schema: span_schema(layout),
        })
    }

    fn flush_spans(&mut self) -> io::Result<()> {
        if self.span_buf.is_empty() {
            return Ok(());
        }
        let b = span_batch(&self.span_buf, self.layout, &self.schema)?;
        self.span_buf.clear();
        self.span_buf_bytes = 0;
        if let Some(w) = &mut self.spans {
            w.write(&b).map_err(perr)?;
            if w.in_progress_size() >= self.cap_bytes {
                w.flush().map_err(perr)?;
                self.row_groups += 1;
            }
        }
        Ok(())
    }

    fn flush_msgs(&mut self) -> io::Result<()> {
        if self.msg_buf.is_empty() {
            return Ok(());
        }
        let b = msg_batch(&mut self.msg_buf)?;
        self.msg_buf_bytes = 0;
        if let Some(w) = &mut self.msgs {
            w.write(&b).map_err(perr)?;
            if w.in_progress_size() >= self.cap_bytes {
                w.flush().map_err(perr)?;
                self.row_groups += 1;
            }
        }
        Ok(())
    }
}

/// Builds a message batch, draining `buf`.
pub fn msg_batch(buf: &mut Vec<(Hash, Vec<u8>)>) -> io::Result<RecordBatch> {
    let mut h = FixedSizeBinaryBuilder::with_capacity(buf.len(), HASH_LEN as i32);
    let mut body = BinaryBuilder::new();
    for (k, v) in buf.drain(..) {
        h.append_value(k).map_err(perr)?;
        body.append_value(v);
    }
    RecordBatch::try_new(
        msg_schema(),
        vec![Arc::new(h.finish()), Arc::new(body.finish())],
    )
    .map_err(perr)
}

impl Writer for ParquetWriter {
    fn begin_day(&mut self, day: u64) -> io::Result<()> {
        self.distinct += self.seen.len();
        self.seen.reset();
        let f = File::create(self.dir.join(format!("spans-{day}.parquet")))?;
        self.spans = Some(
            ArrowWriter::try_new(
                f,
                self.schema.clone(),
                Some(props(self.level, &["trace_id", "session"])?),
            )
            .map_err(perr)?,
        );
        if self.layout == Layout::Dedup {
            let f = File::create(self.dir.join(format!("msgs-{day}.parquet")))?;
            self.msgs = Some(
                ArrowWriter::try_new(f, msg_schema(), Some(props(self.level, &["hash"])?))
                    .map_err(perr)?,
            );
        }
        Ok(())
    }

    fn push(&mut self, rec: &Rec) -> io::Result<()> {
        if self.layout == Layout::Dedup {
            for it in &rec.items {
                let h = hash(it);
                if self.seen.insert(h) {
                    self.msg_buf_bytes += it.len() + HASH_LEN;
                    self.msg_buf.push((h, it.clone()));
                    if self.msg_buf.len() >= BATCH || self.msg_buf_bytes >= self.cap_bytes / 4 {
                        self.flush_msgs()?;
                    }
                }
            }
        }
        self.span_buf_bytes += rec.attrs.len() + rec.content_bytes() + 200;
        self.span_buf.push(rec.clone());
        if self.span_buf.len() >= BATCH || self.span_buf_bytes >= self.cap_bytes / 4 {
            self.flush_spans()?;
        }
        Ok(())
    }

    fn end_day(&mut self) -> io::Result<()> {
        self.flush_spans()?;
        self.flush_msgs()?;
        if let Some(w) = self.spans.take() {
            w.close().map_err(perr)?;
        }
        if let Some(w) = self.msgs.take() {
            w.close().map_err(perr)?;
        }
        Ok(())
    }

    fn finish(&mut self) -> io::Result<serde_json::Value> {
        Ok(json!({
            "row_group_rows": ROW_GROUP,
            "cap_bytes": self.cap_bytes,
            "row_groups_cut_by_bytes": self.row_groups,
            "distinct_items": self.distinct + self.seen.len(),
            "dedup_scope": "day",
        }))
    }
}

/// One open file: footer, page index and the key column's bloom filter per row group.
struct OpenFile {
    file: File,
    meta: ArrowReaderMetadata,
    blooms: Vec<Option<Sbbf>>,
    key_col: usize,
}

impl OpenFile {
    fn open(path: &Path, key: &str) -> io::Result<Self> {
        let f = File::open(path)?;
        let meta = ArrowReaderMetadata::load(
            &f,
            ArrowReaderOptions::new()
                .with_page_index_policy(parquet::file::metadata::PageIndexPolicy::Optional),
        )
        .map_err(perr)?;
        let key_col = meta.schema().index_of(key).map_err(perr)?;
        let b = ParquetRecordBatchReaderBuilder::new_with_metadata(f, meta.clone());
        let mut blooms = Vec::new();
        for rg in 0..meta.metadata().num_row_groups() {
            blooms.push(
                b.get_row_group_column_bloom_filter(rg, key_col)
                    .map_err(perr)?,
            );
        }
        Ok(Self {
            file: File::open(path)?,
            meta,
            blooms,
            key_col,
        })
    }

    /// Row groups whose bloom filter on `col` may hold any of `keys`.
    fn groups(&self, keys: &[&[u8]]) -> Vec<usize> {
        (0..self.blooms.len())
            .filter(|&rg| {
                self.blooms[rg]
                    .as_ref()
                    .is_none_or(|b| keys.iter().any(|k| b.check(*k)))
            })
            .collect()
    }

    /// Reads the rows of `groups` where `pred` holds on column `col`, all at once.
    fn read(
        &self,
        groups: Vec<usize>,
        col: usize,
        pred: impl FnMut(&dyn Array) -> BooleanArray + Send + 'static,
    ) -> io::Result<Vec<RecordBatch>> {
        match self.stream(groups, col, pred)? {
            None => Ok(Vec::new()),
            Some(r) => r.collect::<Result<Vec<_>, _>>().map_err(perr),
        }
    }

    /// Reads the rows of `groups` where `pred` holds on column `col`, [`READ_BATCH`] rows
    /// at a time.
    fn stream(
        &self,
        groups: Vec<usize>,
        col: usize,
        pred: impl FnMut(&dyn Array) -> BooleanArray + Send + 'static,
    ) -> io::Result<Option<parquet::arrow::arrow_reader::ParquetRecordBatchReader>> {
        if groups.is_empty() {
            return Ok(None);
        }
        // A duplicate of the open handle: no new open (and no virus scan) per lookup.
        let f = self.file.try_clone()?;
        let schema = self.meta.parquet_schema();
        let mask = ProjectionMask::roots(schema, [col]);
        let mut pred = pred;
        let filter =
            ArrowPredicateFn::new(mask, move |b: RecordBatch| Ok(pred(b.column(0).as_ref())));
        let reader = ParquetRecordBatchReaderBuilder::new_with_metadata(f, self.meta.clone())
            .with_row_groups(groups)
            .with_row_filter(RowFilter::new(vec![Box::new(filter)]))
            .with_batch_size(READ_BATCH)
            .build()
            .map_err(perr)?;
        Ok(Some(reader))
    }
}

/// Fetches content items by hash.
pub type Fetch<'a> = dyn FnMut(&HashSet<Hash>) -> io::Result<HashMap<Hash, Vec<u8>>> + 'a;

/// A fixed-size or variable binary column value.
pub fn bin_at(a: &dyn Array, i: usize) -> io::Result<&[u8]> {
    if let Some(a) = a.as_any().downcast_ref::<FixedSizeBinaryArray>() {
        return Ok(a.value(i));
    }
    if let Some(a) = a.as_any().downcast_ref::<BinaryArray>() {
        return Ok(a.value(i));
    }
    if let Some(a) = a.as_any().downcast_ref::<arrow_array::BinaryViewArray>() {
        return Ok(a.value(i));
    }
    Err(io::Error::other(format!(
        "unexpected binary type {}",
        a.data_type()
    )))
}

/// A string column value (plain or view).
pub fn str_at(a: &dyn Array, i: usize) -> io::Result<&str> {
    if let Some(a) = a.as_any().downcast_ref::<StringArray>() {
        return Ok(a.value(i));
    }
    if let Some(a) = a.as_any().downcast_ref::<arrow_array::StringViewArray>() {
        return Ok(a.value(i));
    }
    Err(io::Error::other(format!(
        "unexpected string type {}",
        a.data_type()
    )))
}

fn any<'a>(b: &'a RecordBatch, name: &str) -> io::Result<&'a dyn Array> {
    b.column_by_name(name)
        .map(AsRef::as_ref)
        .ok_or_else(|| io::Error::other(format!("column {name}")))
}

/// Turns span batches back into records; in the dedup layout content comes from `fetch`.
pub fn batches_to_recs(
    batches: &[RecordBatch],
    layout: Layout,
    fetch: &mut Fetch<'_>,
) -> io::Result<Vec<Rec>> {
    let mut out = Vec::new();
    let mut wanted: Vec<Vec<Hash>> = Vec::new();
    for b in batches {
        let tid = any(b, "trace_id")?;
        let sid = any(b, "span_id")?;
        let pid = any(b, "parent_id")?;
        let strs: Vec<&dyn Array> = STRING_FIELDS
            .iter()
            .map(|s| any(b, s))
            .collect::<io::Result<_>>()?;
        let kind = col::<UInt8Array>(b, "span_kind")?;
        let status = col::<UInt8Array>(b, "status")?;
        let start = col::<UInt64Array>(b, "start")?;
        let end = col::<UInt64Array>(b, "end")?;
        let toks: Vec<&UInt64Array> = [
            "input_tokens",
            "output_tokens",
            "cache_read",
            "cache_write",
            "reasoning",
        ]
        .iter()
        .map(|s| col::<UInt64Array>(b, s))
        .collect::<io::Result<_>>()?;
        let cost = col::<Float64Array>(b, "cost")?;
        let attrs = any(b, "attrs")?;
        for i in 0..b.num_rows() {
            let mut r = Rec::empty();
            r.trace_id.copy_from_slice(bin_at(tid, i)?);
            r.span_id.copy_from_slice(bin_at(sid, i)?);
            r.parent_id.copy_from_slice(bin_at(pid, i)?);
            r.set_strings(
                strs.iter()
                    .map(|a| str_at(*a, i).map(str::to_owned))
                    .collect::<io::Result<_>>()?,
            );
            r.span_kind = kind.value(i);
            r.status = status.value(i);
            r.start = start.value(i);
            r.end = end.value(i);
            for (t, a) in r.tokens.iter_mut().zip(&toks) {
                *t = a.value(i);
            }
            r.cost = cost.value(i);
            str_at(attrs, i)?.clone_into(&mut r.attrs);
            match layout {
                Layout::Raw => {
                    r.items = Rec::items_from_json(bin_at(any(b, "content")?, i)?)?;
                }
                Layout::Dedup => {
                    let l = col::<ListArray>(b, "refs")?.value(i);
                    let mut hs = Vec::with_capacity(l.len());
                    for k in 0..l.len() {
                        let mut x = [0u8; HASH_LEN];
                        x.copy_from_slice(bin_at(l.as_ref(), k)?);
                        hs.push(x);
                    }
                    wanted.push(hs);
                }
            }
            out.push(r);
        }
    }
    if layout == Layout::Dedup {
        let need: HashSet<Hash> = wanted.iter().flatten().copied().collect();
        let found = fetch(&need)?;
        for (r, hs) in out.iter_mut().zip(wanted) {
            r.items = hs
                .iter()
                .map(|h| {
                    found
                        .get(h)
                        .cloned()
                        .ok_or_else(|| io::Error::other("missing message"))
                })
                .collect::<io::Result<_>>()?;
        }
    }
    Ok(out)
}

/// The reader.
pub struct ParquetQuery {
    layout: Layout,
    spans: Vec<OpenFile>,
    msgs: Vec<OpenFile>,
}

fn files(dir: &Path, prefix: &str) -> io::Result<Vec<PathBuf>> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(prefix))
        })
        .collect();
    v.sort();
    Ok(v)
}

fn col<'a, T: 'static>(b: &'a RecordBatch, name: &str) -> io::Result<&'a T> {
    b.column_by_name(name)
        .and_then(|c| c.as_any().downcast_ref::<T>())
        .ok_or_else(|| io::Error::other(format!("column {name}")))
}

fn fsb_eq(key: Vec<u8>) -> impl FnMut(&dyn Array) -> BooleanArray + Send + 'static {
    move |a| {
        let a = a.as_any().downcast_ref::<FixedSizeBinaryArray>();
        a.map_or_else(
            || BooleanArray::from(Vec::<bool>::new()),
            |a| a.iter().map(|v| Some(v == Some(&key[..]))).collect(),
        )
    }
}

impl ParquetQuery {
    /// Opens the store in `dir`.
    pub fn open(dir: &Path, layout: Layout) -> io::Result<Self> {
        let spans = files(dir, "spans-")?
            .into_iter()
            .map(|p| OpenFile::open(&p, "trace_id"))
            .collect::<io::Result<_>>()?;
        let msgs = files(dir, "msgs-")?
            .into_iter()
            .map(|p| OpenFile::open(&p, "hash"))
            .collect::<io::Result<_>>()?;
        Ok(Self {
            layout,
            spans,
            msgs,
        })
    }

    fn to_recs(&self, batches: &[RecordBatch]) -> io::Result<Vec<Rec>> {
        batches_to_recs(batches, self.layout, &mut |need| self.messages(need))
    }

    /// Builds and hands over the records of one small batch at a time, so only one
    /// batch's rows and content are held.
    fn emit_batches(
        &self,
        rd: parquet::arrow::arrow_reader::ParquetRecordBatchReader,
        sink: &mut Sink<'_>,
    ) -> io::Result<()> {
        for b in rd {
            let b = b.map_err(perr)?;
            for r in self.to_recs(std::slice::from_ref(&b))? {
                sink(r)?;
            }
        }
        Ok(())
    }

    fn messages(&self, need: &HashSet<Hash>) -> io::Result<HashMap<Hash, Vec<u8>>> {
        let mut found = HashMap::new();
        for f in &self.msgs {
            let missing: Vec<Hash> = need
                .iter()
                .filter(|h| !found.contains_key(*h))
                .copied()
                .collect();
            if missing.is_empty() {
                break;
            }
            let keys: Vec<&[u8]> = missing.iter().map(|h| &h[..]).collect();
            let groups = f.groups(&keys);
            let set: HashSet<Hash> = missing.iter().copied().collect();
            let batches = f.read(groups, f.key_col, move |a| {
                let a = a.as_any().downcast_ref::<FixedSizeBinaryArray>();
                a.map_or_else(
                    || BooleanArray::from(Vec::<bool>::new()),
                    |a| {
                        a.iter()
                            .map(|v| Some(v.is_some_and(|v| set.contains(v))))
                            .collect()
                    },
                )
            })?;
            for b in &batches {
                let h = col::<FixedSizeBinaryArray>(b, "hash")?;
                let body = col::<BinaryArray>(b, "body")?;
                for i in 0..b.num_rows() {
                    let mut k = [0u8; HASH_LEN];
                    k.copy_from_slice(h.value(i));
                    found.insert(k, body.value(i).to_vec());
                }
            }
        }
        Ok(found)
    }
}

impl Query for ParquetQuery {
    fn trace(&mut self, id: &[u8; 16], sink: &mut Sink<'_>) -> io::Result<()> {
        for f in &self.spans {
            let groups = f.groups(&[&id[..]]);
            if let Some(rd) = f.stream(groups, f.key_col, fsb_eq(id.to_vec()))? {
                self.emit_batches(rd, sink)?;
            }
        }
        Ok(())
    }

    fn session(&mut self, id: &str, sink: &mut Sink<'_>) -> io::Result<()> {
        for f in &self.spans {
            let scol = f.meta.schema().index_of("session").map_err(perr)?;
            let md = f.meta.metadata();
            // Rows are sorted by session, so min/max statistics prune most row groups;
            // bloom filters on session were written too, but trace id is the cached one.
            let groups: Vec<usize> = (0..md.num_row_groups())
                .filter(|&rg| {
                    md.row_group(rg)
                        .column(scol)
                        .statistics()
                        .and_then(|s| Some((s.min_bytes_opt()?, s.max_bytes_opt()?)))
                        .is_none_or(|(lo, hi)| lo <= id.as_bytes() && id.as_bytes() <= hi)
                })
                .collect();
            let key = id.to_owned();
            let rd = f.stream(groups, scol, move |a| {
                let a = a.as_any().downcast_ref::<StringArray>();
                a.map_or_else(
                    || BooleanArray::from(Vec::<bool>::new()),
                    |a| a.iter().map(|v| Some(v == Some(key.as_str()))).collect(),
                )
            })?;
            if let Some(rd) = rd {
                self.emit_batches(rd, sink)?;
            }
        }
        Ok(())
    }
}
