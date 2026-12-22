//! Small binary helpers: LEB128 varints, zigzag, length-prefixed bytes and a cursor.

use crate::error::{Error, Result};

/// Appends `v` as an unsigned LEB128 varint.
pub(crate) fn put_var(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(u8::try_from(v & 0x7f).unwrap_or(0) | 0x80);
        v >>= 7;
    }
    out.push(u8::try_from(v).unwrap_or(0));
}

/// Appends a length-prefixed byte string.
pub(crate) fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    put_var(out, b.len() as u64);
    out.extend_from_slice(b);
}

/// Zigzag encoding for signed deltas.
pub(crate) fn zigzag(v: i64) -> u64 {
    // Reinterpreting the bits is the point of zigzag.
    #[allow(clippy::cast_sign_loss, reason = "bit reinterpretation")]
    let out = ((v << 1) ^ (v >> 63)) as u64;
    out
}

/// Inverse of [`zigzag`].
pub(crate) fn unzigzag(v: u64) -> i64 {
    #[allow(clippy::cast_possible_wrap, reason = "bit reinterpretation")]
    let out = ((v >> 1) as i64) ^ -((v & 1) as i64);
    out
}

/// Largest buffer [`unzip`] sets aside on a frame's word.
const MAX_UNZIP: u64 = 1 << 30;

/// Decompresses a whole zstd frame into a buffer of exactly its size (frames written with
/// `zstd::bulk` say their size). The streaming decoder would hold its own window next to a
/// buffer that grows by doubling: several MB more for a day's totals at 10M spans a month.
pub(crate) fn unzip(z: &[u8]) -> std::io::Result<Vec<u8>> {
    match zstd::zstd_safe::get_frame_content_size(z) {
        Ok(Some(n)) if n <= MAX_UNZIP => {
            zstd::bulk::decompress(z, usize::try_from(n).unwrap_or(usize::MAX))
        }
        _ => zstd::stream::decode_all(z),
    }
}

/// Strings by index in one buffer (a `Vec<String>` costs 24 bytes and an allocation each).
#[derive(Debug, Default)]
pub(crate) struct Strings {
    text: String,
    /// End of each string in `text`.
    ends: Vec<usize>,
}

impl Strings {
    /// Reads `n` length-prefixed strings.
    pub(crate) fn read(r: &mut Reader<'_>, n: usize) -> Result<Self> {
        // Sizes first, so the buffer is set aside once.
        let mut sizes = Reader::new(r.buf, r.what);
        let mut total = 0;
        for _ in 0..n {
            total += sizes.bytes()?.len();
        }
        let mut out = Self {
            text: String::with_capacity(total),
            ends: Vec::with_capacity(n),
        };
        for _ in 0..n {
            out.text.push_str(r.str()?);
            out.ends.push(out.text.len());
        }
        Ok(out)
    }

    pub(crate) fn len(&self) -> usize {
        self.ends.len()
    }

    /// The string at index `i` ("" when out of range).
    pub(crate) fn get(&self, i: u32) -> &str {
        let i = i as usize;
        let Some(&end) = self.ends.get(i) else {
            return "";
        };
        let start = i.checked_sub(1).map_or(0, |j| self.ends[j]);
        self.text.get(start..end).unwrap_or("")
    }

    /// Bytes held.
    pub(crate) fn heap_bytes(&self) -> usize {
        self.text.capacity() + self.ends.capacity() * size_of::<usize>()
    }
}

/// A cursor over a byte slice. Every read checks bounds and fails with
/// [`Error::Corrupt`] instead of panicking.
pub(crate) struct Reader<'a> {
    buf: &'a [u8],
    what: &'static str,
}

impl<'a> Reader<'a> {
    /// A reader at the start of `buf`; `what` names the structure in errors.
    pub(crate) fn new(buf: &'a [u8], what: &'static str) -> Self {
        Self { buf, what }
    }

    fn short(&self) -> Error {
        Error::Corrupt(format!("{} is cut short", self.what))
    }

    /// True when every byte was read.
    pub(crate) fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Bytes not read yet.
    pub(crate) fn remaining(&self) -> usize {
        self.buf.len()
    }

    /// Reads a varint.
    pub(crate) fn var(&mut self) -> Result<u64> {
        let mut v = 0u64;
        let mut shift = 0u32;
        loop {
            let (&b, rest) = self.buf.split_first().ok_or_else(|| self.short())?;
            self.buf = rest;
            v |= u64::from(b & 0x7f) << shift;
            if b < 0x80 {
                return Ok(v);
            }
            shift += 7;
            if shift > 63 {
                return Err(Error::Corrupt(format!("{}: varint too long", self.what)));
            }
        }
    }

    /// Reads past `n` varints (a varint ends at its first byte under 0x80).
    pub(crate) fn skip_vars(&mut self, n: usize) -> Result<()> {
        if n == 0 {
            return Ok(());
        }
        let end = self
            .buf
            .iter()
            .enumerate()
            .filter(|(_, b)| **b < 0x80)
            .nth(n - 1)
            .ok_or_else(|| self.short())?
            .0;
        self.buf = &self.buf[end + 1..];
        Ok(())
    }

    /// Reads a varint that must fit a `usize` and stay below `max`.
    pub(crate) fn len(&mut self, max: usize) -> Result<usize> {
        let v = self.var()?;
        usize::try_from(v)
            .ok()
            .filter(|&n| n <= max)
            .ok_or_else(|| Error::Corrupt(format!("{}: length {v} out of range", self.what)))
    }

    /// Reads a varint that must fit a `u32`.
    pub(crate) fn u32(&mut self) -> Result<u32> {
        let v = self.var()?;
        u32::try_from(v).map_err(|_| Error::Corrupt(format!("{}: {v} out of range", self.what)))
    }

    /// Reads `n` raw bytes.
    pub(crate) fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.buf.len() < n {
            return Err(self.short());
        }
        let (a, b) = self.buf.split_at(n);
        self.buf = b;
        Ok(a)
    }

    /// Reads a fixed-size array.
    pub(crate) fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut out = [0u8; N];
        out.copy_from_slice(self.take(N)?);
        Ok(out)
    }

    /// Reads one byte.
    pub(crate) fn byte(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    /// Reads a length-prefixed byte string.
    pub(crate) fn bytes(&mut self) -> Result<&'a [u8]> {
        let n = self.len(self.buf.len())?;
        self.take(n)
    }

    /// Reads a length-prefixed UTF-8 string.
    pub(crate) fn str(&mut self) -> Result<&'a str> {
        let b = self.bytes()?;
        std::str::from_utf8(b).map_err(|_| Error::Corrupt(format!("{}: invalid UTF-8", self.what)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varints_round_trip_and_fail_cleanly() {
        let mut b = Vec::new();
        for v in [0, 1, 127, 128, 300, u64::MAX] {
            put_var(&mut b, v);
        }
        put_bytes(&mut b, b"abc");
        let mut r = Reader::new(&b, "test");
        for v in [0, 1, 127, 128, 300, u64::MAX] {
            assert_eq!(r.var().ok(), Some(v));
        }
        assert_eq!(r.bytes().ok(), Some(&b"abc"[..]));
        assert!(r.is_empty());
        assert!(r.var().is_err());
        let mut r = Reader::new(&b, "test");
        r.skip_vars(0).unwrap();
        r.skip_vars(4).unwrap();
        assert_eq!(r.var().ok(), Some(300));
        assert!(Reader::new(&[1, 0x80], "t").skip_vars(2).is_err());
        assert!(Reader::new(&[0xff; 11], "t").var().is_err());
        assert!(Reader::new(&[5, 1], "t").bytes().is_err());
        for v in [0, -1, 1, i64::MIN, i64::MAX] {
            assert_eq!(unzigzag(zigzag(v)), v);
        }
    }

    #[test]
    fn strings_and_frames_read_back() {
        let mut b = Vec::new();
        for x in ["", "abc", "d\u{e9}", ""] {
            put_bytes(&mut b, x.as_bytes());
        }
        b.push(9);
        let mut r = Reader::new(&b, "test");
        let t = Strings::read(&mut r, 4).unwrap();
        assert_eq!(r.byte().ok(), Some(9));
        assert_eq!(
            (0..5).map(|i| t.get(i)).collect::<Vec<_>>(),
            ["", "abc", "d\u{e9}", "", ""]
        );
        assert_eq!(t.len(), 4);
        assert!(Strings::read(&mut Reader::new(&b, "t"), 9).is_err());
        assert!(Strings::read(&mut Reader::new(&[1, 0xff], "t"), 1).is_err());

        let data = vec![7u8; 300_000];
        let bulk = zstd::bulk::compress(&data, 3).unwrap();
        let out = unzip(&bulk).unwrap();
        assert_eq!((out.len(), out.capacity()), (300_000, 300_000));
        assert_eq!(out, data);
        // A streamed frame does not say its size.
        let streamed = zstd::stream::encode_all(&data[..], 3).unwrap();
        assert_eq!(unzip(&streamed).unwrap(), data);
        assert!(unzip(&bulk[..bulk.len() - 3]).is_err());
    }
}
