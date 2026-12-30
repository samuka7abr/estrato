//! Ordered in-memory table. A `BTreeMap` behind a lock until the stage 2
//! profile says otherwise (ADR 0004).

use std::collections::BTreeMap;

use bytes::Bytes;

/// Bytes charged per entry on top of key and value, for the map node, the two
/// `Bytes` handles and the two heap blocks, so that the configured cap is close
/// to real memory. Measured with glibc malloc at 160 to 170.
const ENTRY_OVERHEAD: usize = 160;

/// Newest state of a key at one level of the tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    Value(Bytes),
    /// Deleted. It hides older values until compaction drops both.
    Tombstone,
}

impl Entry {
    fn len(&self) -> usize {
        match self {
            Entry::Value(value) => value.len(),
            Entry::Tombstone => 0,
        }
    }
}

#[derive(Debug, Default)]
pub struct Memtable {
    entries: BTreeMap<Bytes, Entry>,
    bytes: usize,
}

impl Memtable {
    pub fn insert(&mut self, key: Bytes, entry: Entry) {
        let (key_len, entry_len) = (key.len(), entry.len());
        match self.entries.insert(key, entry) {
            Some(old) => self.bytes = self.bytes - old.len() + entry_len,
            None => self.bytes += key_len + entry_len + ENTRY_OVERHEAD,
        }
    }

    /// `None` means this table knows nothing about the key: look further down.
    pub fn get(&self, key: &[u8]) -> Option<&Entry> {
        self.entries.get(key)
    }

    /// Entries in key order, which is what a flush writes.
    pub fn iter(&self) -> impl Iterator<Item = (&Bytes, &Entry)> {
        self.entries.iter()
    }

    pub fn approximate_bytes(&self) -> usize {
        self.bytes
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overwrite_and_delete_keep_the_size_right() {
        let mut table = Memtable::default();
        table.insert("key".into(), Entry::Value("12345".into()));
        assert_eq!(table.approximate_bytes(), 3 + 5 + ENTRY_OVERHEAD);
        table.insert("key".into(), Entry::Value("1".into()));
        assert_eq!(table.approximate_bytes(), 3 + 1 + ENTRY_OVERHEAD);
        table.insert("key".into(), Entry::Tombstone);
        assert_eq!(table.approximate_bytes(), 3 + ENTRY_OVERHEAD);
        assert_eq!(table.get(b"key"), Some(&Entry::Tombstone));
        assert_eq!(table.get(b"other"), None);
    }
}
