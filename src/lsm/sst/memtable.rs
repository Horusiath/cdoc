use crate::lsm::art::{Art, Iter};

/// In-memory buffer for recent writes.
///
/// Backed by a copy-on-write adaptive radix tree, so flush iterates in key order,
/// prefix scans are a subtree walk, and forking a transaction is O(1).
#[derive(Clone, Default)]
pub struct MemTable {
    entries: Art,
}

impl MemTable {
    /// Creates an empty MemTable.
    pub fn new() -> Self {
        MemTable {
            entries: Art::new(),
        }
    }

    /// Inserts a key-value pair. Returns `true` when an existing key was replaced.
    pub fn insert(&mut self, key: &[u8], value: &[u8]) -> bool {
        self.entries.insert(key, value)
    }

    /// Looks up a single key.
    pub fn get(&self, key: &[u8]) -> Option<&[u8]> {
        self.entries.get(key)
    }

    /// Returns an iterator over all entries whose key starts with `prefix`,
    /// in sorted order.
    pub fn scan<'a>(&'a self, prefix: &'a [u8]) -> Iter<'a> {
        self.entries.scan(prefix)
    }

    /// Iterates over all entries in sorted key order.
    pub fn iter(&self) -> Iter<'_> {
        self.entries.iter()
    }

    /// Approximate heap size of stored data (keys + values).
    pub fn estimated_size(&self) -> usize {
        self.entries.estimated_size()
    }

    /// Number of stored entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the MemTable holds no entries.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_and_get() {
        let mut mt = MemTable::new();
        assert!(mt.get(b"a").is_none());
        assert!(!mt.insert(b"a", b"v1"));
        assert_eq!(mt.get(b"a"), Some(b"v1".as_slice()));
    }

    #[test]
    fn insert_overwrites_previous_value() {
        let mut mt = MemTable::new();
        mt.insert(b"a", b"v1");
        assert!(mt.insert(b"a", b"v2"));
        assert_eq!(mt.get(b"a"), Some(b"v2".as_slice()));
        assert_eq!(mt.len(), 1);
    }

    #[test]
    fn scan_prefix() {
        let mut mt = MemTable::new();
        mt.insert(b"abc/1", b"v1");
        mt.insert(b"abc/2", b"v2");
        mt.insert(b"abd/1", b"v3");
        mt.insert(b"xyz", b"v4");

        let results: Vec<_> = mt.scan(b"abc/").collect();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0], (b"abc/1".as_slice(), b"v1".as_slice()));
        assert_eq!(results[1], (b"abc/2".as_slice(), b"v2".as_slice()));
    }

    #[test]
    fn iter_sorted() {
        let mut mt = MemTable::new();
        mt.insert(b"c", b"3");
        mt.insert(b"a", b"1");
        mt.insert(b"b", b"2");

        let keys: Vec<&[u8]> = mt.iter().map(|(k, _)| k).collect();
        assert_eq!(keys, vec![b"a".as_slice(), b"b", b"c"]);
    }

    #[test]
    fn estimated_size_tracks_bytes() {
        let mut mt = MemTable::new();
        assert!(mt.is_empty());
        assert_eq!(mt.estimated_size(), 0);
        mt.insert(b"key", b"val"); // 3 + 3 = 6
        assert_eq!(mt.estimated_size(), 6);
        mt.insert(b"key", b"longer"); // replace: size = 6 - 3 + 6 = 9
        assert_eq!(mt.estimated_size(), 9);
        assert!(!mt.is_empty());
    }
}
