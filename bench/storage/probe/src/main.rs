//! Smallest program that writes a few rows with one candidate store and reads one back.
//! Built once per feature; the size difference to the featureless build is the binary size
//! the store adds. Input comes from the command line so nothing is optimised away.

use std::io;
use std::path::Path;

fn rows(n: usize, seed: &str) -> Vec<(Vec<u8>, String)> {
    (0..n)
        .map(|i| {
            let id = format!("{seed}-{i:08}").into_bytes();
            (
                id,
                format!("{{\"role\":\"user\",\"text\":\"{seed} message {i}\"}}"),
            )
        })
        .collect()
}

#[cfg(feature = "custom")]
fn store(dir: &Path, rows: &[(Vec<u8>, String)]) -> io::Result<usize> {
    use xorf::{BinaryFuse16, Filter};
    let samples: Vec<&[u8]> = rows.iter().map(|r| r.1.as_bytes()).collect();
    let dict = zstd::dict::from_samples(&samples, 4096).unwrap_or_default();
    let mut z = zstd::bulk::Compressor::with_dictionary(19, &dict)?;
    let mut keys = Vec::new();
    let mut blob = Vec::new();
    for (id, body) in rows {
        let h = blake3::hash(id);
        let mut k = [0u8; 8];
        k.copy_from_slice(&h.as_bytes()[..8]);
        keys.push(u64::from_le_bytes(k));
        blob.extend_from_slice(&z.compress(body.as_bytes())?);
    }
    keys.sort_unstable();
    keys.dedup();
    let f = BinaryFuse16::try_from(&keys[..]).map_err(io::Error::other)?;
    std::fs::write(dir.join("probe.bin"), &blob)?;
    let mut d = zstd::bulk::Decompressor::with_dictionary(&dict)?;
    let first = z.compress(rows[0].1.as_bytes())?;
    let back = d.decompress(&first, 1 << 20)?;
    Ok(usize::from(f.contains(&keys[0])) + back.len())
}

#[cfg(feature = "sqlite")]
fn store(dir: &Path, rows: &[(Vec<u8>, String)]) -> io::Result<usize> {
    let e = io::Error::other;
    let c = rusqlite::Connection::open(dir.join("probe.sqlite")).map_err(e)?;
    c.execute_batch("CREATE TABLE IF NOT EXISTS t(id BLOB PRIMARY KEY, body BLOB)")
        .map_err(e)?;
    let samples: Vec<&[u8]> = rows.iter().map(|r| r.1.as_bytes()).collect();
    let dict = zstd::dict::from_samples(&samples, 4096).unwrap_or_default();
    let mut z = zstd::bulk::Compressor::with_dictionary(19, &dict)?;
    for (id, body) in rows {
        c.execute(
            "INSERT OR REPLACE INTO t VALUES (?1, ?2)",
            rusqlite::params![id, z.compress(body.as_bytes())?],
        )
        .map_err(e)?;
    }
    let b: Vec<u8> = c
        .query_row("SELECT body FROM t WHERE id = ?1", [&rows[0].0], |r| {
            r.get(0)
        })
        .map_err(e)?;
    let mut d = zstd::bulk::Decompressor::with_dictionary(&dict)?;
    Ok(d.decompress(&b, 1 << 20)?.len())
}

#[cfg(any(feature = "parquet", feature = "vortex"))]
fn batch(rows: &[(Vec<u8>, String)]) -> io::Result<arrow_array::RecordBatch> {
    use std::sync::Arc;
    let schema = Arc::new(arrow_schema::Schema::new(vec![
        arrow_schema::Field::new("id", arrow_schema::DataType::Binary, false),
        arrow_schema::Field::new("body", arrow_schema::DataType::Utf8, false),
    ]));
    let ids = arrow_array::BinaryArray::from_iter_values(rows.iter().map(|r| r.0.as_slice()));
    let bodies = arrow_array::StringArray::from_iter_values(rows.iter().map(|r| r.1.as_str()));
    arrow_array::RecordBatch::try_new(schema, vec![Arc::new(ids), Arc::new(bodies)])
        .map_err(io::Error::other)
}

#[cfg(feature = "parquet")]
fn store(dir: &Path, rows: &[(Vec<u8>, String)]) -> io::Result<usize> {
    use parquet::arrow::arrow_reader::{
        ArrowPredicateFn, ParquetRecordBatchReaderBuilder, RowFilter,
    };
    use parquet::arrow::{ArrowWriter, ProjectionMask};
    use parquet::basic::{Compression, ZstdLevel};
    use parquet::file::properties::WriterProperties;
    let e = io::Error::other;
    let b = batch(rows)?;
    let props = WriterProperties::builder()
        .set_compression(Compression::ZSTD(ZstdLevel::try_new(19).map_err(e)?))
        .set_bloom_filter_enabled(true)
        .build();
    let path = dir.join("probe.parquet");
    let mut w =
        ArrowWriter::try_new(std::fs::File::create(&path)?, b.schema(), Some(props)).map_err(e)?;
    w.write(&b).map_err(e)?;
    w.close().map_err(e)?;
    let r = ParquetRecordBatchReaderBuilder::try_new(std::fs::File::open(&path)?).map_err(e)?;
    let key = rows[0].0.clone();
    let mask = ProjectionMask::roots(r.parquet_schema(), [0]);
    let f = ArrowPredicateFn::new(mask, move |b| {
        let a = b
            .column(0)
            .as_any()
            .downcast_ref::<arrow_array::BinaryArray>()
            .map(|a| a.iter().map(|v| Some(v == Some(&key[..]))).collect())
            .unwrap_or_else(|| arrow_array::BooleanArray::from(Vec::<bool>::new()));
        Ok(a)
    });
    let r = r
        .with_row_filter(RowFilter::new(vec![Box::new(f)]))
        .build()
        .map_err(e)?;
    let mut n = 0;
    for b in r {
        n += b.map_err(io::Error::other)?.num_rows();
    }
    Ok(n)
}

#[cfg(feature = "vortex")]
fn store(dir: &Path, rows: &[(Vec<u8>, String)]) -> io::Result<usize> {
    use vortex::VortexSessionDefault;
    use vortex::arrow::ArrowSessionExt;
    use vortex::compressor::BtrBlocksCompressorBuilder;
    use vortex::expr::{col, eq, lit};
    use vortex::file::{OpenOptionsSessionExt, WriteOptionsSessionExt, WriteStrategyBuilder};
    use vortex::io::runtime::BlockingRuntime;
    use vortex::io::runtime::current::CurrentThreadRuntime;
    use vortex::io::session::RuntimeSessionExt;
    use vortex::scalar::Scalar;
    use vortex::session::VortexSession;
    let e = |x: vortex::error::VortexError| io::Error::other(x.to_string());
    let rt = CurrentThreadRuntime::new();
    let session = VortexSession::default().with_handle(rt.handle());
    let b = batch(rows)?;
    let schema = b.schema();
    let a = session
        .arrow()
        .from_arrow_record_batch(b, &schema)
        .map_err(e)?;
    let dtype = session.arrow().from_arrow_schema(&schema).map_err(e)?;
    let strategy = WriteStrategyBuilder::from_session(&session)
        .with_btrblocks_builder(BtrBlocksCompressorBuilder::from_session(&session).with_compact())
        .build();
    let path = dir.join("probe.vortex");
    let mut w = session
        .write_options()
        .with_strategy(strategy)
        .blocking(&rt)
        .writer(std::fs::File::create(&path)?, dtype);
    w.push(a).map_err(e)?;
    w.finish().map_err(e)?;
    let f = rt
        .block_on(session.open_options().open_path(&path))
        .map_err(e)?;
    let filter = eq(col("id"), lit(Scalar::from(rows[0].0.as_slice())))
        .bind(f.dtype())
        .map_err(e)?;
    let out = f
        .scan()
        .map_err(e)?
        .with_filter(filter)
        .into_record_batch_reader(schema, &rt)
        .map_err(e)?;
    let mut n = 0;
    for b in out {
        n += b.map_err(io::Error::other)?.num_rows();
    }
    Ok(n)
}

#[cfg(not(any(
    feature = "custom",
    feature = "sqlite",
    feature = "parquet",
    feature = "vortex"
)))]
fn store(dir: &Path, rows: &[(Vec<u8>, String)]) -> io::Result<usize> {
    let mut b = Vec::new();
    for (id, body) in rows {
        b.extend_from_slice(id);
        b.extend_from_slice(body.as_bytes());
    }
    std::fs::write(dir.join("probe.bin"), &b)?;
    Ok(std::fs::read(dir.join("probe.bin"))?.len())
}

fn main() -> io::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let dir = Path::new(args.get(1).map_or(".", String::as_str));
    let n = args.get(2).and_then(|v| v.parse().ok()).unwrap_or(1000);
    let r = rows(n, args.get(3).map_or("probe", String::as_str));
    let got = store(dir, &r)?;
    println!("{}", serde_json::json!({"rows": n, "result": got}));
    Ok(())
}
