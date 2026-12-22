//! On-disk layout: segment names, segment header and frames.

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

/// Magic bytes at the start of every segment. The last byte is the format version, which
/// also names the frame checksum: version 1 is CRC-32 (IEEE). A different checksum gets a
/// new version byte, and readers refuse versions they do not know (bad magic).
pub(crate) const SEGMENT_MAGIC: [u8; 8] = *b"PLWAL\0\0\x01";
/// Segment header: magic plus the segment sequence number (u64 LE).
pub(crate) const SEGMENT_HEADER_LEN: u64 = 16;
/// Frame header: payload length (u32 LE) plus CRC-32 (u32 LE).
pub(crate) const FRAME_HEADER_LEN: u64 = 8;

const SEGMENT_EXT: &str = "wal";
const SEGMENT_DIGITS: usize = 20;

/// The file of log segment `seq` in `dir`.
#[must_use]
pub fn segment_path(dir: &Path, seq: u64) -> PathBuf {
    dir.join(format!("{seq:0SEGMENT_DIGITS$}.{SEGMENT_EXT}"))
}

pub(crate) fn segment_header(seq: u64) -> [u8; 16] {
    let mut header = [0u8; 16];
    header[..8].copy_from_slice(&SEGMENT_MAGIC);
    header[8..].copy_from_slice(&seq.to_le_bytes());
    header
}

/// Checks a segment header. Returns a reason when it does not match.
pub(crate) fn check_header(header: &[u8; 16], seq: u64) -> Result<(), String> {
    if header[..8] != SEGMENT_MAGIC {
        return Err("not a qulight write-ahead log segment (bad magic)".to_owned());
    }
    let mut raw = [0u8; 8];
    raw.copy_from_slice(&header[8..]);
    let found = u64::from_le_bytes(raw);
    if found != seq {
        return Err(format!(
            "header names segment {found}, file name says {seq}"
        ));
    }
    Ok(())
}

/// Sorted sequence numbers of the segment files in `dir`.
pub(crate) fn list_segments(dir: &Path) -> io::Result<Vec<u64>> {
    let mut seqs = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(stem) = name.strip_suffix(".wal") else {
            continue;
        };
        if stem.len() == SEGMENT_DIGITS
            && stem.bytes().all(|b| b.is_ascii_digit())
            && let Ok(seq) = stem.parse::<u64>()
        {
            seqs.push(seq);
        }
    }
    seqs.sort_unstable();
    Ok(seqs)
}

/// CRC of a frame: covers the length bytes and the payload parts.
pub(crate) fn frame_crc<'a>(len: u32, parts: impl IntoIterator<Item = &'a [u8]>) -> u32 {
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&len.to_le_bytes());
    for part in parts {
        hasher.update(part);
    }
    hasher.finalize()
}

/// Result of reading one frame.
pub(crate) enum Next {
    /// A complete frame with a matching CRC.
    Frame(Vec<u8>),
    /// Clean end of data: no bytes left at a frame boundary.
    End,
    /// A frame that is cut short or does not check out.
    Bad(String),
}

/// Reads as many bytes as are available, up to `buf.len()`.
fn read_full(r: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match r.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

/// Reads the next frame from `r`.
pub(crate) fn read_frame(r: &mut impl Read, max_record_bytes: u32) -> io::Result<Next> {
    let mut header = [0u8; 8];
    let got = read_full(r, &mut header)?;
    if got == 0 {
        return Ok(Next::End);
    }
    if got < header.len() {
        return Ok(Next::Bad(format!(
            "frame header cut short ({got} of 8 bytes)"
        )));
    }
    let len = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    let crc = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
    if len > max_record_bytes {
        return Ok(Next::Bad(format!(
            "frame length {len} is over the {max_record_bytes} byte limit"
        )));
    }
    let size = usize::try_from(len).map_err(io::Error::other)?;
    // Up to the default record limit the payload is allocated once at its exact size (the
    // store keeps it). Past that, it grows with what the file really holds, so a damaged
    // length near the 2 GiB ceiling allocates no more than the bytes that are there; the
    // capacity still ends exact.
    let mut payload = Vec::new();
    let got = if size <= crate::DEFAULT_MAX_RECORD_BYTES as usize {
        payload.resize(size, 0);
        read_full(r, &mut payload)?
    } else {
        let mut filled = 0;
        while filled < size {
            let step = (size - filled).min(filled.max(crate::DEFAULT_MAX_RECORD_BYTES as usize));
            payload.reserve_exact(step);
            payload.resize(filled + step, 0);
            let n = read_full(r, &mut payload[filled..])?;
            filled += n;
            if n < step {
                break;
            }
        }
        filled
    };
    if got < size {
        return Ok(Next::Bad(format!(
            "frame payload cut short ({got} of {len} bytes)"
        )));
    }
    if frame_crc(len, [payload.as_slice()]) != crc {
        return Ok(Next::Bad("frame CRC does not match".to_owned()));
    }
    Ok(Next::Frame(payload))
}

/// Checks the next frame of `r` without keeping its payload: the payload is read through
/// `scratch` a piece at a time and only its CRC is kept, so checking a segment costs no
/// allocation per frame. [`Next::Frame`] comes with an empty payload.
pub(crate) fn check_frame(
    r: &mut impl Read,
    max_record_bytes: u32,
    scratch: &mut [u8],
) -> io::Result<(Next, u64)> {
    let mut header = [0u8; 8];
    let got = read_full(r, &mut header)?;
    if got == 0 {
        return Ok((Next::End, 0));
    }
    if got < header.len() {
        return Ok((
            Next::Bad(format!("frame header cut short ({got} of 8 bytes)")),
            0,
        ));
    }
    let len = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    let crc = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
    if len > max_record_bytes {
        return Ok((
            Next::Bad(format!(
                "frame length {len} is over the {max_record_bytes} byte limit"
            )),
            0,
        ));
    }
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&len.to_le_bytes());
    let mut left = usize::try_from(len).map_err(io::Error::other)?;
    while left > 0 {
        let n = left.min(scratch.len());
        let got = read_full(r, &mut scratch[..n])?;
        hasher.update(&scratch[..got]);
        if got < n {
            let read = usize::try_from(len).map_err(io::Error::other)? - left + got;
            return Ok((
                Next::Bad(format!("frame payload cut short ({read} of {len} bytes)")),
                0,
            ));
        }
        left -= n;
    }
    if hasher.finalize() != crc {
        return Ok((Next::Bad("frame CRC does not match".to_owned()), 0));
    }
    Ok((Next::Frame(Vec::new()), u64::from(len)))
}

/// Makes a new directory entry durable. Windows has no directory fsync; NTFS journals
/// metadata itself.
#[cfg_attr(
    not(unix),
    allow(clippy::unnecessary_wraps, reason = "the Unix branch can fail")
)]
pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        fs::File::open(dir)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}
