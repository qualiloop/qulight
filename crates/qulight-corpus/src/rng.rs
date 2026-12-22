//! Deterministic random numbers.
//!
//! The corpus must be byte-for-byte the same for a given seed on every platform and every
//! future build, so this module uses its own xoshiro256** generator (seeded by SplitMix64)
//! instead of a crate whose output may change between versions. Distributions use only
//! integer math and basic IEEE float operations (no `ln`, `exp` or `pow`, whose last bit can
//! differ between platform maths libraries).

/// A seeded xoshiro256** generator.
#[derive(Debug, Clone)]
pub struct Rng {
    s: [u64; 4],
}

const fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// FNV-1a over a label, used to derive independent child streams.
#[must_use]
pub fn fnv1a(label: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in label.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01B3);
    }
    h
}

impl Rng {
    /// A generator for `seed`.
    #[must_use]
    pub fn new(seed: u64) -> Self {
        let mut st = seed;
        let s = [
            splitmix64(&mut st),
            splitmix64(&mut st),
            splitmix64(&mut st),
            splitmix64(&mut st),
        ];
        Self { s }
    }

    /// An independent generator derived from this one and a label. Drawing from the child does
    /// not change this generator, so adding a new consumer does not shift other streams.
    #[must_use]
    pub fn fork(&self, label: &str) -> Self {
        let mut mix = self.s[0] ^ self.s[1].rotate_left(17) ^ self.s[2].rotate_left(31);
        mix ^= self.s[3].rotate_left(47) ^ fnv1a(label);
        Self::new(mix)
    }

    /// Next 64 random bits.
    pub fn next_u64(&mut self) -> u64 {
        let result = self.s[1].wrapping_mul(5).rotate_left(7).wrapping_mul(9);
        let t = self.s[1] << 17;
        self.s[2] ^= self.s[0];
        self.s[3] ^= self.s[1];
        self.s[1] ^= self.s[2];
        self.s[0] ^= self.s[3];
        self.s[2] ^= t;
        self.s[3] = self.s[3].rotate_left(45);
        result
    }

    /// Uniform in `0..n` (n > 0), without modulo bias.
    pub fn below(&mut self, n: u64) -> u64 {
        if n <= 1 {
            return 0;
        }
        let zone = u64::MAX - (u64::MAX % n);
        loop {
            let v = self.next_u64();
            if v < zone {
                return v % n;
            }
        }
    }

    /// Uniform in `lo..=hi`.
    pub fn range(&mut self, lo: u64, hi: u64) -> u64 {
        if hi <= lo {
            return lo;
        }
        lo + self.below(hi - lo + 1)
    }

    /// Uniform `usize` in `0..n`.
    pub fn index(&mut self, n: usize) -> usize {
        usize::try_from(self.below(n as u64)).unwrap_or(0)
    }

    /// True with probability `percent` / 100.
    pub fn percent(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }

    /// Uniform float in `[0, 1)` with 53 bits of precision.
    pub fn unit(&mut self) -> f64 {
        #[allow(
            clippy::cast_precision_loss,
            reason = "53-bit value converts exactly to f64"
        )]
        let v = (self.next_u64() >> 11) as f64;
        v / 9_007_199_254_740_992.0
    }

    /// One element of a non-empty slice.
    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.index(items.len())]
    }

    /// Index chosen with the given integer weights (at least one weight above zero).
    pub fn weighted(&mut self, weights: &[u32]) -> usize {
        let total: u64 = weights.iter().map(|w| u64::from(*w)).sum();
        let mut x = self.below(total.max(1));
        for (i, w) in weights.iter().enumerate() {
            let w = u64::from(*w);
            if x < w {
                return i;
            }
            x -= w;
        }
        weights.len().saturating_sub(1)
    }

    /// A value in `lo..=hi` spread evenly on a log scale (many small, few large), using
    /// power-of-two buckets so no transcendental function is needed.
    pub fn log_range(&mut self, lo: u64, hi: u64) -> u64 {
        let lo = lo.max(1);
        if hi <= lo {
            return lo;
        }
        let lo_bits = 64 - lo.leading_zeros();
        let hi_bits = 64 - hi.leading_zeros();
        let bits = self.range(u64::from(lo_bits), u64::from(hi_bits));
        let bucket_lo = (1u64 << (bits - 1)).max(lo);
        let bucket_hi = if bits >= 64 {
            hi
        } else {
            ((1u64 << bits) - 1).min(hi)
        };
        self.range(bucket_lo, bucket_hi.max(bucket_lo))
    }

    /// Fill `n` random bytes.
    pub fn bytes(&mut self, n: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(n);
        while out.len() < n {
            let v = self.next_u64().to_le_bytes();
            let take = (n - out.len()).min(8);
            out.extend_from_slice(&v[..take]);
        }
        out
    }

    /// Lowercase hex string of `n` random bytes.
    pub fn hex(&mut self, n: usize) -> String {
        hex(&self.bytes(n))
    }

    /// Random string of `n` characters from `[A-Za-z0-9]`.
    pub fn alnum(&mut self, n: usize) -> String {
        const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
        (0..n).map(|_| char::from(*self.pick(CHARS))).collect()
    }

    /// Random version 4 UUID in canonical form.
    pub fn uuid(&mut self) -> String {
        let mut b = self.bytes(16);
        b[6] = (b[6] & 0x0f) | 0x40;
        b[8] = (b[8] & 0x3f) | 0x80;
        let h = hex(&b);
        format!(
            "{}-{}-{}-{}-{}",
            &h[0..8],
            &h[8..12],
            &h[12..16],
            &h[16..20],
            &h[20..32]
        )
    }

    /// 16 random bytes for an OTLP trace id (never all zero).
    pub fn trace_id(&mut self) -> Vec<u8> {
        let mut b = self.bytes(16);
        if b.iter().all(|x| *x == 0) {
            b[15] = 1;
        }
        b
    }

    /// 8 random bytes for an OTLP span id (never all zero).
    pub fn span_id(&mut self) -> Vec<u8> {
        let mut b = self.bytes(8);
        if b.iter().all(|x| *x == 0) {
            b[7] = 1;
        }
        b
    }
}

/// Lowercase hex encoding.
#[must_use]
pub fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(char::from(DIGITS[usize::from(b >> 4)]));
        s.push(char::from(DIGITS[usize::from(b & 0x0f)]));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_seed_same_stream() {
        let mut a = Rng::new(7);
        let mut b = Rng::new(7);
        for _ in 0..100 {
            assert_eq!(a.next_u64(), b.next_u64());
        }
    }

    #[test]
    fn known_first_values() {
        // Pinned so an accidental change to the generator is caught: it would change every
        // committed fixture.
        let mut r = Rng::new(42);
        assert_eq!(r.next_u64(), 1_546_998_764_402_558_742);
    }

    #[test]
    fn fork_is_independent_of_parent_draws() {
        let parent = Rng::new(1);
        let mut c1 = parent.fork("x");
        let mut c2 = parent.fork("x");
        assert_eq!(c1.next_u64(), c2.next_u64());
        let mut other = parent.fork("y");
        assert_ne!(parent.fork("x").next_u64(), other.next_u64());
    }

    #[test]
    fn ranges_hold() {
        let mut r = Rng::new(3);
        for _ in 0..10_000 {
            let v = r.range(5, 9);
            assert!((5..=9).contains(&v));
            let l = r.log_range(10, 100_000);
            assert!((10..=100_000).contains(&l));
            let u = r.unit();
            assert!((0.0..1.0).contains(&u));
        }
    }

    #[test]
    fn uuid_shape() {
        let mut r = Rng::new(9);
        let u = r.uuid();
        assert_eq!(u.len(), 36);
        assert_eq!(&u[14..15], "4");
    }
}
