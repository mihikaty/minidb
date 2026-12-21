//! K-way merge of sorted sources, for `scan` and compaction.
//!
//! Each source is already sorted, so the next key overall is the smallest of
//! the sources' next keys. A heap finds it in O(log k) instead of O(k).
//! Sources are numbered newest first: when several hold the same key, the
//! lowest number wins and the older copies are thrown away.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use crate::error::Result;
use crate::value::Value;

pub(crate) type Source<'a> = Box<dyn Iterator<Item = Result<(Vec<u8>, Value)>> + 'a>;

/// The next entry of one source. `Reverse` turns Rust's max-heap into a
/// min-heap, ordered by key and then by source number.
type Head = Reverse<(Vec<u8>, usize, Value)>;

/// The merge itself: the newest version of every key, in key order. Tombstones
/// are included, because what to do with one depends on the caller.
pub(crate) struct Merge<'a> {
    sources: Vec<Source<'a>>,
    heads: BinaryHeap<Head>,
}

impl<'a> Merge<'a> {
    /// `sources` must be ordered newest first.
    pub(crate) fn new(sources: Vec<Source<'a>>) -> Result<Self> {
        let mut merge = Merge {
            heads: BinaryHeap::with_capacity(sources.len()),
            sources,
        };
        for i in 0..merge.sources.len() {
            merge.advance(i)?;
        }
        Ok(merge)
    }

    /// Move source `i`'s next entry onto the heap.
    fn advance(&mut self, i: usize) -> Result<()> {
        if let Some(entry) = self.sources[i].next() {
            let (key, value) = entry?;
            self.heads.push(Reverse((key, i, value)));
        }
        Ok(())
    }

    /// After an error, the merge must not be used again: the source that failed
    /// is no longer taking part, so its keys would silently go missing.
    pub(crate) fn try_next(&mut self) -> Result<Option<(Vec<u8>, Value)>> {
        let Some(Reverse((key, i, value))) = self.heads.pop() else {
            return Ok(None);
        };
        self.advance(i)?;
        // Discard older versions of the same key.
        while self.heads.peek().is_some_and(|head| head.0 .0 == key) {
            if let Some(Reverse((_, older, _))) = self.heads.pop() {
                self.advance(older)?;
            }
        }
        Ok(Some((key, value)))
    }
}

/// Iterator returned by [`Db::scan`](crate::Db::scan).
///
/// It borrows the database, so the compiler rejects writes while a scan is
/// still in use. A compaction can finish during a scan, but the scan keeps
/// reading the tables it started with, which hold the same data.
pub struct Scan<'a> {
    merge: Merge<'a>,
}

impl<'a> Scan<'a> {
    /// `sources` must be ordered newest first.
    pub(crate) fn new(sources: Vec<Source<'a>>) -> Result<Self> {
        let merge = Merge::new(sources)?;
        Ok(Self { merge })
    }

    fn try_next(&mut self) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        while let Some((key, value)) = self.merge.try_next()? {
            // A tombstone hides the key altogether.
            if let Some(value) = value {
                return Ok(Some((key, value)));
            }
        }
        Ok(None)
    }
}

impl Iterator for Scan<'_> {
    type Item = Result<(Vec<u8>, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        let next = self.try_next();
        if next.is_err() {
            // Carrying on would silently skip keys, so the scan ends here.
            self.merge.heads.clear();
        }
        next.transpose()
    }
}

impl std::fmt::Debug for Scan<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Scan")
            .field("sources", &self.merge.sources.len())
            .finish_non_exhaustive()
    }
}
