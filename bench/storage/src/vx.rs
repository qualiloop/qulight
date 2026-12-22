//! Vortex: one span file per day (and one message file per day in the dedup layout), built
//! from the same Arrow batches as the Parquet store and written with the "compact" `BtrBlocks`
//! preset, which keeps zstd for strings and binary (FSST, `FastLanes` and dictionaries are in
//! every preset). Ids are written as variable binary so they can be filtered with a literal.
//!
//! Lookups open every file once (footer and layout in memory) and scan with an equality
//! filter, which Vortex prunes with its zone statistics.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufWriter};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arrow_array::builder::BinaryBuilder;
use arrow_array::{Array, ArrayRef, FixedSizeBinaryArray, ListArray, RecordBatch};
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use serde_json::json;
use vortex::VortexSessionDefault;
use vortex::array::ArrayRef as VxArray;
use vortex::arrow::ArrowSessionExt;
use vortex::compressor::BtrBlocksCompressorBuilder;
use vortex::expr::{col, eq, lit, or_collect};
use vortex::file::{
    OpenOptionsSessionExt, VortexFile, WriteOptionsSessionExt, WriteStrategyBuilder,
};
use vortex::io::runtime::BlockingRuntime;
use vortex::io::runtime::current::CurrentThreadRuntime;
use vortex::io::session::RuntimeSessionExt;
use vortex::scalar::Scalar;
use vortex::session::VortexSession;

use crate::pq::{self, batches_to_recs};
use crate::rec::{HASH_LEN, Hash, Rec, hash};
use crate::store::{Layout, Query, Seen, Sink, Writer, emit};

const BATCH: usize = 1_024;

fn verr(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(e.to_string())
}

/// `FixedSizeBinary` columns become Binary; list items too.
fn to_var_binary(batch: &RecordBatch) -> io::Result<RecordBatch> {
    let mut fields = Vec::new();
    let mut cols: Vec<ArrayRef> = Vec::new();
    for (f, c) in batch.schema().fields().iter().zip(batch.columns()) {
        match f.data_type() {
            DataType::FixedSizeBinary(_) => {
                let a = c
                    .as_any()
                    .downcast_ref::<FixedSizeBinaryArray>()
                    .ok_or_else(|| verr("fsb"))?;
                let mut b = BinaryBuilder::new();
                for v in a {
                    b.append_value(v.unwrap_or_default());
                }
                fields.push(Field::new(f.name(), DataType::Binary, false));
                cols.push(Arc::new(b.finish()));
            }
            DataType::List(_) => {
                let l = c
                    .as_any()
                    .downcast_ref::<ListArray>()
                    .ok_or_else(|| verr("list"))?;
                let inner = l
                    .values()
                    .as_any()
                    .downcast_ref::<FixedSizeBinaryArray>()
                    .ok_or_else(|| verr("list items"))?;
                let mut b = BinaryBuilder::new();
                for v in inner {
                    b.append_value(v.unwrap_or_default());
                }
                let item = Arc::new(Field::new("item", DataType::Binary, false));
                let nl = ListArray::try_new(
                    item.clone(),
                    l.offsets().clone(),
                    Arc::new(b.finish()),
                    None,
                )
                .map_err(verr)?;
                fields.push(Field::new(f.name(), DataType::List(item), false));
                cols.push(Arc::new(nl));
            }
            _ => {
                fields.push(f.as_ref().clone());
                cols.push(c.clone());
            }
        }
    }
    RecordBatch::try_new(Arc::new(Schema::new(fields)), cols).map_err(verr)
}

struct FileWriter {
    path: PathBuf,
    chunks: Vec<VxArray>,
    schema: Option<SchemaRef>,
}

impl FileWriter {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            chunks: Vec::new(),
            schema: None,
        }
    }

    fn push(&mut self, session: &VortexSession, batch: &RecordBatch) -> io::Result<()> {
        let b = to_var_binary(batch)?;
        let schema = b.schema();
        let a = session
            .arrow()
            .from_arrow_record_batch(b, &schema)
            .map_err(verr)?;
        self.schema = Some(schema);
        self.chunks.push(a);
        Ok(())
    }

    fn finish(self, session: &VortexSession, rt: &CurrentThreadRuntime) -> io::Result<()> {
        let Some(schema) = self.schema else {
            return Ok(());
        };
        let dtype = session.arrow().from_arrow_schema(&schema).map_err(verr)?;
        let strategy = WriteStrategyBuilder::from_session(session)
            .with_btrblocks_builder(
                BtrBlocksCompressorBuilder::from_session(session).with_compact(),
            )
            .build();
        let f = BufWriter::new(File::create(&self.path)?);
        let mut w = session
            .write_options()
            .with_strategy(strategy)
            .blocking(rt)
            .writer(f, dtype);
        for c in self.chunks {
            w.push(c).map_err(verr)?;
        }
        w.finish().map_err(verr)?;
        Ok(())
    }
}

/// The writer. Vortex writes a file in one pass over its chunks, so a day's arrays are
/// kept (in Vortex's in-memory form) until the day is sealed.
pub struct VortexWriter {
    dir: PathBuf,
    layout: Layout,
    rt: CurrentThreadRuntime,
    session: VortexSession,
    seen: Seen,
    spans: Option<FileWriter>,
    msgs: Option<FileWriter>,
    span_buf: Vec<Rec>,
    msg_buf: Vec<(Hash, Vec<u8>)>,
    schema: SchemaRef,
}

impl VortexWriter {
    /// A new store in `dir`. `level` is unused: the compact preset picks zstd levels itself.
    pub fn create(dir: &Path, layout: Layout, _level: i32) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let rt = CurrentThreadRuntime::new();
        let session = VortexSession::default().with_handle(rt.handle());
        Ok(Self {
            dir: dir.to_path_buf(),
            layout,
            rt,
            session,
            seen: Seen::default(),
            spans: None,
            msgs: None,
            span_buf: Vec::new(),
            msg_buf: Vec::new(),
            schema: pq::span_schema(layout),
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.span_buf.is_empty() {
            let b = pq::span_batch(&self.span_buf, self.layout, &self.schema)?;
            self.span_buf.clear();
            if let Some(w) = &mut self.spans {
                w.push(&self.session, &b)?;
            }
        }
        if !self.msg_buf.is_empty() {
            let b = pq::msg_batch(&mut self.msg_buf)?;
            if let Some(w) = &mut self.msgs {
                w.push(&self.session, &b)?;
            }
        }
        Ok(())
    }
}

impl Writer for VortexWriter {
    fn begin_day(&mut self, day: u64) -> io::Result<()> {
        self.spans = Some(FileWriter::new(
            self.dir.join(format!("spans-{day}.vortex")),
        ));
        if self.layout == Layout::Dedup {
            self.msgs = Some(FileWriter::new(self.dir.join(format!("msgs-{day}.vortex"))));
        }
        Ok(())
    }

    fn push(&mut self, rec: &Rec) -> io::Result<()> {
        if self.layout == Layout::Dedup {
            for it in &rec.items {
                let h = hash(it);
                if self.seen.insert(h) {
                    self.msg_buf.push((h, it.clone()));
                }
            }
        }
        self.span_buf.push(rec.clone());
        if self.span_buf.len() >= BATCH || self.msg_buf.len() >= BATCH {
            self.flush()?;
        }
        Ok(())
    }

    fn end_day(&mut self) -> io::Result<()> {
        self.flush()?;
        if let Some(w) = self.spans.take() {
            w.finish(&self.session, &self.rt)?;
        }
        if let Some(w) = self.msgs.take() {
            w.finish(&self.session, &self.rt)?;
        }
        Ok(())
    }

    fn finish(&mut self) -> io::Result<serde_json::Value> {
        Ok(json!({"preset": "compact", "distinct_items": self.seen.len()}))
    }
}

/// The reader.
pub struct VortexQuery {
    rt: CurrentThreadRuntime,
    layout: Layout,
    spans: Vec<VortexFile>,
    msgs: Vec<VortexFile>,
}

fn bin_lit(b: &[u8]) -> vortex::expr::Expression {
    lit(Scalar::from(b))
}

impl VortexQuery {
    /// Opens the store in `dir`.
    pub fn open(dir: &Path, layout: Layout) -> io::Result<Self> {
        let rt = CurrentThreadRuntime::new();
        let session = VortexSession::default().with_handle(rt.handle());
        let mut spans = Vec::new();
        let mut msgs = Vec::new();
        let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)?
            .filter_map(Result::ok)
            .map(|e| e.path())
            .collect();
        paths.sort();
        for p in paths {
            let name = p
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_owned();
            let f = rt
                .block_on(session.open_options().open_path(&p))
                .map_err(verr)?;
            if name.starts_with("spans-") {
                spans.push(f);
            } else if name.starts_with("msgs-") {
                msgs.push(f);
            }
        }
        Ok(Self {
            rt,
            layout,
            spans,
            msgs,
        })
    }

    fn scan(
        &self,
        f: &VortexFile,
        filter: &vortex::expr::Expression,
    ) -> io::Result<Vec<RecordBatch>> {
        let bound = filter.bind(f.dtype()).map_err(verr)?;
        let schema = f
            .session()
            .arrow()
            .to_arrow_schema(f.dtype())
            .map_err(verr)?;
        let reader = f
            .scan()
            .map_err(verr)?
            .with_filter(bound)
            .into_record_batch_reader(Arc::new(schema), &self.rt)
            .map_err(verr)?;
        reader
            .filter_map(|b| match b {
                Ok(b) if b.num_rows() == 0 => None,
                other => Some(other.map_err(verr)),
            })
            .collect()
    }

    fn lookup(&self, filter: &vortex::expr::Expression) -> io::Result<Vec<Rec>> {
        let mut batches = Vec::new();
        for f in &self.spans {
            batches.extend(self.scan(f, filter)?);
        }
        batches_to_recs(&batches, self.layout, &mut |need| self.messages(need))
    }

    fn messages(&self, need: &HashSet<Hash>) -> io::Result<HashMap<Hash, Vec<u8>>> {
        let mut found = HashMap::new();
        for f in &self.msgs {
            let missing: Vec<Hash> = need
                .iter()
                .filter(|h| !found.contains_key(*h))
                .copied()
                .collect();
            let Some(filter) = or_collect(missing.iter().map(|h| eq(col("hash"), bin_lit(h))))
            else {
                break;
            };
            for b in self.scan(f, &filter)? {
                let h = b.column_by_name("hash").ok_or_else(|| verr("hash"))?;
                let body = b.column_by_name("body").ok_or_else(|| verr("body"))?;
                for i in 0..b.num_rows() {
                    let mut k = [0u8; HASH_LEN];
                    k.copy_from_slice(pq::bin_at(h.as_ref(), i)?);
                    found.insert(k, pq::bin_at(body.as_ref(), i)?.to_vec());
                }
            }
        }
        Ok(found)
    }
}

impl Query for VortexQuery {
    fn trace(&mut self, id: &[u8; 16], sink: &mut Sink<'_>) -> io::Result<()> {
        let recs = self.lookup(&eq(col("trace_id"), bin_lit(id)))?;
        emit(recs, sink)
    }

    fn session(&mut self, id: &str, sink: &mut Sink<'_>) -> io::Result<()> {
        let recs = self.lookup(&eq(col("session"), lit(id)))?;
        emit(recs, sink)
    }
}
