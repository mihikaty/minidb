//! The live tables, arranged in two levels.
//!
//! - **Level 0** holds tables as they were flushed. Their key ranges overlap,
//!   because every flush covers whatever keys were written at the time. A read
//!   has to ask them one by one, newest first.
//! - **Level 1** holds what compaction produced. Its tables never overlap and
//!   are kept in key order, so together they act like one big sorted table:
//!   at most one of them can hold a given key.
//!
//! Everything in level 0 is newer than everything in level 1, so level 0 is
//! always asked first.

use std::collections::BTreeSet;
use std::sync::Arc;

use crate::error::Result;
use crate::merge::Source;
use crate::sst;
use crate::value::Value;

/// An open table and the ID the manifest knows it by.
///
/// The reader is shared, so copying a `Table` doesn't open the file again. The
/// file is closed when the last copy is gone.
#[derive(Debug, Clone)]
pub(crate) struct Table {
    pub id: u64,
    pub reader: Arc<sst::Reader>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Levels {
    /// Oldest first, which is also ID order.
    pub l0: Vec<Table>,
    /// In key order, with no overlaps and no empty tables.
    pub l1: Vec<Table>,
}

impl Levels {
    /// Sort opened tables into levels. `tables` must be in ID order.
    pub(crate) fn new(tables: Vec<Table>, level1: &BTreeSet<u64>) -> Self {
        let (mut l1, l0): (Vec<_>, Vec<_>) =
            tables.into_iter().partition(|t| level1.contains(&t.id));
        // Level 1 tables don't overlap, so ordering them by last key orders
        // them by every key.
        l1.sort_by(|a, b| a.reader.last_key().cmp(&b.reader.last_key()));
        Self { l0, l1 }
    }

    /// Look `key` up in level 0 and then level 1. The result means the same as
    /// for [`sst::Reader::get`].
    pub(crate) fn get(&self, key: &[u8]) -> Result<Option<Value>> {
        for table in self.l0.iter().rev() {
            if let Some(value) = table.reader.get(key)? {
                return Ok(Some(value)); // a tombstone stops the search too
            }
        }
        // The same trick as the block index inside a table: the first table
        // whose last key is >= `key` is the only one that can hold it.
        match self.l1.get(first_reaching(&self.l1, key)) {
            Some(table) => table.reader.get(key),
            None => Ok(None),
        }
    }

    /// Sorted sources for a merge over `start <= key < end`, newest first.
    pub(crate) fn sources(&self, start: &[u8], end: Option<&[u8]>) -> Vec<Source<'static>> {
        let mut sources: Vec<Source<'static>> = Vec::new();
        for table in self.l0.iter().rev() {
            sources.push(Box::new(table.reader.range(start, end)));
        }
        // Stop after the first table that reaches `end`: later ones are past it.
        let from = first_reaching(&self.l1, start);
        let to = end.map_or(self.l1.len(), |end| {
            (first_reaching(&self.l1, end) + 1).min(self.l1.len())
        });
        if from < to {
            sources.push(chain(&self.l1[from..to], start, end));
        }
        sources
    }
}

/// Read non-overlapping tables one after another as a single sorted source.
///
/// Giving the merge one source instead of one per table keeps its heap small,
/// and only the table being read has a block in memory.
pub(crate) fn chain(tables: &[Table], start: &[u8], end: Option<&[u8]>) -> Source<'static> {
    let tables = tables.to_vec();
    let start = start.to_vec();
    let end = end.map(<[u8]>::to_vec);
    Box::new(
        tables
            .into_iter()
            .flat_map(move |table| table.reader.range(&start, end.as_deref())),
    )
}

/// Index of the first table, in key order, whose last key is >= `key`.
pub(crate) fn first_reaching(tables: &[Table], key: &[u8]) -> usize {
    tables.partition_point(|table| table.reader.last_key() < Some(key))
}
