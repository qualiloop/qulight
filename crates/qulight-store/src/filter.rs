//! Binary fuse filters on trace and session ids. A filter answers "maybe here" or "surely
//! not here". Row groups use 8-bit fingerprints (about 9 bits per key, a 0.4 % false
//! positive rate). Whole-file filters use 16-bit ones (about 18 bits per key, 0.0015 %):
//! a list over 30 days asks every other day's files about each trace and session, and a
//! month not sealed yet can hold thousands of part files, so at 0.4 % per file nearly
//! every id would be a false candidate somewhere. Files written before this used 8-bit
//! whole-file filters on part files; both kinds are read.

use xorf::{BinaryFuse8, BinaryFuse16, Filter as _};

use crate::codec::{Reader, put_bytes, put_var};
use crate::error::Result;

/// Filter key of a trace id. Ids with zero high bytes (64-bit trace ids) still spread.
pub(crate) fn trace_key(t: &[u8; 16]) -> u64 {
    let mut a = [0u8; 8];
    let mut b = [0u8; 8];
    a.copy_from_slice(&t[..8]);
    b.copy_from_slice(&t[8..]);
    mix(u64::from_le_bytes(a) ^ u64::from_le_bytes(b).rotate_left(29))
}

/// Filter key of a session id.
pub(crate) fn session_key(s: &str) -> u64 {
    let mut b = [0u8; 8];
    b.copy_from_slice(&blake3::hash(s.as_bytes()).as_bytes()[..8]);
    u64::from_le_bytes(b)
}

/// The splitmix64 finaliser.
fn mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// A set membership filter over u64 keys.
#[derive(Debug, Clone)]
pub(crate) enum KeyFilter {
    /// No keys at all: nothing matches.
    Empty,
    /// The filter could not be built: everything may match.
    All,
    /// A binary fuse filter.
    Fuse(BinaryFuse8),
    /// A binary fuse filter with 16-bit fingerprints.
    Fuse16(BinaryFuse16),
}

impl KeyFilter {
    /// Builds a filter over `keys` (sorted and deduplicated in place).
    pub(crate) fn build(keys: &mut Vec<u64>) -> Self {
        keys.sort_unstable();
        keys.dedup();
        if keys.is_empty() {
            return Self::Empty;
        }
        BinaryFuse8::try_from(&keys[..]).map_or(Self::All, Self::Fuse)
    }

    /// [`Self::build`] with 16-bit fingerprints.
    pub(crate) fn build16(keys: &mut Vec<u64>) -> Self {
        keys.sort_unstable();
        keys.dedup();
        if keys.is_empty() {
            return Self::Empty;
        }
        BinaryFuse16::try_from(&keys[..]).map_or(Self::All, Self::Fuse16)
    }

    /// False only when `key` is surely not in the set.
    pub(crate) fn may_contain(&self, key: u64) -> bool {
        match self {
            Self::Empty => false,
            Self::All => true,
            Self::Fuse(f) => f.contains(&key),
            Self::Fuse16(f) => f.contains(&key),
        }
    }

    /// Bytes held in memory.
    pub(crate) fn heap_bytes(&self) -> usize {
        match self {
            Self::Fuse(f) => f.fingerprints.len(),
            Self::Fuse16(f) => f.fingerprints.len() * 2,
            _ => 0,
        }
    }

    pub(crate) fn encode(&self, out: &mut Vec<u8>) {
        match self {
            Self::Empty => out.push(0),
            Self::All => out.push(1),
            Self::Fuse(f) => {
                out.push(2);
                let d = &f.descriptor;
                out.extend_from_slice(&d.seed.to_le_bytes());
                put_var(out, u64::from(d.segment_length));
                put_var(out, u64::from(d.segment_length_mask));
                put_var(out, u64::from(d.segment_count_length));
                put_bytes(out, &f.fingerprints);
            }
            Self::Fuse16(f) => {
                out.push(3);
                let d = &f.descriptor;
                out.extend_from_slice(&d.seed.to_le_bytes());
                put_var(out, u64::from(d.segment_length));
                put_var(out, u64::from(d.segment_length_mask));
                put_var(out, u64::from(d.segment_count_length));
                let b: Vec<u8> = f
                    .fingerprints
                    .iter()
                    .flat_map(|x| x.to_le_bytes())
                    .collect();
                put_bytes(out, &b);
            }
        }
    }

    /// Reads past an encoded filter without keeping it.
    pub(crate) fn skip(r: &mut Reader<'_>) -> Result<()> {
        if matches!(r.byte()?, 2 | 3) {
            r.array::<8>()?;
            r.u32()?;
            r.u32()?;
            r.u32()?;
            r.bytes()?;
        }
        Ok(())
    }

    pub(crate) fn decode(r: &mut Reader<'_>) -> Result<Self> {
        Ok(match r.byte()? {
            0 => Self::Empty,
            2 => {
                let seed = u64::from_le_bytes(r.array()?);
                let segment_length = r.u32()?;
                let segment_length_mask = r.u32()?;
                let segment_count_length = r.u32()?;
                let fingerprints = r.bytes()?.to_vec().into_boxed_slice();
                // A damaged descriptor could index past the fingerprints; refuse it.
                let need = u64::from(segment_count_length) + 2 * u64::from(segment_length);
                if (fingerprints.len() as u64) < need
                    || !segment_length.is_power_of_two()
                    || segment_length_mask != segment_length - 1
                {
                    return Ok(Self::All);
                }
                Self::Fuse(BinaryFuse8 {
                    descriptor: xorf::Descriptor {
                        seed,
                        segment_length,
                        segment_length_mask,
                        segment_count_length,
                    },
                    fingerprints,
                })
            }
            3 => {
                let seed = u64::from_le_bytes(r.array()?);
                let segment_length = r.u32()?;
                let segment_length_mask = r.u32()?;
                let segment_count_length = r.u32()?;
                let b = r.bytes()?;
                if b.len() % 2 != 0 {
                    return Ok(Self::All);
                }
                let fingerprints: Box<[u16]> = b
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|x| u16::from_le_bytes(*x))
                    .collect();
                let need = u64::from(segment_count_length) + 2 * u64::from(segment_length);
                if (fingerprints.len() as u64) < need
                    || !segment_length.is_power_of_two()
                    || segment_length_mask != segment_length - 1
                {
                    return Ok(Self::All);
                }
                Self::Fuse16(BinaryFuse16 {
                    descriptor: xorf::Descriptor {
                        seed,
                        segment_length,
                        segment_length_mask,
                        segment_count_length,
                    },
                    fingerprints,
                })
            }
            _ => Self::All,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_round_trip_and_never_miss() {
        let keys_again = || (0..5000u64).map(|i| mix(i * 7)).collect::<Vec<u64>>();
        let mut keys: Vec<u64> = keys_again();
        let f = KeyFilter::build(&mut keys.clone());
        let mut b = Vec::new();
        f.encode(&mut b);
        let g = KeyFilter::decode(&mut Reader::new(&b, "f")).unwrap_or(KeyFilter::Empty);
        for k in keys.drain(..) {
            assert!(g.may_contain(k));
        }
        let false_hits = (0..10_000u64)
            .filter(|i| g.may_contain(mix(i + 1_000_000)))
            .count();
        assert!(false_hits < 200, "{false_hits}");
        let f = KeyFilter::build16(&mut keys_again());
        let mut b = Vec::new();
        f.encode(&mut b);
        let mut r = Reader::new(&b, "f");
        let g = KeyFilter::decode(&mut r).unwrap_or(KeyFilter::Empty);
        assert!(r.is_empty());
        let mut r = Reader::new(&b, "f");
        KeyFilter::skip(&mut r).unwrap();
        assert!(r.is_empty());
        for k in keys_again() {
            assert!(g.may_contain(k));
        }
        let false_hits = (0..100_000u64)
            .filter(|i| g.may_contain(mix(i + 1_000_000)))
            .count();
        assert!(false_hits < 10, "{false_hits}");
        assert!(!KeyFilter::build(&mut Vec::new()).may_contain(1));
        assert_ne!(trace_key(&[0; 16]), trace_key(&[1; 16]));
    }

    #[test]
    fn a_filter_with_a_bad_mask_is_not_trusted() {
        // Kind 2 (8-bit fuse), seed, segment length 4, mask u32::MAX (should be 3),
        // segment count length 4, then enough fingerprints for the lengths.
        let craft = |mask: u32| {
            let mut b = vec![2u8];
            b.extend_from_slice(&7u64.to_le_bytes());
            put_var(&mut b, 4);
            put_var(&mut b, u64::from(mask));
            put_var(&mut b, 4);
            put_var(&mut b, 64);
            b.extend_from_slice(&[0u8; 64]);
            b
        };
        let g = KeyFilter::decode(&mut Reader::new(&craft(u32::MAX), "f")).unwrap();
        assert!(matches!(g, KeyFilter::All));
        assert!(g.may_contain(12_345));
        let g = KeyFilter::decode(&mut Reader::new(&craft(3), "f")).unwrap();
        assert!(matches!(g, KeyFilter::Fuse(_)));
    }
}
