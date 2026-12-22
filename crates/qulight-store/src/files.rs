//! Small durable files (the checkpoint and dictionaries) and folder helpers.

use std::fs;
use std::io::Write;
use std::path::Path;

use crate::codec::Reader;
use crate::error::{Error, Result};
use crate::fault::Faults;

/// Makes a new or renamed directory entry durable. Windows has no directory sync; NTFS
/// journals metadata itself.
#[cfg_attr(
    not(unix),
    expect(clippy::unnecessary_wraps, reason = "fails only on Unix")
)]
pub(crate) fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        fs::File::open(dir)
            .and_then(|f| f.sync_all())
            .map_err(|e| Error::io(format!("syncing {}", dir.display()), e))
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

/// Writes `body` to `path` with a magic and a CRC: temporary file, sync, rename, sync
/// the folder. A file with its final name is always whole.
pub(crate) fn write_durable(
    path: &Path,
    magic: [u8; 8],
    body: &[u8],
    faults: &Faults,
    step: &'static str,
) -> Result<()> {
    write_durable_with(path, magic, body.len() as u64, faults, step, &mut |emit| {
        emit(body)
    })
}

/// Hands the bytes of a body over in pieces (see [`write_durable_with`]).
pub(crate) type Emit<'a> = dyn FnMut(&[u8]) -> Result<()> + 'a;

/// The file being written by [`write_durable_with`]: bytes so far, their CRC, and where
/// a planned fault tears it.
struct Out<'a> {
    w: std::io::BufWriter<fs::File>,
    crc: crc32fast::Hasher,
    written: u64,
    tear_at: Option<u64>,
    step: &'static str,
    tmp: &'a Path,
}

impl Out<'_> {
    fn put(&mut self, b: &[u8], in_crc: bool) -> Result<()> {
        if in_crc {
            self.crc.update(b);
        }
        if let Some(at) = self.tear_at {
            let room = usize::try_from(at.saturating_sub(self.written)).unwrap_or(usize::MAX);
            if b.len() >= room {
                let _ = self.w.write_all(&b[..room]);
                let _ = self.w.flush();
                return Err(Error::Fault(self.step));
            }
        }
        self.w
            .write_all(b)
            .map_err(|e| Error::io(format!("writing {}", self.tmp.display()), e))?;
        self.written += b.len() as u64;
        Ok(())
    }
}

/// [`write_durable`] of a body of `len` bytes that `fill` hands to its argument in
/// pieces, so a large body (a day digest's blocks) need not be put together in memory.
/// `len` only places a planned fault's tear.
pub(crate) fn write_durable_with(
    path: &Path,
    magic: [u8; 8],
    len: u64,
    faults: &Faults,
    step: &'static str,
    fill: &mut dyn FnMut(&mut Emit<'_>) -> Result<()>,
) -> Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let tmp = path.with_extension("tmp");
    let ctx = |what: &str| format!("{what} {}", tmp.display());
    let f = qulight_wal::private_open_options()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp)
        .map_err(|e| Error::io(ctx("creating"), e))?;
    let mut out = Out {
        w: std::io::BufWriter::with_capacity(64 << 10, f),
        crc: crc32fast::Hasher::new(),
        written: 0,
        tear_at: faults.tear(step, len + 12),
        step,
        tmp: &tmp,
    };
    out.put(&magic, true)?;
    fill(&mut |b| out.put(b, true))?;
    let crc = out.crc.clone().finalize().to_le_bytes();
    out.put(&crc, false)?;
    let f = out
        .w
        .into_inner()
        .map_err(|e| Error::io(ctx("writing"), e.into_error()))?;
    f.sync_all().map_err(|e| Error::io(ctx("syncing"), e))?;
    drop(f);
    faults.check(step)?;
    fs::rename(&tmp, path).map_err(|e| Error::io(format!("renaming {}", tmp.display()), e))?;
    // From the rename on the new file is the one in use: a caller that undid its work on
    // an error here (a flush deleting the parts its checkpoint counts) would contradict
    // the file on disk. So a failed folder sync is tried once more and then let pass; the
    // rename reaches the disk with the next sync of the folder.
    if sync_dir(dir).is_err() {
        let _ = sync_dir(dir);
    }
    Ok(())
}

/// Reads a file written by [`write_durable`]; `None` when it does not exist. The body is
/// cut out of the bytes read in place (no second copy: digests run to a few MB at 10M
/// spans a month).
pub(crate) fn read_durable(path: &Path, magic: [u8; 8]) -> Result<Option<Vec<u8>>> {
    read_versions(path, &[magic])
}

// The summary caches have a versioned payload. A v1 row has no price coverage.
pub(crate) fn read_versions(path: &Path, magics: &[[u8; 8]]) -> Result<Option<Vec<u8>>> {
    let mut b = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::io(format!("reading {}", path.display()), e)),
    };
    let bad = || Error::Corrupt(format!("{}: bad magic or CRC", path.display()));
    if b.len() < 12 || !magics.iter().any(|magic| b[..8] == *magic) {
        return Err(bad());
    }
    let (data, c) = b.split_at(b.len() - 4);
    let mut r = Reader::new(c, "crc");
    if crc32fast::hash(data) != u32::from_le_bytes(r.array()?) {
        return Err(bad());
    }
    b.truncate(b.len() - 4);
    b.drain(..8);
    Ok(Some(b))
}

/// Deletes a file, treating "already gone" as done.
pub(crate) fn remove(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::io(format!("deleting {}", path.display()), e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durable_round_trip_and_damage() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x");
        assert!(matches!(read_durable(&p, *b"TESTMAG1"), Ok(None)));
        write_durable(&p, *b"TESTMAG1", b"hello", &Faults::none(), "t").unwrap();
        assert_eq!(
            read_durable(&p, *b"TESTMAG1").ok().flatten(),
            Some(b"hello".to_vec())
        );
        let mut b = fs::read(&p).unwrap_or_default();
        b[9] ^= 1;
        fs::write(&p, b).unwrap();
        assert!(read_durable(&p, *b"TESTMAG1").is_err());
    }
}
