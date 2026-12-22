//! SQLite with zstd and a trained dictionary per chunk (one chunk = one day), the approach
//! of the sqlite-zstd extension done in application code.
//!
//! Lookup keys (trace id, session, start) are plain indexed columns; every other field is
//! one zstd blob per row compressed with the chunk's dictionary. In the dedup layout the
//! blob holds content hashes and the items live once in a `messages` table keyed by hash.

use std::collections::HashMap;
use std::io;
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::json;

use crate::codec::Reader;
use crate::rec::{HASH_LEN, Rec, hash};
use crate::store::{Layout, Query, Seen, Sink, Writer, dir_bytes, emit, train_dict};

/// Records (or items) buffered per day before the dictionary is trained.
const TRAIN_SAMPLES: usize = 2_000;
/// Dictionary size, the zstd default.
const DICT_SIZE: usize = 110 * 1024;

fn err(e: rusqlite::Error) -> io::Error {
    io::Error::other(e)
}

/// One column-family of rows compressed with a per-day dictionary.
struct Chunked {
    pending: Vec<(Vec<u8>, Vec<u8>)>,
    pending_bytes: usize,
    dict: Option<(i64, zstd::dict::EncoderDictionary<'static>)>,
    trained: bool,
}

impl Chunked {
    fn new() -> Self {
        Self {
            pending: Vec::new(),
            pending_bytes: 0,
            dict: None,
            trained: false,
        }
    }
}

/// The writer.
pub struct SqliteWriter {
    conn: Connection,
    dir: std::path::PathBuf,
    layout: Layout,
    level: i32,
    seen: Seen,
    spans: Chunked,
    msgs: Chunked,
    pending_recs: Vec<Rec>,
    next_dict: i64,
}

fn open(dir: &Path) -> io::Result<Connection> {
    std::fs::create_dir_all(dir)?;
    Connection::open(dir.join("store.sqlite")).map_err(err)
}

impl SqliteWriter {
    /// A new store in `dir`.
    pub fn create(dir: &Path, layout: Layout, level: i32) -> io::Result<Self> {
        let conn = open(dir)?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;
             CREATE TABLE dicts(id INTEGER PRIMARY KEY, data BLOB NOT NULL);
             CREATE TABLE spans(id INTEGER PRIMARY KEY, trace_id BLOB NOT NULL, session TEXT NOT NULL,
                                start INTEGER NOT NULL, dict INTEGER NOT NULL, body BLOB NOT NULL);
             CREATE INDEX spans_trace ON spans(trace_id);
             CREATE INDEX spans_session ON spans(session, start);
             CREATE TABLE messages(hash BLOB PRIMARY KEY, dict INTEGER NOT NULL, body BLOB NOT NULL) WITHOUT ROWID;",
        )
        .map_err(err)?;
        Ok(Self {
            conn,
            dir: dir.to_path_buf(),
            layout,
            level,
            seen: Seen::default(),
            spans: Chunked::new(),
            msgs: Chunked::new(),
            pending_recs: Vec::new(),
            next_dict: 1,
        })
    }

    fn compress(&self, c: &Chunked, data: &[u8]) -> io::Result<(i64, Vec<u8>)> {
        match &c.dict {
            Some((id, d)) => {
                let mut z = zstd::bulk::Compressor::with_prepared_dictionary(d)?;
                Ok((*id, z.compress(data)?))
            }
            None => Ok((0, zstd::bulk::compress(data, self.level)?)),
        }
    }

    fn write_rows(
        &self,
        spans: bool,
        rows: &[(Vec<u8>, Vec<u8>)],
        extra: &[Rec],
    ) -> io::Result<()> {
        let c = if spans { &self.spans } else { &self.msgs };
        if spans {
            let mut st = self
                .conn
                .prepare_cached("INSERT INTO spans(trace_id, session, start, dict, body) VALUES (?1, ?2, ?3, ?4, ?5)")
                .map_err(err)?;
            for ((_, body), r) in rows.iter().zip(extra) {
                let (d, z) = self.compress(c, body)?;
                st.execute(params![&r.trace_id[..], r.session, r.start as i64, d, z])
                    .map_err(err)?;
            }
        } else {
            let mut st = self
                .conn
                .prepare_cached("INSERT INTO messages(hash, dict, body) VALUES (?1, ?2, ?3)")
                .map_err(err)?;
            for (key, body) in rows {
                let (d, z) = self.compress(c, body)?;
                st.execute(params![key, d, z]).map_err(err)?;
            }
        }
        Ok(())
    }

    fn train(&mut self, spans: bool) -> io::Result<()> {
        let level = self.level;
        let c = if spans {
            &mut self.spans
        } else {
            &mut self.msgs
        };
        c.trained = true;
        let samples: Vec<Vec<u8>> = c.pending.iter().map(|p| p.1.clone()).collect();
        if let Some(d) = train_dict(&samples, DICT_SIZE) {
            let id = self.next_dict;
            self.next_dict += 1;
            self.conn
                .execute(
                    "INSERT INTO dicts(id, data) VALUES (?1, ?2)",
                    params![id, d],
                )
                .map_err(err)?;
            let c = if spans {
                &mut self.spans
            } else {
                &mut self.msgs
            };
            c.dict = Some((id, zstd::dict::EncoderDictionary::copy(&d, level)));
        }
        Ok(())
    }

    fn add(
        &mut self,
        spans: bool,
        key: Vec<u8>,
        body: Vec<u8>,
        rec: Option<Rec>,
    ) -> io::Result<()> {
        let c = if spans {
            &mut self.spans
        } else {
            &mut self.msgs
        };
        if c.trained {
            let rows = [(key, body)];
            let extra: Vec<Rec> = rec.into_iter().collect();
            return self.write_rows(spans, &rows, &extra);
        }
        c.pending_bytes += body.len();
        c.pending.push((key, body));
        if let Some(r) = rec {
            self.pending_recs.push(r);
        }
        let c = if spans { &self.spans } else { &self.msgs };
        if c.pending.len() >= TRAIN_SAMPLES {
            self.flush_pending(spans)?;
        }
        Ok(())
    }

    fn flush_pending(&mut self, spans: bool) -> io::Result<()> {
        let c = if spans { &self.spans } else { &self.msgs };
        if c.trained && c.pending.is_empty() {
            return Ok(());
        }
        if !c.trained {
            self.train(spans)?;
        }
        let c = if spans {
            &mut self.spans
        } else {
            &mut self.msgs
        };
        let rows = std::mem::take(&mut c.pending);
        c.pending_bytes = 0;
        let extra = if spans {
            std::mem::take(&mut self.pending_recs)
        } else {
            Vec::new()
        };
        self.write_rows(spans, &rows, &extra)
    }
}

/// Encodes the blob of a span: every field but the indexed ones (zeroed so they cost
/// nothing after compression); in the dedup layout items are replaced by their hashes.
fn span_body(r: &Rec, layout: Layout) -> Vec<u8> {
    let mut b = r.clone();
    b.trace_id = [0; 16];
    b.session = String::new();
    if layout == Layout::Dedup {
        b.items = r.hashes().iter().map(|h| h.to_vec()).collect();
    }
    let mut out = Vec::new();
    b.encode(&mut out);
    out
}

impl Writer for SqliteWriter {
    fn begin_day(&mut self, _day: u64) -> io::Result<()> {
        self.conn.execute_batch("BEGIN").map_err(err)?;
        self.spans = Chunked::new();
        self.msgs = Chunked::new();
        Ok(())
    }

    fn push(&mut self, rec: &Rec) -> io::Result<()> {
        if self.layout == Layout::Dedup {
            for it in &rec.items {
                let h = hash(it);
                if self.seen.insert(h) {
                    self.add(false, h.to_vec(), it.clone(), None)?;
                }
            }
        }
        let body = span_body(rec, self.layout);
        let key_only = Rec {
            items: Vec::new(),
            attrs: String::new(),
            ..rec.clone()
        };
        self.add(true, Vec::new(), body, Some(key_only))
    }

    fn end_day(&mut self) -> io::Result<()> {
        self.flush_pending(true)?;
        self.flush_pending(false)?;
        self.conn.execute_batch("COMMIT").map_err(err)
    }

    fn finish(&mut self) -> io::Result<serde_json::Value> {
        self.conn
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .map_err(err)?;
        let before = dir_bytes(&self.dir)?;
        self.conn
            .execute_batch("VACUUM; PRAGMA wal_checkpoint(TRUNCATE);")
            .map_err(err)?;
        let after = dir_bytes(&self.dir)?;
        Ok(
            json!({"bytes_before_vacuum": before, "bytes_after_vacuum": after, "distinct_items": self.seen.len()}),
        )
    }
}

/// The reader.
pub struct SqliteQuery {
    conn: Connection,
    layout: Layout,
    dicts: HashMap<i64, zstd::dict::DecoderDictionary<'static>>,
}

impl SqliteQuery {
    /// Opens the store in `dir`.
    pub fn open(dir: &Path, layout: Layout) -> io::Result<Self> {
        let conn = open(dir)?;
        Ok(Self {
            conn,
            layout,
            dicts: HashMap::new(),
        })
    }

    fn decompress(&mut self, dict: i64, z: &[u8]) -> io::Result<Vec<u8>> {
        if dict == 0 {
            return zstd::stream::decode_all(z);
        }
        if !self.dicts.contains_key(&dict) {
            let d: Vec<u8> = self
                .conn
                .query_row("SELECT data FROM dicts WHERE id = ?1", [dict], |r| r.get(0))
                .map_err(err)?;
            self.dicts
                .insert(dict, zstd::dict::DecoderDictionary::copy(&d));
        }
        let d = self
            .dicts
            .get(&dict)
            .ok_or_else(|| io::Error::other("dict"))?;
        let mut out = Vec::new();
        let mut dec = zstd::stream::read::Decoder::with_prepared_dictionary(z, d)?;
        io::copy(&mut dec, &mut out)?;
        Ok(out)
    }

    fn rows(&mut self, sql: &str, key: &dyn rusqlite::ToSql) -> io::Result<Vec<Rec>> {
        let raw: Vec<(Vec<u8>, String, i64, Vec<u8>)> = {
            let mut st = self.conn.prepare_cached(sql).map_err(err)?;
            st.query_map([key], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .map_err(err)?
                .collect::<Result<_, _>>()
                .map_err(err)?
        };
        let mut out = Vec::with_capacity(raw.len());
        for (tid, session, dict, z) in raw {
            let body = self.decompress(dict, &z)?;
            let mut r = Rec::decode(&mut Reader::new(&body))?;
            r.trace_id.copy_from_slice(&tid);
            r.session = session;
            if self.layout == Layout::Dedup {
                let mut items = Vec::with_capacity(r.items.len());
                for h in &r.items {
                    items.push(self.message(h)?);
                }
                r.items = items;
            }
            out.push(r);
        }
        Ok(out)
    }

    fn message(&mut self, h: &[u8]) -> io::Result<Vec<u8>> {
        debug_assert_eq!(h.len(), HASH_LEN);
        let row: Option<(i64, Vec<u8>)> = self
            .conn
            .prepare_cached("SELECT dict, body FROM messages WHERE hash = ?1")
            .map_err(err)?
            .query_row([h], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()
            .map_err(err)?;
        let (d, z) = row.ok_or_else(|| io::Error::other("missing message"))?;
        self.decompress(d, &z)
    }
}

impl Query for SqliteQuery {
    fn trace(&mut self, id: &[u8; 16], sink: &mut Sink<'_>) -> io::Result<()> {
        let recs = self.rows(
            "SELECT trace_id, session, dict, body FROM spans WHERE trace_id = ?1",
            &id.to_vec(),
        )?;
        emit(recs, sink)
    }

    fn session(&mut self, id: &str, sink: &mut Sink<'_>) -> io::Result<()> {
        let recs = self.rows(
            "SELECT trace_id, session, dict, body FROM spans WHERE session = ?1 ORDER BY start",
            &id,
        )?;
        emit(recs, sink)
    }
}
