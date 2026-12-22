//! Turns a volume corpus (length-delimited OTLP protobuf) into normalised records, one
//! file per day, sorted by session, trace and start time. Every store then reads the same
//! sorted stream, so sorting cost and order are equal for all of them.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use prost::Message as _;
use qulight_corpus::otlp::{ExportLogsServiceRequest, ExportTraceServiceRequest};
use qulight_corpus::time::NS_PER_DAY;
use qulight_normalise::{Normaliser, otlp_json};
use serde_json::json;

use crate::codec::{Reader, put_var};
use crate::rec::Rec;

/// Reads one varint-length-prefixed frame, `None` at a clean end of file.
fn read_frame(r: &mut impl Read, buf: &mut Vec<u8>) -> io::Result<Option<()>> {
    let mut len = 0u64;
    let mut shift = 0;
    loop {
        let mut b = [0u8; 1];
        if r.read(&mut b)? == 0 {
            return if shift == 0 {
                Ok(None)
            } else {
                Err(io::ErrorKind::UnexpectedEof.into())
            };
        }
        len |= u64::from(b[0] & 0x7f) << shift;
        if b[0] < 0x80 {
            break;
        }
        shift += 7;
    }
    buf.resize(len as usize, 0);
    r.read_exact(buf)?;
    Ok(Some(()))
}

/// Writes `payload` as a varint-length-prefixed frame.
pub fn write_frame(w: &mut impl Write, payload: &[u8]) -> io::Result<()> {
    let mut head = Vec::with_capacity(10);
    put_var(&mut head, payload.len() as u64);
    w.write_all(&head)?;
    w.write_all(payload)
}

/// Iterates over the records of one sorted day file.
pub fn read_day(path: &Path, mut f: impl FnMut(Rec) -> io::Result<()>) -> io::Result<()> {
    let mut r = BufReader::with_capacity(1 << 20, File::open(path)?);
    let mut buf = Vec::new();
    while read_frame(&mut r, &mut buf)?.is_some() {
        f(Rec::decode(&mut Reader::new(&buf))?)?;
    }
    Ok(())
}

/// The sorted day files in `dir`, oldest first.
pub fn day_files(dir: &Path) -> io::Result<Vec<(u64, PathBuf)>> {
    let mut out = Vec::new();
    for e in fs::read_dir(dir)? {
        let p = e?.path();
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        if let Some(d) = name
            .strip_prefix("day-")
            .and_then(|n| n.strip_suffix(".bin"))
            && let Ok(d) = d.parse()
        {
            out.push((d, p));
        }
    }
    out.sort();
    Ok(out)
}

/// Sort key and location of one framed record: session, trace id, start, span id, offset,
/// framed length.
type SortKey = (String, [u8; 16], u64, [u8; 8], u64, u32);

struct Unsorted {
    w: BufWriter<File>,
    path: PathBuf,
    pos: u64,
    keys: Vec<SortKey>,
}

/// Converts the corpus in `corpus` into sorted day files in `out`. Returns a summary.
pub fn run(corpus: &Path, out: &Path) -> io::Result<serde_json::Value> {
    fs::create_dir_all(out)?;
    let norm = Normaliser::new();
    let mut days: std::collections::BTreeMap<u64, Unsorted> = std::collections::BTreeMap::new();
    let mut raw_bytes = 0u64;
    let mut records = 0u64;
    let mut rec_bytes = 0u64;
    let mut content_bytes = 0u64;
    let mut item_count = 0u64;
    let mut traces = HashSet::new();
    let mut sessions = HashSet::new();
    let mut add = |spans: Vec<qulight_normalise::Span>| -> io::Result<()> {
        for s in &spans {
            let r = Rec::from_span(s);
            let day = r.start / NS_PER_DAY;
            let u = match days.entry(day) {
                std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::btree_map::Entry::Vacant(e) => {
                    let path = out.join(format!("unsorted-{day}.bin"));
                    e.insert(Unsorted {
                        w: BufWriter::new(File::create(&path)?),
                        path,
                        pos: 0,
                        keys: Vec::new(),
                    })
                }
            };
            let mut b = Vec::new();
            r.encode(&mut b);
            write_frame(&mut u.w, &b)?;
            let mut head = Vec::new();
            put_var(&mut head, b.len() as u64);
            let framed = (head.len() + b.len()) as u64;
            u.keys.push((
                r.session.clone(),
                r.trace_id,
                r.start,
                r.span_id,
                u.pos,
                framed as u32,
            ));
            u.pos += framed;
            records += 1;
            rec_bytes += b.len() as u64;
            content_bytes += r.content_bytes() as u64;
            item_count += r.items.len() as u64;
            traces.insert(r.trace_id);
            if !r.session.is_empty() {
                sessions.insert(r.session.clone());
            }
        }
        Ok(())
    };
    let mut buf = Vec::new();
    let mut frames = 0u64;
    for (name, logs) in [("traces.pb", false), ("logs.pb", true)] {
        let p = corpus.join(name);
        if !p.exists() {
            continue;
        }
        let mut r = BufReader::with_capacity(1 << 20, File::open(&p)?);
        while read_frame(&mut r, &mut buf)?.is_some() {
            raw_bytes += buf.len() as u64;
            frames += 1;
            let spans = if logs {
                let req = ExportLogsServiceRequest::decode(&buf[..]).map_err(io::Error::other)?;
                let text = qulight_corpus::otlp::json::logs(&req).to_string();
                norm.normalise_logs(otlp_json::parse_logs(&text).map_err(io::Error::other)?)
            } else {
                let req = ExportTraceServiceRequest::decode(&buf[..]).map_err(io::Error::other)?;
                let text = qulight_corpus::otlp::json::traces(&req).to_string();
                norm.normalise_traces(otlp_json::parse_traces(&text).map_err(io::Error::other)?)
            };
            add(spans)?;
        }
    }
    let mut day_list = Vec::new();
    for (day, mut u) in days {
        u.w.flush()?;
        drop(u.w);
        u.keys
            .sort_unstable_by(|a, b| (&a.0, a.1, a.2, a.3).cmp(&(&b.0, b.1, b.2, b.3)));
        let mut src = File::open(&u.path)?;
        let mut w = BufWriter::new(File::create(out.join(format!("day-{day}.bin")))?);
        let mut b = Vec::new();
        for k in &u.keys {
            src.seek(SeekFrom::Start(k.4))?;
            b.resize(k.5 as usize, 0);
            src.read_exact(&mut b)?;
            w.write_all(&b)?;
        }
        w.flush()?;
        drop(src);
        fs::remove_file(&u.path)?;
        day_list.push(json!({"day": day, "records": u.keys.len()}));
    }
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(corpus.join("manifest.json"))?).unwrap_or_default();
    let span_eq = manifest["span_equivalents"].as_u64().unwrap_or(0);
    let summary = json!({
        "corpus": corpus.display().to_string(),
        "text_scale_percent": manifest["text_scale_percent"],
        "seed": manifest["seed"],
        "span_equivalents": span_eq,
        "otlp_frames": frames,
        "otlp_bytes": raw_bytes,
        "otlp_bytes_per_span_equivalent": raw_bytes as f64 / span_eq.max(1) as f64,
        "records": records,
        "record_bytes": rec_bytes,
        "otlp_bytes_per_record": raw_bytes as f64 / records.max(1) as f64,
        "content_bytes": content_bytes,
        "content_items": item_count,
        "traces": traces.len(),
        "sessions": sessions.len(),
        "days": day_list,
    });
    fs::write(
        out.join("summary.json"),
        serde_json::to_vec_pretty(&summary).map_err(io::Error::other)?,
    )?;
    Ok(summary)
}
