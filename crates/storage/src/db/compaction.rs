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
//!
//! **What if a flush finishes while the merge is running?** Compaction has its
//! own thread, so this is normal. The merge works on the tables level 0 had when
//! it started. Tables flushed since then are newer than all of those, so they
//! stay in level 0, above the result, and both arguments above still hold. Level
//! 1 can't change in the meantime, because only this thread changes it.

use std::fs;
use std::ops::Range;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::Arc;

use super::shared::{Shared, Step};
use crate::error::{Error, Result};
use crate::files::{self, merge_path, table_path};
use crate::levels::{chain, first_reaching, Levels, Table};
use crate::manifest::Change;
use crate::merge::{Merge, Source};
use crate::sst;
use crate::wal::sync_dir;

/// How many level 0 tables trigger a compaction. Lower means fewer tables per
/// read, higher means data is rewritten less often.
pub(super) const L0_LIMIT: usize = 4;

/// How many level 0 tables make a flush wait for compaction to catch up. The
/// gap above `L0_LIMIT` is how far writes can run ahead before they slow down:
/// one compaction's worth of tables being merged, and as many again waiting.
pub(super) const L0_STOP: usize = 2 * L0_LIMIT;

/// A finished table that doesn't have its number yet.
struct Output {
    /// Its temporary name.
    path: PathBuf,
    reader: Arc<sst::Reader>,
}

/// The compaction thread. Runs until the database is closed or something fails.
///
/// A panic would otherwise end the thread silently, and a writer waiting for
/// room in level 0 would wait forever. So it's turned into an ordinary failure.
pub(super) fn run(shared: &Shared) {
    while let Some(levels) = shared.next_compaction() {
        let result = catch_unwind(AssertUnwindSafe(|| shared.compact(&levels)));
        let error = match result {
            Ok(Ok(())) => continue,
            Ok(Err(e)) => e,
            Err(_) => Error::Io(std::io::Error::other("the compaction thread panicked")),
        };
        shared.fail(Some(error));
    }
}

impl Shared {
    /// Merge level 0 into level 1. `levels` is a snapshot, so reads and flushes
    /// carry on during the slow part, which is step 2.
    ///
    /// As with a flush, a crash between any two steps loses nothing. Step 4 is
    /// the moment the compaction "happens": before it, a reopen uses the old
    /// tables and deletes the new ones; after it, the other way around.
    fn compact(&self, levels: &Levels) -> Result<()> {
        // 1. Choose the tables.
        let overlap = overlapping_l1(levels)?;
        let l1_inputs = &levels.l1[overlap.clone()];
        let mut inputs = Vec::new();
        let mut max_seq = 0;
        for table in levels.l0.iter().chain(l1_inputs) {
            inputs.push(table.id);
            max_seq = max_seq.max(table.reader.max_seq());
        }

        // 2. Write the merged tables. Nothing refers to them yet.
        let mut sources: Vec<Source<'_>> = Vec::new();
        for table in levels.l0.iter().rev() {
            sources.push(Box::new(table.reader.range(&[], None)));
        }
        sources.push(chain(l1_inputs, &[], None)); // oldest, so last
        let Some(outputs) = self.write_merged(Merge::new(sources)?, max_seq)? else {
            return self.abandon();
        };
        self.crash_point(Step::OutputsWritten)?;

        // 3. Give them numbers and real names. From here on no flush can run,
        //    so the numbers can't be taken by someone else.
        let mut manifest = self.manifest();
        let mut tables = Vec::new();
        for (id, output) in (manifest.next_table_id()..).zip(outputs) {
            fs::rename(&output.path, table_path(&self.dir, id))?;
            self.crash_point(Step::OutputRenamed)?;
            let reader = output.reader;
            tables.push(Table { id, reader });
        }
        sync_dir(&self.dir)?;
        self.crash_point(Step::OutputsRenamed)?;

        // 4. Swap old for new in one edit, so no reopen can see a mix.
        let mut edit = Vec::new();
        for table in &tables {
            edit.extend([Change::AddTable(table.id), Change::ToLevel1(table.id)]);
        }
        edit.extend(inputs.iter().copied().map(Change::RemoveTable));
        edit.push(Change::LastSeq(max_seq));
        manifest.append(&edit)?;
        self.crash_point(Step::SwapRecorded)?;

        // 5. Use the new tables. They go exactly where the old ones were, which
        //    keeps level 1 in key order. Only the merged part of level 0 goes:
        //    what was flushed in the meantime comes after it.
        let merged = levels.l0.len();
        self.change_levels(|current| {
            current.l0.drain(..merged);
            current.l1.splice(overlap, tables);
        });
        drop(manifest);

        // 6. Delete the old files. A read that started before step 5 may still
        //    be using them. That's fine: deleting a file only removes its name,
        //    and the contents stay until the last open handle is closed.
        for id in inputs {
            fs::remove_file(table_path(&self.dir, id))?;
            self.crash_point(Step::InputDeleted)?;
        }
        Ok(())
    }

    /// Write the live entries of `merge` to new tables and open them. Returns
    /// `None` if the database is being closed, to not hold that up.
    ///
    /// A table is closed once it holds as much as a full memtable. One huge
    /// table would be simpler, but then any overlap at all would mean
    /// rewriting all of level 1.
    ///
    /// The tables keep temporary names for now. Numbering them here would mean
    /// reserving numbers while flushes take numbers too, and the manifest
    /// expects them in increasing order.
    fn write_merged(&self, mut merge: Merge<'_>, max_seq: u64) -> Result<Option<Vec<Output>>> {
        let mut outputs = Vec::new();
        let mut current: Option<(sst::Writer, usize)> = None;

        while let Some((key, value)) = merge.try_next()? {
            let Some(value) = value else {
                continue; // a tombstone with nothing left to hide
            };
            let (mut writer, mut bytes) = match current.take() {
                Some(open) => open,
                None if self.is_closing() => return Ok(None),
                None => {
                    let path = merge_path(&self.dir, outputs.len());
                    (sst::Writer::create(&path)?, 0)
                }
            };
            writer.add(&key, Some(&value))?;
            bytes += key.len() + value.len();
            if bytes >= self.options.memtable_limit {
                outputs.push(self.finish_output(writer, max_seq)?);
            } else {
                current = Some((writer, bytes));
            }
        }
        if let Some((writer, _)) = current {
            outputs.push(self.finish_output(writer, max_seq)?);
        }
        Ok(Some(outputs))
    }

    fn finish_output(&self, writer: sst::Writer, max_seq: u64) -> Result<Output> {
        self.crash_point(Step::OutputUnfinished)?;
        let path = writer.seal(max_seq)?;
        let reader = Arc::new(sst::Reader::open(&path)?);
        Ok(Output { path, reader })
    }

    /// Clean up after a merge that was stopped by closing the database. Nothing
    /// is lost: the old tables are untouched, and the next open starts over.
    ///
    /// No flush can be running while the database closes, so nobody needs any of
    /// the unfinished files.
    fn abandon(&self) -> Result<()> {
        for path in files::list(&self.dir)?.unfinished {
            fs::remove_file(path)?;
        }
        Ok(())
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
