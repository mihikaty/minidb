//! Compaction: merging level 0 into level 1.
//!
//! Flushes only ever add tables. Left alone, an overwritten value stays on
//! disk forever, and a read has more and more tables to ask. Compaction merges
//! tables together and keeps only the newest version of each key.
//!
//! Once level 0 holds [`L0_LIMIT`] tables, *all* of them are merged with the
//! level 1 tables whose key range they touch. The result replaces them in
//! level 1, and level 1 tables outside that range aren't rewritten.
//!
//! **Why all of level 0?** Its tables overlap. If an older one were left
//! behind, its old values would sit in level 0, above the newer ones that
//! moved to level 1, and reads would find the old ones first.
//!
//! **Why can every tombstone be dropped?** A tombstone exists to hide an older
//! version of its key. Anything older is in level 0 or in a level 1 table
//! covering that key, and all of those are part of this merge. Nothing is left
//! to hide. (With a third level this would stop being true.)

use std::fs;
use std::ops::Range;

use super::{Db, Step};
use crate::error::Result;
use crate::files::table_path;
use crate::levels::{chain, first_reaching, Levels, Table};
use crate::manifest::Change;
use crate::merge::{Merge, Source};
use crate::sst;

/// How many level 0 tables trigger a compaction. Lower means fewer tables per
/// read, higher means data is rewritten less often.
pub(super) const L0_LIMIT: usize = 4;

impl Db {
    /// Merge level 0 into level 1.
    ///
    /// As with a flush, a crash between any two steps loses nothing. Step 3 is
    /// the moment the compaction "happens": before it, a reopen uses the old
    /// tables and deletes the new ones; after it, the other way around.
    pub(super) fn compact(&mut self) -> Result<()> {
        // 1. Choose the tables.
        let overlap = overlapping_l1(&self.levels)?;
        let l1_inputs = &self.levels.l1[overlap.clone()];
        let mut inputs = Vec::new();
        let mut max_seq = 0;
        for table in self.levels.l0.iter().chain(l1_inputs) {
            inputs.push(table.id);
            max_seq = max_seq.max(table.reader.max_seq());
        }

        // 2. Write the merged tables. Nothing refers to them yet.
        let mut sources: Vec<Source<'_>> = Vec::new();
        for table in self.levels.l0.iter().rev() {
            sources.push(Box::new(table.reader.range(&[], None)));
        }
        sources.push(chain(l1_inputs, &[], None)); // oldest, so last
        let outputs = self.write_merged(Merge::new(sources)?, max_seq)?;
        self.crash_point(Step::OutputsWritten)?;

        // 3. Swap old for new in one edit, so no reopen can see a mix.
        let mut edit = Vec::new();
        for table in &outputs {
            edit.extend([Change::AddTable(table.id), Change::ToLevel1(table.id)]);
        }
        edit.extend(inputs.iter().copied().map(Change::RemoveTable));
        edit.push(Change::LastSeq(max_seq));
        self.manifest.append(&edit)?;
        self.crash_point(Step::SwapRecorded)?;

        // 4. Use the new tables. They go exactly where the old ones were,
        //    which keeps level 1 in key order.
        self.levels.l0.clear();
        self.levels.l1.splice(overlap, outputs);

        // 5. Delete the old files.
        for id in inputs {
            fs::remove_file(table_path(&self.dir, id))?;
            self.crash_point(Step::InputDeleted)?;
        }
        Ok(())
    }

    /// Write the live entries of `merge` to new tables and open them.
    ///
    /// A table is closed once it holds as much as a full memtable. One huge
    /// table would be simpler, but then any overlap at all would mean
    /// rewriting all of level 1.
    fn write_merged(&self, mut merge: Merge<'_>, max_seq: u64) -> Result<Vec<Table>> {
        let mut outputs = Vec::new();
        let mut next_id = self.manifest.next_table_id();
        let mut current: Option<(sst::Writer, usize)> = None;

        while let Some((key, value)) = merge.try_next()? {
            let Some(value) = value else {
                continue; // a tombstone with nothing left to hide
            };
            let (mut writer, mut bytes) = match current.take() {
                Some(open) => open,
                None => (sst::Writer::create(&table_path(&self.dir, next_id))?, 0),
            };
            writer.add(&key, Some(&value))?;
            bytes += key.len() + value.len();
            if bytes >= self.options.memtable_limit {
                outputs.push(self.finish_output(writer, next_id, max_seq)?);
                next_id += 1;
            } else {
                current = Some((writer, bytes));
            }
        }
        if let Some((writer, _)) = current {
            outputs.push(self.finish_output(writer, next_id, max_seq)?);
        }
        Ok(outputs)
    }

    fn finish_output(&self, writer: sst::Writer, id: u64, max_seq: u64) -> Result<Table> {
        self.crash_point(Step::OutputUnfinished)?;
        writer.finish(max_seq)?;
        self.crash_point(Step::OutputRenamed)?;
        let reader = sst::Reader::open(&table_path(&self.dir, id))?;
        Ok(Table { id, reader })
    }
}

/// Which level 1 tables share part of their key range with level 0.
///
/// They are always next to each other, because level 1 is in key order.
fn overlapping_l1(levels: &Levels) -> Result<Range<usize>> {
    let mut smallest: Option<Vec<u8>> = None;
    for table in &levels.l0 {
        if let Some(first) = table.reader.first_key()? {
            if smallest.as_ref().is_none_or(|s| first < *s) {
                smallest = Some(first);
            }
        }
    }
    let largest = levels.l0.iter().filter_map(|t| t.reader.last_key()).max();
    let (Some(smallest), Some(largest)) = (smallest, largest) else {
        return Ok(0..0);
    };

    let start = first_reaching(&levels.l1, &smallest);
    let mut end = start;
    while let Some(table) = levels.l1.get(end) {
        if table
            .reader
            .first_key()?
            .is_none_or(|first| first.as_slice() > largest)
        {
            break;
        }
        end += 1;
    }
    Ok(start..end)
}

#[cfg(test)]
mod tests;
