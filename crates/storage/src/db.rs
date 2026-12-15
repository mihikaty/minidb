use std::collections::BTreeMap;
use std::ops::Bound;

/// The database handle.
///
/// Keys and values are raw bytes (`Vec<u8>`), not strings. Real storage
/// engines work on bytes so that callers can store anything, and so the
/// vector index and SQL layer can encode keys however they need.
///
/// For now the only state is an in-memory sorted map (the memtable). A
/// `BTreeMap` keeps keys in sorted order, which is what makes `scan` cheap
/// and what lets the memtable be written out as a sorted SSTable later.
#[derive(Debug, Default)]
pub struct Db {
    memtable: BTreeMap<Vec<u8>, Vec<u8>>,
}

impl Db {
    /// Create an empty database.
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert or overwrite `key` with `value`.
    ///
    /// The caller only lends us the bytes (`&[u8]`), so we store our own
    /// copies. The map must own its data because it outlives this call.
    pub fn put(&mut self, key: &[u8], value: &[u8]) {
        self.memtable.insert(key.to_vec(), value.to_vec());
    }

    /// Return the value for `key`, or `None` if it doesn't exist.
    ///
    /// Returns an owned copy rather than a reference into the map. Once
    /// values can come from SSTables on disk (Task 3), there is no in-memory
    /// value to point at, so the API returns owned bytes from the start.
    pub fn get(&self, key: &[u8]) -> Option<Vec<u8>> {
        // Looking up a `Vec<u8>` key with a `&[u8]` works because
        // `Vec<u8>: Borrow<[u8]>`, so no allocation is needed for the lookup.
        self.memtable.get(key).cloned()
    }

    /// Remove `key`. Deleting a key that doesn't exist is not an error.
    ///
    /// In Task 3 this becomes a tombstone write: once older copies of a key
    /// can live in files on disk, removing it from memory is not enough.
    pub fn delete(&mut self, key: &[u8]) {
        self.memtable.remove(key);
    }

    /// Return all key-value pairs with `start <= key < end`, in key order.
    ///
    /// The range is half-open (end excluded) so that adjacent scans like
    /// `[a, m)` and `[m, z)` never overlap or skip a key.
    ///
    /// If `start >= end`, returns an empty vec instead of panicking.
    pub fn scan(&self, start: &[u8], end: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
        // `BTreeMap::range` panics when start > end, and an empty half-open
        // range (start == end) has nothing in it anyway.
        if start >= end {
            return Vec::new();
        }

        self.memtable
            .range::<[u8], _>((Bound::Included(start), Bound::Excluded(end)))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// Number of live keys.
    pub fn len(&self) -> usize {
        self.memtable.len()
    }

    /// True if the database holds no keys.
    pub fn is_empty(&self) -> bool {
        self.memtable.is_empty()
    }
}
