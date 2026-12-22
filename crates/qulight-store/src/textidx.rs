//! Substring search for a sealed file. Each content block has a Bloom filter
//! of its items' four-byte windows, folded to ASCII lowercase. The filter
//! uses two positions per window and combines halves until another fold
//! would exceed the fill threshold.
//!
//! A match is either in one item or across a chunk boundary. The file also
//! indexes each item's leading and trailing one to eight bytes. A split needs
//! both pieces at the right ends. Longer queries than [`MAX_TEXT`] might
//! span three chunks, so we keep every list. PLTXTI02 has only trigrams
//! and uses [`chunks_may`] for the boundary check.
//!
//! ```text
//! file     "PLTXTI04", blocks, groups, edges, chunk lists, trailer
//! block    byte log2 of bit count, then 2^log2 / 8 bytes
//! edges    byte 0 or byte 2 followed by EDGE_BYTES (at lists offset)
//! group    var x: 0 may refer to any block; else n = x / 2 - 1 block numbers follow as
//!          var deltas; when x is odd, var m and m var deltas of the chunk lists (by
//!          number) the group refers to
//! lists    var count, then per chunk list: var delta of its ordinal, var k (0: its
//!          chunks' blocks are not known) and k - 1 var deltas of block numbers
//! trailer  u64 offset of the groups, u64 offset of the lists, u32 blocks, u32 groups,
//!          u32 CRC-32 of all before, "PLTXTEND"
//! ```
//!
//! The file sits next to the sealed file of the same generation (`search-<gen>.pli`).
//! Days sealed before it existed, part files and the write buffer have none: their rows
//! are all read.
//!
//! # Word index
//!
//! A second file (`words-<gen>.plw`, magic `PLWORD01`, end `PLWRDEND`)
//! uses word filters and has no edges section.
//!
//! A word filter is a Bloom filter with [`WORD_K`] bits per word, built at
//! [`WORD_BITS`] bits (120 KiB, the memory it takes at seal whatever the data) and folded
//! to the smallest size that divides it (sizes step by at most 1.25x) at which at most
//! [`WORD_MAX_FILL_PCT`] percent of the bits are set: under 0.6% false hits per word.
//! A block with so many distinct words that over [`WORD_USELESS_FILL_PCT`] percent of
//! the full filter is set gets none (it may hold anything).
//!
//! ```text
//! block    var w (0: may hold anything), then w u64 words of bits
//! ```
//!
//! A chunk (part of a body stored as chunks) also adds the words a cut may have split:
//! the run of letters at its start (as a start piece, and from each of its first six
//! bytes as a word, as a cut inside an escape shifts it) and the run at its end (as an
//! end piece, also without each of its first five bytes). A chunk list may hold a word
//! when one of its chunks' blocks holds it whole, or one holds an end piece and one the
//! rest as a start piece.

use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::codec::put_var;
use crate::error::{Error, Result};
use crate::fault::Faults;
use crate::rows::Row;
use crate::segment::{ITEM_CHUNK, ITEM_CHUNKED};
use crate::words::{for_each_word, is_word_byte};

const LEGACY_MAGIC: [u8; 8] = *b"PLTXTI02";
const MAGIC: [u8; 8] = *b"PLTXTI04";
const END_MAGIC: [u8; 8] = *b"PLTXTEND";
const WORD_MAGIC: [u8; 8] = *b"PLWORD01";
const WORD_END_MAGIC: [u8; 8] = *b"PLWRDEND";
/// Bits of a word filter before it is folded: 15 * 2^16, so its sizes (the divisors)
/// step by at most 1.25x.
pub(crate) const WORD_BITS: usize = 15 << 16;
/// 64-bit words of a full word filter.
const WORD_WORDS: usize = WORD_BITS / 64;
/// Smallest word filter, in 64-bit words.
const WORD_MIN_WORDS: usize = 16;
/// Bits set per word.
pub(crate) const WORD_K: usize = 5;
/// A word filter is folded to the smallest size at which at most this percentage of its
/// bits is set (0.35^5: 0.53% false hits per word at most).
pub(crate) const WORD_MAX_FILL_PCT: u64 = 35;
/// A block whose full word filter has more than this percentage set gets no filter.
pub(crate) const WORD_USELESS_FILL_PCT: u64 = 60;
/// Most words of a search text the word index checks (later ones are not checked).
const MAX_WORDS: usize = 16;
/// Leading bytes of a chunk a cut inside an escape may have left before its first word.
const ESCAPE_TAIL: usize = 5;
/// Key domains of a word filter: a whole word, the start piece of a word a cut split
/// (at a chunk's start), its end piece (at a chunk's end).
const KEY_WORD: u64 = 0;
const KEY_START: u64 = 0x5354_4152_5400_0001;
const KEY_END: u64 = 0x454e_4400_0000_0002;

/// What the filters of an index file hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Flavor {
    /// Four-byte windows, for a contains search (`search-<gen>.pli`).
    Text,
    /// Words, for a word search (`words-<gen>.plw`).
    Words,
}

impl Flavor {
    fn magic(self) -> [u8; 8] {
        match self {
            Self::Text => MAGIC,
            Self::Words => WORD_MAGIC,
        }
    }

    fn end_magic(self) -> [u8; 8] {
        match self {
            Self::Text => END_MAGIC,
            Self::Words => WORD_END_MAGIC,
        }
    }

    /// File name of the index of sealed generation `generation`.
    pub(crate) fn file_name(self, generation: u64) -> String {
        match self {
            Self::Text => file_name(generation),
            Self::Words => word_file_name(generation),
        }
    }
}

/// File name of the word index of sealed generation `generation`.
pub(crate) fn word_file_name(generation: u64) -> String {
    format!("words-{generation:08}.plw")
}

/// Parses a word index file name.
pub(crate) fn parse_word_name(name: &str) -> Option<u64> {
    let n = name.strip_prefix("words-")?.strip_suffix(".plw")?;
    if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    n.parse().ok()
}

/// Filter key of a word (ASCII letters lowercased) in a domain: FNV-1a, then the
/// splitmix64 finaliser.
fn word_key(domain: u64, w: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ domain;
    for &b in w {
        h ^= u64::from(b.to_ascii_lowercase());
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h = (h ^ (h >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h = (h ^ (h >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

/// The bits of a key in a full word filter (take them modulo a folded size).
fn key_bits(key: u64) -> [u32; WORD_K] {
    let h1 = key >> 32;
    let h2 = (key & 0xffff_ffff) | 1;
    let mut out = [0u32; WORD_K];
    for (i, o) in out.iter_mut().enumerate() {
        let p = h1.wrapping_add((i as u64).wrapping_mul(h2)) % WORD_BITS as u64;
        *o = u32::try_from(p).unwrap_or(0);
    }
    out
}

/// Whether `w` 64-bit words is a size a word filter can be folded to.
fn word_size_ok(w: usize) -> bool {
    w >= WORD_MIN_WORDS && WORD_WORDS.is_multiple_of(w)
}
const TRAILER_LEN: usize = 36;
/// Bits of a block filter before it is halved.
const MAX_LOG: u32 = 19;
const LEGACY_LOG: u32 = 17;
const EDGE_BYTES: usize = 64 << 10;
const EDGE_LEN: usize = 8;
/// Smallest filter.
const MIN_LOG: u32 = 10;
/// A filter is halved while no more than this percentage of its bits would be set.
const MAX_FILL_PCT: u64 = 55;
/// Read buffer of a search over the file.
const READ_BUFFER: usize = 4 << 10;
/// Longest search text (bytes) that can rule out a chunk list: shorter than the smallest
/// chunk that is not a body's last (a quarter of the chunking threshold, at least 64
/// bytes), so a match spans at most two chunks.
pub(crate) const MAX_TEXT: usize = 64;

/// File name of the index of sealed generation `generation`.
pub(crate) fn file_name(generation: u64) -> String {
    format!("search-{generation:08}.pli")
}

/// Parses an index file name.
pub(crate) fn parse_name(name: &str) -> Option<u64> {
    let n = name.strip_prefix("search-")?.strip_suffix(".pli")?;
    if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    n.parse().ok()
}

/// The bit of a trigram in a filter of 2^[`LEGACY_LOG`] bits (mask it for a halved one).
fn tri_bit(a: u8, b: u8, c: u8) -> u32 {
    let v = (u32::from(a.to_ascii_lowercase()) << 16)
        | (u32::from(b.to_ascii_lowercase()) << 8)
        | u32::from(c.to_ascii_lowercase());
    v.wrapping_mul(0x9E37_79B1) >> (32 - LEGACY_LOG)
}

/// Multiplication permutes the four folded bytes. Fold a filter by masking
/// the result, exactly as the reader does.
fn gram(w: &[u8]) -> u64 {
    let key = u32::from_le_bytes([w[0], w[1], w[2], w[3]].map(|b| b.to_ascii_lowercase()));
    u64::from(key).wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

fn positions(key: u64, count: usize) -> impl Iterator<Item = usize> {
    let start = (key >> 32) as usize;
    let step = ((key >> 12) as usize) | 1;
    (0..count).map(move |i| start.wrapping_add(step.wrapping_mul(i)))
}

// A body and a chunk can deduplicate to the same ordinal. Include both kinds.
// A false hit here can make every chunk list in the file a candidate.
fn edge(bytes: &[u8], start: bool) -> impl Iterator<Item = usize> {
    let domain = if start { KEY_START } else { KEY_END };
    positions(word_key(domain, bytes), 4).map(|p| p & (EDGE_BYTES * 8 - 1))
}

fn crosses(edges: &[u8], text: &[u8]) -> bool {
    let has = |i: usize| edges[i / 8] & (1 << (i % 8)) != 0;
    text.len() > MAX_TEXT
        || (1..text.len()).any(|cut| {
            edge(&text[cut.saturating_sub(EDGE_LEN)..cut], false).all(has)
                && edge(&text[cut..(cut + EDGE_LEN).min(text.len())], true).all(has)
        })
}

/// The trigram bits of a search text (lowercased as the search matches), one per position
/// and at most 64 (later ones are not checked). Empty for a text shorter than three bytes:
/// then every block may hold it.
pub(crate) fn needle_bits(text: &[u8]) -> Vec<u32> {
    text.windows(3)
        .take(64)
        .map(|w| tri_bit(w[0], w[1], w[2]))
        .collect()
}

/// Writes the index of a sealed file next to it, as the segment writer goes: items as
/// they are added, a block's filter when it closes, a group's blocks when it closes.
pub(crate) struct TextIndexWriter {
    flavor: Flavor,
    w: BufWriter<File>,
    path: PathBuf,
    tmp: PathBuf,
    crc: crc32fast::Hasher,
    pos: u64,
    bits: Vec<u64>,
    edges: Vec<u8>,
    /// Chunk lists ([`ITEM_CHUNKED`] items), ascending by ordinal: ordinal and the
    /// blocks of its chunks (`None`: not all in this file).
    lists: Vec<(u32, Option<Vec<u32>>)>,
    /// First ordinal of each closed block, and of the open one.
    block_first: Vec<u32>,
    next_ord: u32,
    groups_off: Option<u64>,
    ngroups: u32,
}

impl TextIndexWriter {
    /// Starts the index of sealed generation `generation` in `dir`; its first item has
    /// ordinal `first_ord`.
    pub(crate) fn create(
        dir: &Path,
        generation: u64,
        first_ord: u32,
        flavor: Flavor,
    ) -> Result<Self> {
        let name = flavor.file_name(generation);
        let path = dir.join(&name);
        let tmp = dir.join(format!("{name}.tmp"));
        let f = qulight_wal::private_open_options()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)
            .map_err(|e| Error::io(format!("creating {}", tmp.display()), e))?;
        let words = match flavor {
            Flavor::Text => (1usize << MAX_LOG) / 64,
            Flavor::Words => WORD_WORDS,
        };
        let mut me = Self {
            flavor,
            w: BufWriter::with_capacity(64 << 10, f),
            path,
            tmp,
            crc: crc32fast::Hasher::new(),
            pos: 0,
            bits: vec![0; words],
            edges: if flavor == Flavor::Words {
                Vec::new()
            } else {
                vec![0; EDGE_BYTES]
            },
            lists: Vec::new(),
            block_first: vec![first_ord],
            next_ord: first_ord,
            groups_off: None,
            ngroups: 0,
        };
        me.write(&flavor.magic())?;
        Ok(me)
    }

    /// Adds the words of an item to the open block's word filter; for a chunk also the
    /// pieces of words a cut may have split (see the module doc).
    fn add_words(&mut self, kind: u8, body: &[u8]) {
        let bits = &mut self.bits;
        let mut add = |key: u64| {
            for b in key_bits(key) {
                let b = b as usize;
                bits[b / 64] |= 1 << (b % 64);
            }
        };
        for_each_word(body, |w| add(word_key(KEY_WORD, w)));
        if kind != ITEM_CHUNK || body.is_empty() {
            return;
        }
        for j in 0..=ESCAPE_TAIL.min(body.len() - 1) {
            let n = body[j..].iter().take_while(|b| is_word_byte(**b)).count();
            if n > 0 {
                add(word_key(KEY_WORD, &body[j..j + n]));
                add(word_key(KEY_START, &body[j..j + n]));
            }
        }
        let n = body.iter().rev().take_while(|b| is_word_byte(**b)).count();
        let tail = &body[body.len() - n..];
        for j in 0..=ESCAPE_TAIL.min(n.saturating_sub(1)) {
            if j < n {
                add(word_key(KEY_END, &tail[j..]));
            }
        }
    }

    fn write(&mut self, b: &[u8]) -> Result<()> {
        self.crc.update(b);
        self.pos += b.len() as u64;
        self.w
            .write_all(b)
            .map_err(|e| Error::io(format!("writing {}", self.tmp.display()), e))
    }

    /// Adds a content item to the open block.
    pub(crate) fn item(&mut self, kind: u8, body: &[u8]) {
        let ord = self.next_ord;
        self.next_ord += 1;
        if kind == ITEM_CHUNKED {
            let blocks = self.chunk_blocks(body);
            self.lists.push((ord, blocks));
            return;
        }
        if self.flavor == Flavor::Words {
            self.add_words(kind, body);
            return;
        }
        for n in 1..=body.len().min(EDGE_LEN) {
            for b in edge(&body[..n], true).chain(edge(&body[body.len() - n..], false)) {
                self.edges[b / 8] |= 1 << (b % 8);
            }
        }
        for w in body.windows(4) {
            for p in positions(gram(w), 2) {
                let b = p & (self.bits.len() * 64 - 1);
                self.bits[b / 64] |= 1 << (b % 64);
            }
        }
    }

    /// The blocks of the chunks a chunk list names, when they are all in this file.
    fn chunk_blocks(&self, list: &[u8]) -> Option<Vec<u32>> {
        let mut r = crate::codec::Reader::new(list, "chunk list");
        let n = r.len(list.len()).ok()?;
        let first = *self.block_first.first()?;
        let mut out = Vec::new();
        for _ in 0..n {
            let o = r.u32().ok()?;
            if o < first || o >= self.next_ord {
                return None;
            }
            let b = self.block_first.partition_point(|f| *f <= o) - 1;
            out.push(u32::try_from(b).ok()?);
        }
        out.sort_unstable();
        out.dedup();
        Some(out)
    }

    /// Writes the open block's filter (halved while it stays sparse).
    pub(crate) fn close_block(&mut self) -> Result<()> {
        let mut entry = Vec::new();
        if self.flavor == Flavor::Words {
            let words = fold_words(&mut self.bits);
            put_var(&mut entry, words as u64);
            for w in &self.bits[..words] {
                entry.extend_from_slice(&w.to_le_bytes());
            }
        } else {
            let mut words = self.bits.len();
            let mut log = MAX_LOG;
            while log > MIN_LOG {
                let half = words / 2;
                let set: u32 = (0..half)
                    .map(|i| (self.bits[i] | self.bits[i + half]).count_ones())
                    .sum();
                if u64::from(set) * 100 > MAX_FILL_PCT * (half as u64 * 64) {
                    break;
                }
                for i in 0..half {
                    self.bits[i] |= self.bits[i + half];
                }
                words = half;
                log -= 1;
            }
            entry.push(u8::try_from(log).unwrap_or(0));
            for w in &self.bits[..words] {
                entry.extend_from_slice(&w.to_le_bytes());
            }
        }
        self.write(&entry)?;
        self.bits.iter_mut().for_each(|w| *w = 0);
        self.block_first.push(self.next_ord);
        Ok(())
    }

    /// Writes which blocks the rows of a closed row group refer to.
    pub(crate) fn group(&mut self, rows: &[Row]) -> Result<()> {
        if self.groups_off.is_none() {
            self.groups_off = Some(self.pos);
        }
        // `block_first` ends with the end of the items (the open block is closed by now).
        let firsts = &self.block_first[..self.block_first.len() - 1];
        let end = self.next_ord;
        let mut blocks: Vec<u32> = Vec::new();
        let mut lists: Vec<u32> = Vec::new();
        let mut any = false;
        for o in rows.iter().flat_map(|r| r.refs.iter().copied()) {
            if firsts.first().is_none_or(|f| o < *f) || o >= end {
                any = true;
                break;
            }
            if let Ok(i) = self.lists.binary_search_by_key(&o, |l| l.0) {
                lists.push(u32::try_from(i).unwrap_or(u32::MAX));
            }
            let b = firsts.partition_point(|f| *f <= o) - 1;
            blocks.push(u32::try_from(b).unwrap_or(u32::MAX));
        }
        let mut entry = Vec::new();
        if any {
            put_var(&mut entry, 0);
        } else {
            blocks.sort_unstable();
            blocks.dedup();
            lists.sort_unstable();
            lists.dedup();
            put_var(
                &mut entry,
                ((blocks.len() as u64 + 1) << 1) | u64::from(!lists.is_empty()),
            );
            let mut prev = 0;
            for b in blocks {
                put_var(&mut entry, u64::from(b - prev));
                prev = b;
            }
            if !lists.is_empty() {
                put_var(&mut entry, lists.len() as u64);
                let mut prev = 0;
                for l in lists {
                    put_var(&mut entry, u64::from(l - prev));
                    prev = l;
                }
            }
        }
        self.ngroups += 1;
        self.write(&entry)
    }

    /// Writes the trailer, syncs and renames the file. Call before the sealed file gets
    /// its name: an index without its sealed file is deleted on open.
    pub(crate) fn finish(mut self, faults: &Faults) -> Result<PathBuf> {
        let groups_off = self.groups_off.unwrap_or(self.pos);
        let lists_off = self.pos;
        if !self.edges.is_empty() {
            if self.lists.is_empty() {
                self.write(&[0])?;
            } else {
                self.write(&[2])?;
                let edges = std::mem::take(&mut self.edges);
                self.write(&edges)?;
            }
        }
        let mut l = Vec::new();
        put_var(&mut l, self.lists.len() as u64);
        let mut prev = 0;
        for (o, blocks) in &self.lists {
            put_var(&mut l, u64::from(o - prev));
            prev = *o;
            match blocks {
                None => put_var(&mut l, 0),
                Some(bs) => {
                    put_var(&mut l, bs.len() as u64 + 1);
                    let mut pb = 0;
                    for &b in bs {
                        put_var(&mut l, u64::from(b - pb));
                        pb = b;
                    }
                }
            }
        }
        self.write(&l)?;
        let nblocks = u32::try_from(self.block_first.len() - 1).unwrap_or(u32::MAX);
        let mut t = Vec::with_capacity(TRAILER_LEN);
        t.extend_from_slice(&groups_off.to_le_bytes());
        t.extend_from_slice(&lists_off.to_le_bytes());
        t.extend_from_slice(&nblocks.to_le_bytes());
        t.extend_from_slice(&self.ngroups.to_le_bytes());
        self.write(&t)?;
        let c = self.crc.clone().finalize();
        let mut t = c.to_le_bytes().to_vec();
        t.extend_from_slice(&self.flavor.end_magic());
        self.w
            .write_all(&t)
            .map_err(|e| Error::io(format!("writing {}", self.tmp.display()), e))?;
        let f = self
            .w
            .into_inner()
            .map_err(|e| Error::io(format!("writing {}", self.tmp.display()), e.into_error()))?;
        faults.check("textidx.sync")?;
        f.sync_all()
            .map_err(|e| Error::io(format!("syncing {}", self.tmp.display()), e))?;
        drop(f);
        fs::rename(&self.tmp, &self.path)
            .map_err(|e| Error::io(format!("renaming {}", self.tmp.display()), e))?;
        Ok(self.path)
    }
}

/// Folds a full word filter in place to the smallest size it can take (see the module
/// doc) and returns that size in 64-bit words: 0 when the filter is too full to rule
/// anything out.
fn fold_words(bits: &mut [u64]) -> usize {
    let set = |w: usize, bits: &[u64]| -> u64 {
        (0..w)
            .map(|i| {
                let mut v = 0;
                let mut j = i;
                while j < WORD_WORDS {
                    v |= bits[j];
                    j += w;
                }
                u64::from(v.count_ones())
            })
            .sum()
    };
    let full = set(WORD_WORDS, bits);
    if full * 100 > WORD_USELESS_FILL_PCT * WORD_BITS as u64 {
        return 0;
    }
    let size = (WORD_MIN_WORDS..WORD_WORDS)
        .filter(|w| word_size_ok(*w))
        .find(|&w| set(w, bits) * 100 <= WORD_MAX_FILL_PCT * (w as u64 * 64))
        .unwrap_or(WORD_WORDS);
    for i in 0..size {
        let mut j = i + size;
        while j < WORD_WORDS {
            bits[i] |= bits[j];
            j += size;
        }
    }
    size
}

/// What the index says of one search text.
#[derive(Debug, Clone, Default)]
pub(crate) struct TextMatch {
    /// Per content block: it may hold the text.
    pub(crate) blocks: Vec<bool>,
    /// Per row group: it refers to such a block, or to such a chunk list.
    pub(crate) groups: Vec<bool>,
    /// Chunk lists (bodies stored as chunks) by ordinal, ascending: whether the body may
    /// hold the text.
    pub(crate) lists: Vec<(u32, bool)>,
    /// The filter cannot rule out a match crossing a chunk boundary.
    pub(crate) crosses: bool,
}

impl TextMatch {
    /// Whether the item with ordinal `o` (of this file, in block `block`) may hold the
    /// text.
    pub(crate) fn item_may(&self, o: u32, block: usize) -> bool {
        match self.lists.binary_search_by_key(&o, |l| l.0) {
            Ok(i) => self.lists[i].1,
            Err(_) => self.blocks.get(block).copied().unwrap_or(true),
        }
    }
}

/// Whether a body whose chunks lie in blocks with trigram masks `masks` (bit i: the
/// text's trigram at position i is in the block's filter) may hold a text of `len` bytes
/// with `n` trigram positions.
fn chunks_may(masks: &[u64], len: usize, n: usize) -> bool {
    if len > MAX_TEXT || n == 0 {
        return true;
    }
    // Positions from..to (trigrams wholly inside that part of the text).
    let span = |from: usize, to: usize| -> u64 {
        if to <= from {
            return 0;
        }
        let w = to - from;
        (if w >= 64 { u64::MAX } else { (1u64 << w) - 1 }) << from
    };
    let has = |m: u64| m == 0 || masks.iter().any(|b| b & m == m);
    if has(span(0, n)) {
        return true;
    }
    // A cut after byte k: trigrams at positions below k - 2 lie before it, those at
    // positions k and up after it.
    (1..len).any(|k| has(span(0, k.saturating_sub(2).min(n))) && has(span(k.min(n), n)))
}

/// Reads the substring index. Returns `None` for missing or invalid indexes
/// and for queries too short for this index version.
pub(crate) fn search(path: &Path, text: &[u8]) -> Option<TextMatch> {
    search_inner(path, Probe::Text(text)).ok().flatten()
}

/// Reads the word index at `path` for the words of a search text ([`WordProbe`]), with a
/// fixed read buffer. `None` when there is no index or it does not check out.
pub(crate) fn search_words(path: &Path, probe: &WordProbe) -> Option<TextMatch> {
    if probe.full.is_empty() {
        return None;
    }
    search_inner(path, Probe::Words(probe)).ok().flatten()
}

/// What a search looks for in an index file.
#[derive(Clone, Copy)]
enum Probe<'a> {
    Text(&'a [u8]),
    Words(&'a WordProbe),
}

/// The keys a word search looks for in a word index: per word, the word, and the pieces
/// a cut inside it leaves (an end piece and a start piece).
#[derive(Debug, Clone)]
pub(crate) struct WordProbe {
    /// The bits of each key in a full filter.
    keys: Vec<[u32; WORD_K]>,
    /// Per word: its key.
    full: Vec<usize>,
    /// Per word: the end and start piece keys of each cut inside it; `None` when it is
    /// too long to rule out a body stored as chunks (it could span three).
    cuts: Vec<Option<Vec<(usize, usize)>>>,
}

impl WordProbe {
    /// The probe of `words` (from [`crate::words::query_words`]); the first
    /// [`MAX_WORDS`] are checked.
    pub(crate) fn new(words: &[Vec<u8>]) -> Self {
        let mut keys = Vec::new();
        let mut key = |k: u64| {
            keys.push(key_bits(k));
            keys.len() - 1
        };
        let mut full = Vec::new();
        let mut cuts = Vec::new();
        for w in words.iter().take(MAX_WORDS) {
            full.push(key(word_key(KEY_WORD, w)));
            cuts.push((w.len() <= MAX_TEXT).then(|| {
                (1..w.len())
                    .map(|s| {
                        (
                            key(word_key(KEY_END, &w[..s])),
                            key(word_key(KEY_START, &w[s..])),
                        )
                    })
                    .collect()
            }));
        }
        Self { keys, full, cuts }
    }

    /// 64-bit words of a block's mask of keys.
    fn stride(&self) -> usize {
        self.keys.len().div_ceil(64).max(1)
    }

    /// Whether a block with key mask `m` holds every word.
    fn block_may(&self, m: &[u64]) -> bool {
        self.full.iter().all(|&k| has_key(m, k))
    }

    /// Whether a body whose chunks lie in blocks with key masks `masks` may hold every
    /// word: each one whole in a chunk's block, or cut, its end piece in one and its
    /// start piece in one.
    fn chunks_may(&self, masks: &[&[u64]]) -> bool {
        let any = |k: usize| masks.iter().any(|m| has_key(m, k));
        self.full.iter().zip(&self.cuts).all(|(&f, cuts)| {
            any(f)
                || cuts
                    .as_ref()
                    .is_none_or(|c| c.iter().any(|&(e, s)| any(e) && any(s)))
        })
    }
}

fn has_key(m: &[u64], k: usize) -> bool {
    m.get(k / 64).is_some_and(|w| w & (1 << (k % 64)) != 0)
}

fn filter_keys(text: &[u8], legacy: bool) -> Vec<u64> {
    if legacy {
        needle_bits(text).into_iter().map(u64::from).collect()
    } else {
        text.windows(4).take(64).map(gram).collect()
    }
}

impl Probe<'_> {
    fn flavor(self) -> Flavor {
        match self {
            Self::Text(_) => Flavor::Text,
            Self::Words(_) => Flavor::Words,
        }
    }
}

fn search_inner(path: &Path, probe: Probe<'_>) -> Result<Option<TextMatch>> {
    let flavor = probe.flavor();
    let ctx = |e| Error::io(format!("reading {}", path.display()), e);
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(ctx(e)),
    };
    let len = file.metadata().map_err(ctx)?.len();
    if len < (MAGIC.len() + TRAILER_LEN) as u64 {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(len - TRAILER_LEN as u64))
        .map_err(ctx)?;
    let mut tr = [0u8; TRAILER_LEN];
    file.read_exact(&mut tr).map_err(ctx)?;
    if tr[28..] != flavor.end_magic() {
        return Ok(None);
    }
    let mut trailer = crate::codec::Reader::new(&tr, "search index trailer");
    let groups_off = u64::from_le_bytes(trailer.array()?);
    let lists_off = u64::from_le_bytes(trailer.array()?);
    let nblocks = u32::from_le_bytes(trailer.array()?);
    let ngroups = u32::from_le_bytes(trailer.array()?);
    let want_crc = u32::from_le_bytes(trailer.array()?);
    file.seek(SeekFrom::Start(0)).map_err(ctx)?;
    let mut rd = CrcReader {
        r: BufReader::with_capacity(READ_BUFFER, file),
        hash: crc32fast::Hasher::new(),
        pos: 0,
    };
    let mut magic = [0u8; 8];
    rd.exact(&mut magic).map_err(ctx)?;
    // Every block and group takes at least one byte, so the counts are bounded by the
    // file's length before anything is sized by them (a crafted trailer).
    let legacy = flavor == Flavor::Text && magic == LEGACY_MAGIC;
    if (!legacy && magic != flavor.magic())
        || groups_off > lists_off
        || lists_off > len
        || u64::from(nblocks) > groups_off
        || u64::from(ngroups) > lists_off - groups_off
    {
        return Ok(None);
    }
    let mut count = 0;
    let read = match probe {
        Probe::Text(text) => {
            let bits = filter_keys(text, legacy);
            if bits.is_empty() {
                return Ok(None);
            }
            count = bits.len();
            read_blocks(&mut rd, &bits, nblocks, legacy)
        }
        Probe::Words(p) => read_word_blocks(&mut rd, p, nblocks),
    };
    let Some((blocks, masks)) = read.map_err(ctx)? else {
        return Ok(None);
    };
    if rd.pos != groups_off {
        return Ok(None);
    }
    let (mut groups, group_lists) = read_groups(&mut rd, &blocks, ngroups).map_err(ctx)?;
    if rd.pos != lists_off {
        return Ok(None);
    }
    let split = match probe {
        Probe::Text(text) if !legacy => rd.crosses(text).map_err(ctx)?,
        _ => false,
    };
    let Some(lists) = read_lists_for(&mut rd, probe, &masks, count, legacy, split).map_err(ctx)?
    else {
        return Ok(None);
    };
    for (gi, ls) in group_lists {
        let may = |l: &u64| {
            usize::try_from(*l)
                .ok()
                .and_then(|i| lists.get(i))
                .is_none_or(|x| x.1)
        };
        if ls.iter().any(may) {
            groups[gi] = true;
        }
    }
    // The trailer's first 24 bytes (offsets and counts) are covered by the CRC too.
    let mut rest = [0u8; 24];
    rd.exact(&mut rest).map_err(ctx)?;
    if rd.hash.finalize() != want_crc {
        return Ok(None);
    }
    Ok(Some(TextMatch {
        crosses: split || (legacy && lists.iter().any(|l| l.1)),
        blocks,
        groups,
        lists,
    }))
}

/// All window positions of a text of `n` positions.
fn full_mask(n: usize) -> u64 {
    if n >= 64 { u64::MAX } else { (1u64 << n) - 1 }
}

/// Per block: whether it may hold the text, and which of the text's window positions
/// its filter has. `None` for a bad filter size.
fn read_blocks(
    rd: &mut CrcReader,
    bits: &[u64],
    nblocks: u32,
    legacy: bool,
) -> std::io::Result<Option<(Vec<bool>, Vec<u64>)>> {
    let full = full_mask(bits.len());
    let mut blocks = Vec::with_capacity(nblocks as usize);
    let mut masks = Vec::with_capacity(nblocks as usize);
    let mut buf = Vec::new();
    for _ in 0..nblocks {
        let mut log = [0u8; 1];
        rd.exact(&mut log)?;
        let log = u32::from(log[0]);
        if log == 0 {
            blocks.push(true);
            masks.push(full);
            continue;
        }
        if !(MIN_LOG..=MAX_LOG).contains(&log) {
            return Ok(None);
        }
        let size = (1usize << log) / 8;
        buf.resize(size, 0);
        rd.exact(&mut buf)?;
        let mut have = 0u64;
        for (i, key) in bits.iter().enumerate() {
            let has = |pos: usize| {
                let b = pos & (size * 8 - 1);
                buf[b / 8] & (1 << (b % 8)) != 0
            };
            let found = if legacy {
                usize::try_from(*key).map_or(true, has)
            } else {
                positions(*key, 2).all(has)
            };
            if found {
                have |= 1 << i;
            }
        }
        blocks.push(have == full);
        masks.push(have);
    }
    Ok(Some((blocks, masks)))
}

/// Per block: whether it may hold every word, and which keys of `probe` its filter has
/// ([`WordProbe::stride`] 64-bit words per block). `None` for a bad filter size.
fn read_word_blocks(
    rd: &mut CrcReader,
    probe: &WordProbe,
    nblocks: u32,
) -> std::io::Result<Option<(Vec<bool>, Vec<u64>)>> {
    let stride = probe.stride();
    let mut blocks = Vec::with_capacity(nblocks as usize);
    let mut masks = Vec::with_capacity(nblocks as usize * stride);
    let mut buf = Vec::new();
    for _ in 0..nblocks {
        let size = rd.var()?;
        let Ok(size) = usize::try_from(size) else {
            return Ok(None);
        };
        if size == 0 {
            blocks.push(true);
            masks.extend(std::iter::repeat_n(u64::MAX, stride));
            continue;
        }
        if !word_size_ok(size) {
            return Ok(None);
        }
        let nbits = size * 64;
        buf.resize(size * 8, 0);
        rd.exact(&mut buf)?;
        let at = masks.len();
        masks.resize(at + stride, 0);
        for (k, bits) in probe.keys.iter().enumerate() {
            if bits.iter().all(|&bit| {
                let b = bit as usize % nbits;
                buf[b / 8] & (1 << (b % 8)) != 0
            }) {
                masks[at + k / 64] |= 1 << (k % 64);
            }
        }
        blocks.push(probe.block_may(&masks[at..]));
    }
    Ok(Some((blocks, masks)))
}

/// A row group (by number) and the chunk lists (by number) it refers to.
type GroupLists = (usize, Vec<u64>);

/// Per row group: whether a block it refers to may hold the text; and the groups that do
/// not but refer to chunk lists, with those lists.
fn read_groups(
    rd: &mut CrcReader,
    blocks: &[bool],
    ngroups: u32,
) -> std::io::Result<(Vec<bool>, Vec<GroupLists>)> {
    let mut groups = Vec::with_capacity(ngroups as usize);
    let mut pending = Vec::new();
    for gi in 0..ngroups as usize {
        let x = rd.var()?;
        if x == 0 {
            groups.push(true);
            continue;
        }
        let mut hit = false;
        let mut b = 0u64;
        for _ in 1..x / 2 {
            b += rd.var()?;
            hit |= blocks
                .get(usize::try_from(b).unwrap_or(usize::MAX))
                .copied()
                .unwrap_or(true);
        }
        if x & 1 == 1 {
            let count = rd.var()?;
            let mut ls = Vec::new();
            let mut l = 0u64;
            for _ in 0..count.min(u64::from(u32::MAX)) {
                l += rd.var()?;
                ls.push(l);
            }
            if !hit {
                pending.push((gi, ls));
            }
        }
        groups.push(hit);
    }
    Ok((groups, pending))
}

/// [`read_lists`] for a probe, with the key masks of the blocks ([`read_blocks`] or
/// [`read_word_blocks`]).
fn read_lists_for(
    rd: &mut CrcReader,
    probe: Probe<'_>,
    masks: &[u64],
    count: usize,
    legacy: bool,
    split: bool,
) -> std::io::Result<Option<Vec<(u32, bool)>>> {
    match probe {
        Probe::Text(text) => {
            let full = full_mask(count);
            let mut cm = Vec::new();
            read_lists(rd, &mut |bs: &[u64]| {
                cm.clear();
                cm.extend(bs.iter().map(|b| {
                    usize::try_from(*b)
                        .ok()
                        .and_then(|b| masks.get(b))
                        .copied()
                        .unwrap_or(full)
                }));
                if legacy {
                    chunks_may(&cm, text.len(), count)
                } else {
                    split || cm.contains(&full)
                }
            })
        }
        Probe::Words(p) => {
            let stride = p.stride();
            read_lists(rd, &mut |bs: &[u64]| {
                // A block number out of range may hold anything.
                let ms: Option<Vec<&[u64]>> = bs
                    .iter()
                    .map(|b| {
                        let at = usize::try_from(*b).ok()?.checked_mul(stride)?;
                        masks.get(at..at.checked_add(stride)?)
                    })
                    .collect();
                ms.is_none_or(|ms| p.chunks_may(&ms))
            })
        }
    }
}

/// The chunk lists by ordinal, with whether each body may hold the text (`chunks` says
/// so from the block numbers of its chunks). `None` when an ordinal is out of range.
fn read_lists(
    rd: &mut CrcReader,
    chunks: &mut dyn FnMut(&[u64]) -> bool,
) -> std::io::Result<Option<Vec<(u32, bool)>>> {
    let count = rd.var()?;
    if count > u64::from(u32::MAX) {
        return Ok(None);
    }
    let mut lists = Vec::new();
    let mut ord = 0u64;
    let mut cb: Vec<u64> = Vec::new();
    for _ in 0..count {
        ord += rd.var()?;
        let Ok(o) = u32::try_from(ord) else {
            return Ok(None);
        };
        let k = rd.var()?;
        let may = if k == 0 {
            true
        } else {
            cb.clear();
            let mut b = 0u64;
            for _ in 1..k.min(u64::from(u32::MAX)) {
                b += rd.var()?;
                cb.push(b);
            }
            chunks(&cb)
        };
        lists.push((o, may));
    }
    Ok(Some(lists))
}

/// A reader that keeps a CRC of what it read.
struct CrcReader {
    r: BufReader<File>,
    hash: crc32fast::Hasher,
    pos: u64,
}

impl CrcReader {
    fn crosses(&mut self, text: &[u8]) -> std::io::Result<bool> {
        let mut tag = [0u8];
        self.exact(&mut tag)?;
        match tag[0] {
            0 => Ok(false),
            2 => {
                let mut edges = vec![0; EDGE_BYTES];
                self.exact(&mut edges)?;
                Ok(crosses(&edges, text))
            }
            _ => Err(std::io::ErrorKind::InvalidData.into()),
        }
    }
    fn exact(&mut self, buf: &mut [u8]) -> std::io::Result<()> {
        self.r.read_exact(buf)?;
        self.hash.update(buf);
        self.pos += buf.len() as u64;
        Ok(())
    }

    fn var(&mut self) -> std::io::Result<u64> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let mut b = [0u8; 1];
            self.exact(&mut b)?;
            v |= u64::from(b[0] & 0x7f) << shift;
            if b[0] & 0x80 == 0 {
                return Ok(v);
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "varint too long",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::SpanRecord;

    fn row(refs: &[u32]) -> Row {
        Row {
            rec: SpanRecord::default(),
            refs: refs.to_vec(),
        }
    }

    #[test]
    fn finds_the_blocks_and_groups_that_may_hold_a_text() {
        let dir = tempfile::tempdir().unwrap();
        let mut w = TextIndexWriter::create(dir.path(), 7, 100, Flavor::Text).unwrap();
        // Block 0: ordinals 100, 101. Block 1: 102 (a chunk list: always read). Block 2:
        // 103.
        w.item(0, br#"{"text":"The Build FAILED with an error"}"#);
        w.item(0, br#"{"text":"all good"}"#);
        w.close_block().unwrap();
        w.item(ITEM_CHUNKED, b"\x02\x05\x06");
        w.close_block().unwrap();
        w.item(0, br#"{"text":"nothing to see here"}"#);
        w.close_block().unwrap();
        w.group(&[row(&[100]), row(&[101])]).unwrap();
        w.group(&[row(&[103])]).unwrap();
        w.group(&[row(&[102, 103])]).unwrap();
        w.group(&[row(&[99])]).unwrap();
        let p = w.finish(&Faults::none()).unwrap();
        assert_eq!(p.file_name().unwrap(), "search-00000007.pli");
        let m = search(&p, b"failed with").unwrap();
        assert_eq!(m.blocks, [true, false, false]);
        assert_eq!(m.groups, [true, false, true, true]);
        assert_eq!(m.lists, [(102, true)]);
        let m = search(&p, b"nothing to").unwrap();
        assert_eq!(m.blocks, [false, false, true]);
        assert_eq!(m.groups, [false, true, true, true]);
        // A group that refers to a chunk list only is read: the list is.
        let m = search(&p, b"zzqqxx").unwrap();
        assert_eq!(m.blocks, [false, false, false]);
        assert_eq!(m.groups, [false, false, true, true]);
        // Damage is found: no index.
        let mut b = fs::read(&p).unwrap();
        b[10] ^= 0x40;
        fs::write(&p, b).unwrap();
        assert!(search(&p, b"nothing to").is_none());
        assert!(search(&dir.path().join("none.pli"), b"abc").is_none());
        // A crafted trailer with huge counts is refused before anything is sized by them.
        let p = TextIndexWriter::create(dir.path(), 8, 0, Flavor::Text)
            .unwrap()
            .finish(&Faults::none())
            .unwrap();
        let mut b = fs::read(&p).unwrap();
        let tail = b.len() - TRAILER_LEN;
        b[tail + 16..tail + 24].fill(0xff);
        fs::write(&p, b).unwrap();
        assert!(search(&p, b"abc").is_none());
        assert_eq!(parse_name("search-00000007.pli"), Some(7));
        assert_eq!(needle_bits(b"ab").len(), 0);
    }

    #[test]
    fn substring_filter_keeps_every_split_of_a_query() {
        let dir = tempfile::tempdir().unwrap();
        let text = b"zebraFISH42";
        for cut in 1..text.len() {
            let mut w = TextIndexWriter::create(dir.path(), 1, 0, Flavor::Text).unwrap();
            w.item(ITEM_CHUNK, &text[..cut]);
            w.close_block().unwrap();
            // An existing whole item may have the same content as a chunk.
            w.item(0, &text[cut..]);
            w.item(ITEM_CHUNKED, b"\x02\x00\x01");
            w.close_block().unwrap();
            w.group(&[row(&[2])]).unwrap();
            let p = w.finish(&Faults::none()).unwrap();
            let m = search(&p, b"ZeBrAfish42").unwrap();
            assert!(m.crosses && m.groups[0] && m.item_may(2, 1));
            fs::remove_file(p).unwrap();
        }
    }

    #[test]
    fn an_unknown_index_format_falls_back_to_reading_content() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = TextIndexWriter::create(dir.path(), 1, 0, Flavor::Text).unwrap();
        writer.item(0, b"prefixNeedleSuffix");
        writer.close_block().unwrap();
        writer.group(&[row(&[0])]).unwrap();
        let path = writer.finish(&Faults::none()).unwrap();
        let mut bytes = fs::read(&path).unwrap();
        assert_eq!(&bytes[..8], b"PLTXTI04");
        assert!(search(&path, b"needle").unwrap().groups[0]);

        // The CRC is valid, so only the format check can reject this file.
        bytes[..8].copy_from_slice(b"PLTXTI99");
        let at = bytes.len() - TRAILER_LEN + 24;
        let crc = crc32fast::hash(&bytes[..at]);
        bytes[at..at + 4].copy_from_slice(&crc.to_le_bytes());
        fs::write(&path, bytes).unwrap();
        assert!(search(&path, b"needle").is_none());
    }

    #[test]
    fn legacy_trigram_index_is_still_readable() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("legacy.pli");
        let mut data = LEGACY_MAGIC.to_vec();
        data.push(10);
        let mut filter = [0u8; 128];
        for b in needle_bits(b"Build") {
            let i = b as usize % 1024;
            filter[i / 8] |= 1 << (i % 8);
        }
        data.extend_from_slice(&filter);
        let groups = data.len() as u64;
        data.extend_from_slice(&[4, 0, 0]);
        data.extend_from_slice(&groups.to_le_bytes());
        data.extend_from_slice(&(groups + 2).to_le_bytes());
        data.extend_from_slice(&1u32.to_le_bytes());
        data.extend_from_slice(&1u32.to_le_bytes());
        data.extend_from_slice(&crc32fast::hash(&data).to_le_bytes());
        data.extend_from_slice(&END_MAGIC);
        fs::write(&p, data).unwrap();
        assert!(search(&p, b"uiL").unwrap().groups[0]);
        assert!(!search(&p, b"coffee").unwrap().groups[0]);
    }

    #[test]
    fn a_chunked_body_may_hold_a_text_wholly_in_a_chunk_or_across_a_cut() {
        // "zebrafish": 9 bytes, trigram positions 0..7.
        let all = full_mask(7);
        assert!(chunks_may(&[all], 9, 7));
        // "zebr" | "afish": positions 0..2 in one chunk, 4..7 in the next.
        assert!(chunks_may(&[0b0000_0011, 0b0111_0000], 9, 7));
        // Pieces that no cut explains.
        assert!(!chunks_may(&[0b0000_0001, 0b0100_0000], 9, 7));
        assert!(!chunks_may(&[], 9, 7));
        // A text that could span three chunks rules nothing out.
        assert!(chunks_may(&[], MAX_TEXT + 1, 63));
    }

    fn probe(text: &str) -> WordProbe {
        WordProbe::new(&crate::words::query_words(text.as_bytes()))
    }

    /// Random IDs to exercise word filters on high-cardinality text.
    fn ids(seed: u64, n: usize) -> String {
        let mut x = seed;
        (0..n)
            .map(|_| {
                x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                format!("id_{x:016x}")
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn the_word_index_rules_out_words_in_no_block() {
        let dir = tempfile::tempdir().unwrap();
        let mut w = TextIndexWriter::create(dir.path(), 7, 100, Flavor::Words).unwrap();
        // Block 0: ordinals 100, 101. Block 1: 102. Block 2: 103 (a chunk list).
        w.item(
            0,
            format!(
                r#"{{"text":"The Build FAILED\nwith an error {}"}}"#,
                ids(1, 2000)
            )
            .as_bytes(),
        );
        w.item(0, br#"{"text":"all good"}"#);
        w.close_block().unwrap();
        w.item(
            0,
            format!(r#"{{"text":"quokka {}"}}"#, ids(2, 20)).as_bytes(),
        );
        w.close_block().unwrap();
        w.item(ITEM_CHUNKED, b"\x01\x05");
        w.close_block().unwrap();
        w.group(&[row(&[100]), row(&[101])]).unwrap();
        w.group(&[row(&[102])]).unwrap();
        w.group(&[row(&[103])]).unwrap();
        let p = w.finish(&Faults::none()).unwrap();
        assert_eq!(p.file_name().unwrap(), "words-00000007.plw");
        let m = search_words(&p, &probe("failed with")).unwrap();
        assert_eq!(m.blocks, [true, false, false]);
        assert_eq!(m.groups, [true, false, true]);
        let m = search_words(&p, &probe("QUOKKA")).unwrap();
        assert_eq!(m.blocks, [false, true, false]);
        // A random word is in no block: only the chunk list (its chunks are elsewhere)
        // is read.
        let m = search_words(&p, &probe("zqxjvkw")).unwrap();
        assert_eq!(m.blocks, [false, false, false]);
        assert_eq!(m.groups, [false, false, true]);
        // Not a contains index: a piece of a word is ruled out.
        let m = search_words(&p, &probe("buil")).unwrap();
        assert_eq!(m.blocks, [false, false, false]);
        // The substring reader does not take a word index, nor the other way round.
        assert!(search(&p, b"quokka").is_none());
        assert!(search_words(&dir.path().join("none.plw"), &probe("x")).is_none());
        assert!(search_words(&p, &probe("")).is_none());
        // Damage is found.
        let mut b = fs::read(&p).unwrap();
        b[20] ^= 0x40;
        fs::write(&p, b).unwrap();
        assert!(search_words(&p, &probe("quokka")).is_none());
        assert_eq!(parse_word_name("words-00000007.plw"), Some(7));
        assert_eq!(parse_word_name("words-.plw"), None);
    }

    #[test]
    fn word_filters_fold_to_their_size_and_keep_few_false_hits() {
        let dir = tempfile::tempdir().unwrap();
        let mut w = TextIndexWriter::create(dir.path(), 9, 0, Flavor::Words).unwrap();
        // 50 blocks of 4,000 distinct ids each.
        for b in 0..50 {
            w.item(0, ids(b, 4000).as_bytes());
            w.close_block().unwrap();
        }
        w.group(&[row(&(0..50).collect::<Vec<_>>())]).unwrap();
        let p = w.finish(&Faults::none()).unwrap();
        // About 4,000 words at most 35% full with 5 bits each: 11.6 bits a word at least,
        // folded in steps of 1.25x, so under 14.5 bits a word (7.3 KiB a block).
        let size = fs::metadata(&p).unwrap().len();
        assert!(size < 50 * 8 * 1024, "{size}");
        assert!(size > 50 * 5 * 1024, "{size}");
        let mut false_hits = 0;
        for i in 0..200 {
            let m = search_words(&p, &probe(&format!("nothere{i}"))).unwrap();
            false_hits += m.blocks.iter().filter(|b| **b).count();
        }
        // 10,000 checks at under 0.6% each.
        assert!(false_hits < 100, "{false_hits}");
        // Every stored word is found in its block.
        let m = search_words(&p, &probe(&ids(7, 4000)[..19])).unwrap();
        assert!(m.blocks[7]);
    }

    #[test]
    fn a_full_word_filter_is_left_out() {
        let mut bits = vec![u64::MAX; WORD_WORDS];
        assert_eq!(fold_words(&mut bits), 0);
        let mut bits = vec![0u64; WORD_WORDS];
        assert_eq!(fold_words(&mut bits), WORD_MIN_WORDS);
        assert!(word_size_ok(WORD_WORDS));
        assert!(word_size_ok(WORD_WORDS / 5));
        assert!(!word_size_ok(WORD_WORDS / 7));
        assert!(!word_size_ok(8));
    }

    #[test]
    fn a_word_cut_between_two_chunks_is_found_and_others_are_not() {
        let dir = tempfile::tempdir().unwrap();
        let mut w = TextIndexWriter::create(dir.path(), 3, 0, Flavor::Words).unwrap();
        // A body "... the zebra\nfish ... quokka" cut in "zebra" and in the escape.
        w.item(ITEM_CHUNK, format!("{} the zeb", ids(3, 50)).as_bytes());
        w.close_block().unwrap();
        w.item(ITEM_CHUNK, b"ra\\");
        w.item(
            ITEM_CHUNK,
            format!("nfish {} quokka", ids(4, 50)).as_bytes(),
        );
        w.close_block().unwrap();
        // The chunk list: 3 chunks, ordinals 0, 1, 2.
        w.item(ITEM_CHUNKED, b"\x03\x00\x01\x02");
        w.close_block().unwrap();
        w.group(&[row(&[3])]).unwrap();
        let p = w.finish(&Faults::none()).unwrap();
        let may = |text: &str| search_words(&p, &probe(text)).unwrap().lists[0].1;
        assert!(may("zebra"));
        assert!(may("fish"));
        assert!(may("quokka the"));
        assert!(!may("zqxjvkw"));
        assert!(!may("zebrafish"));
        assert!(!may("quokka zqxjvkw"));
    }
}
