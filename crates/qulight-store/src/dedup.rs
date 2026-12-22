//! The set of content hashes stored for one project and day, with their ordinals.
//!
//! Most entries sit in one sorted vector (20 bytes each, no per-entry overhead); entries
//! added since the last flush sit in a small hash map and are merged in by
//! [`Dedup::compact`].

use std::collections::HashMap;

use crate::record::Hash;

/// Hash to ordinal map of one project and day.
#[derive(Debug, Default)]
pub(crate) struct Dedup {
    sorted: Vec<(Hash, u32)>,
    recent: HashMap<Hash, u32>,
}

impl Dedup {
    /// A map holding `entries` (any order).
    pub(crate) fn from_entries(mut entries: Vec<(Hash, u32)>) -> Self {
        entries.sort_unstable_by_key(|e| e.0);
        entries.dedup_by(|a, b| a.0 == b.0);
        entries.shrink_to_fit();
        Self {
            sorted: entries,
            recent: HashMap::new(),
        }
    }

    /// The ordinal of `h`, if stored.
    pub(crate) fn get(&self, h: &Hash) -> Option<u32> {
        if let Some(&o) = self.recent.get(h) {
            return Some(o);
        }
        self.sorted
            .binary_search_by(|e| e.0.cmp(h))
            .ok()
            .map(|i| self.sorted[i].1)
    }

    /// Records `h` at ordinal `o`.
    pub(crate) fn insert(&mut self, h: Hash, o: u32) {
        self.recent.insert(h, o);
    }

    /// Moves recent entries into the sorted vector.
    pub(crate) fn compact(&mut self) {
        if self.recent.is_empty() {
            return;
        }
        self.sorted.reserve_exact(self.recent.len());
        self.sorted.extend(self.recent.drain());
        self.sorted.sort_unstable_by_key(|e| e.0);
        self.recent = HashMap::new();
    }

    /// Bytes held, roughly.
    pub(crate) fn heap_bytes(&self) -> usize {
        self.sorted.capacity() * 20 + self.recent.capacity() * 24
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn get_insert_compact_forget() {
        let h = |i: u8| [i; 16];
        let mut d = Dedup::from_entries(vec![(h(3), 0), (h(1), 1)]);
        assert_eq!(d.get(&h(1)), Some(1));
        d.insert(h(2), 2);
        assert_eq!(d.get(&h(2)), Some(2));
        d.compact();
        assert_eq!(d.get(&h(2)), Some(2));
        assert_eq!(d.get(&h(9)), None);
        assert_eq!(d.get(&h(3)), Some(0));
    }
}
