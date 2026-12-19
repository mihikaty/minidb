//! The manifest: the list of which tables make up the database.
//!
//! Without it, "which tables are live?" could only be answered by listing the
//! directory, and a directory can't change two names at once. Compaction
//! replaces several tables with new ones, and a crash halfway must leave
//! either the old set or the new set, never a mix. The manifest gives us that:
//! one change to the set is one checksummed record, so it's there or it isn't.
//!
//! ```text
//! file:    magic (8 bytes) | version u32 | edit edit ...
//! edit:    crc32c u32 | length u32 | change change ...
//! change:  tag u8 | number u64
//! ```
//!
//! - All integers are little-endian. `length` counts the bytes of changes, and
//!   `crc32c` covers the length and the changes, as in the WAL.
//! - Tags: 1 adds a table to level 0, 2 removes a table, 3 says every log up to
//!   and including `number` has been flushed into tables, 4 moves a table to
//!   level 1, 5 says sequence numbers up to `number` have been used.
//! - Tags 4 and 5 arrived with compaction. Files written before that stay
//!   valid: all their tables are in level 0, which is where they belong.
//! - The file is only ever appended to. Replaying it from the start gives the
//!   current set.
//!
//! The rule that makes crashes safe: files are created *before* the edit that
//! mentions them, and deleted *after* the edit that makes them unnecessary.
//! So a crash can only leave extra files behind, never missing ones.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::wal::sync_dir;

const FILE_NAME: &str = "MANIFEST";
const TMP_NAME: &str = "MANIFEST.tmp";

const MAGIC: &[u8; 8] = b"minimft\0";
const VERSION: u32 = 1;
const FILE_HEADER_LEN: usize = 8 + 4;

const EDIT_HEADER_LEN: usize = 4 + 4; // crc32c + length
const CHANGE_LEN: usize = 1 + 8; // tag + number

const TAG_ADD_TABLE: u8 = 1;
const TAG_REMOVE_TABLE: u8 = 2;
const TAG_FLUSHED_LOG: u8 = 3;
const TAG_TO_LEVEL_1: u8 = 4;
const TAG_LAST_SEQ: u8 = 5;

/// One change to the database's files. An edit is a list of these that takes
/// effect all together or not at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Change {
    /// A new table, in level 0.
    AddTable(u64),
    RemoveTable(u64),
    /// Every log with this number or lower is covered by tables.
    FlushedLog(u64),
    /// Move a live table to level 1. Compaction writes this right after the
    /// `AddTable`, in the same edit.
    ToLevel1(u64),
    /// Sequence numbers up to this one have been used. Tables store this too,
    /// but a compaction where every key was deleted leaves no table behind.
    LastSeq(u64),
}

/// What the edits add up to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct State {
    /// Every live table, in both levels.
    tables: BTreeSet<u64>,
    /// The ones that are in level 1.
    level1: BTreeSet<u64>,
    last_seq: u64,
    /// `None` until the first flush.
    flushed_log: Option<u64>,
    /// The highest table ID ever added, including tables since removed.
    /// `None` until the first table, so that table 0 is a valid first ID.
    last_table_id: Option<u64>,
}

impl State {
    /// Apply one edit. An edit that contradicts the ones before it means a bug
    /// or damage, so it's an error rather than something to guess about.
    fn apply(&mut self, edit: &[Change]) -> Result<()> {
        for &change in edit {
            match change {
                Change::AddTable(id) => {
                    if let Some(last) = self.last_table_id.filter(|&last| id <= last) {
                        return Err(corrupt(format!("table {id} added after table {last}")));
                    }
                    self.tables.insert(id);
                    self.last_table_id = Some(id);
                }
                Change::RemoveTable(id) => {
                    if !self.tables.remove(&id) {
                        return Err(corrupt(format!("removed table {id}, which isn't live")));
                    }
                    self.level1.remove(&id);
                }
                Change::FlushedLog(number) => {
                    if self.flushed_log.is_some_and(|old| number <= old) {
                        return Err(corrupt(format!("log {number} flushed twice")));
                    }
                    self.flushed_log = Some(number);
                }
                Change::ToLevel1(id) => {
                    if !self.tables.contains(&id) || !self.level1.insert(id) {
                        return Err(corrupt(format!("table {id} can't move to level 1")));
                    }
                }
                Change::LastSeq(seq) => {
                    if seq < self.last_seq {
                        return Err(corrupt(format!("sequence number went back to {seq}")));
                    }
                    self.last_seq = seq;
                }
            }
        }
        Ok(())
    }
}

/// The open manifest file and the state it describes.
#[derive(Debug)]
pub(crate) struct Manifest {
    dir: PathBuf,
    file: File,
    state: State,
    /// Length of the complete edits. Anything after it is a torn write.
    valid_len: u64,
    /// Set once an append fails. See [`Manifest::append`].
    broken: bool,
}

impl Manifest {
    /// Read the manifest in `dir`, creating it if there isn't one.
    ///
    /// `existing_tables` is only used when creating. A database written before
    /// the manifest existed has tables but no list of them; back then every
    /// `.sst` file was live and table N covered log N.
    ///
    /// Opening never modifies an existing manifest. Call [`Manifest::settle`]
    /// before relying on it to delete anything.
    pub(crate) fn open(dir: &Path, existing_tables: impl Iterator<Item = u64>) -> Result<Self> {
        let path = dir.join(FILE_NAME);
        if !path.exists() {
            let ids: Vec<u64> = existing_tables.collect();
            check_never_compacted(&ids)?;
            create(dir, ids.into_iter())?;
        }

        let mut file = OpenOptions::new().read(true).append(true).open(&path)?;
        let mut data = Vec::new();
        file.read_to_end(&mut data)?;
        let (state, valid_len) = replay(&data)?;

        Ok(Self {
            dir: dir.to_path_buf(),
            file,
            state,
            valid_len: valid_len as u64,
            broken: false,
        })
    }

    /// Cut off a torn last edit and force everything else to disk.
    ///
    /// The fsync matters even when nothing is torn. If the last process died
    /// between writing an edit and syncing it, we can read that edit, but only
    /// from the OS's cache. Deleting a log because of it, and then losing
    /// power, would lose both copies of the data.
    pub(crate) fn settle(&mut self) -> Result<()> {
        if self.file.metadata()?.len() > self.valid_len {
            self.file.set_len(self.valid_len)?;
        }
        self.file.sync_all()?;
        sync_dir(&self.dir)
    }

    /// Append one edit. When this returns `Ok` the edit is on disk, whatever
    /// the database's `SyncMode`: the caller is about to delete files because
    /// of it, so "probably saved" isn't good enough.
    ///
    /// After a failed write the edit may be in the file, partly or completely.
    /// Another edit after it could turn a torn write into corruption, so every
    /// later append is refused until the database is reopened. That's checked
    /// here because a flush and a compaction don't see each other's errors in
    /// time.
    pub(crate) fn append(&mut self, edit: &[Change]) -> Result<()> {
        if self.broken {
            return Err(Error::Poisoned);
        }
        // Work out the new state first, so an invalid edit is never written.
        let mut state = self.state.clone();
        state.apply(edit)?;

        let bytes = encode(edit);
        self.broken = true; // until we know better
        self.file.write_all(&bytes)?;
        self.file.sync_data()?;
        self.broken = false;

        self.valid_len += bytes.len() as u64;
        self.state = state;
        Ok(())
    }

    /// IDs of the live tables, oldest first.
    pub(crate) fn tables(&self) -> &BTreeSet<u64> {
        &self.state.tables
    }

    /// The live tables that are in level 1. The rest are in level 0.
    pub(crate) fn level1(&self) -> &BTreeSet<u64> {
        &self.state.level1
    }

    /// The newest sequence number recorded by a compaction. Tables and logs may
    /// hold newer ones.
    pub(crate) fn last_seq(&self) -> u64 {
        self.state.last_seq
    }

    /// Logs with this number or lower are redundant.
    pub(crate) fn flushed_log(&self) -> Option<u64> {
        self.state.flushed_log
    }

    /// The ID for the next table. Higher than every ID ever recorded, so an ID
    /// in the manifest always means one particular table.
    pub(crate) fn next_table_id(&self) -> u64 {
        self.state.last_table_id.map_or(1, |last| last + 1)
    }
}

/// Tell a database from before the manifest from one whose manifest was lost.
///
/// Only the first kind can be adopted. Once a compaction has run, "table N
/// covers log N" is no longer true, so adopting its tables could delete a log
/// that is still needed.
///
/// Flushing alone numbers tables 1, 2, 3... without gaps (from 0 if the first
/// one came from `wal.log`). The first compaction removes the lowest-numbered
/// table, and IDs are never reused, so from then on the numbering can't start
/// at 0 or 1 again.
fn check_never_compacted(ids: &[u64]) -> Result<()> {
    let starts_low = ids.first().is_none_or(|&first| first <= 1);
    let no_gaps = ids.windows(2).all(|pair| pair[1] == pair[0] + 1);
    if starts_low && no_gaps {
        return Ok(());
    }
    Err(corrupt(
        "the file is missing, and the tables can't be trusted without it",
    ))
}

/// Write a new manifest listing `tables`.
///
/// It's written under a temporary name and renamed, like a table, so a file
/// called `MANIFEST` always has a complete header and first edit.
fn create(dir: &Path, tables: impl Iterator<Item = u64>) -> Result<()> {
    let mut ids: Vec<u64> = tables.collect();
    ids.sort_unstable();

    // Check the list before writing anything, so a bad one can't leave a
    // manifest behind that fails every later open.
    let mut check = Vec::new();
    if let Some(&newest) = ids.last() {
        check.extend(ids.iter().copied().map(Change::AddTable));
        check.push(Change::FlushedLog(newest));
    }
    State::default().apply(&check)?;

    let mut bytes = MAGIC.to_vec();
    bytes.extend_from_slice(&VERSION.to_le_bytes());
    if let Some(&newest) = ids.last() {
        let mut edit: Vec<Change> = ids.into_iter().map(Change::AddTable).collect();
        edit.push(Change::FlushedLog(newest));
        bytes.extend_from_slice(&encode(&edit));
    }

    let tmp = dir.join(TMP_NAME);
    let mut file = File::create(&tmp)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    fs::rename(&tmp, dir.join(FILE_NAME))?;
    sync_dir(dir)
}

/// Rebuild the state from the file's bytes. Also returns how many bytes hold
/// complete edits.
///
/// A bad edit with nothing valid after it is a torn write: the crash came
/// before `append` returned, so nothing was deleted because of it and it's
/// safe to ignore. A bad edit with a valid one after it can't be torn, so it's
/// corruption.
fn replay(data: &[u8]) -> Result<(State, usize)> {
    let header = data
        .get(..FILE_HEADER_LEN)
        .ok_or_else(|| corrupt("file is shorter than its header"))?;
    if !header.starts_with(MAGIC) {
        return Err(corrupt("bad magic number"));
    }
    if header[MAGIC.len()..] != VERSION.to_le_bytes() {
        return Err(corrupt("unknown version"));
    }

    let mut state = State::default();
    let mut offset = FILE_HEADER_LEN;
    while offset < data.len() {
        let rest = &data[offset..];
        let Some((changes, used)) = checked_edit(rest) else {
            if let Some(at) = (1..rest.len()).find(|&at| checked_edit(&rest[at..]).is_some()) {
                return Err(corrupt(format!(
                    "edit at byte {offset} is damaged, but a valid one follows at byte {}",
                    offset + at
                )));
            }
            break;
        };
        state.apply(&decode(changes)?)?;
        offset += used;
    }
    Ok((state, offset))
}

fn encode(edit: &[Change]) -> Vec<u8> {
    let mut covered = ((edit.len() * CHANGE_LEN) as u32).to_le_bytes().to_vec();
    for &change in edit {
        let (tag, number) = match change {
            Change::AddTable(id) => (TAG_ADD_TABLE, id),
            Change::RemoveTable(id) => (TAG_REMOVE_TABLE, id),
            Change::FlushedLog(number) => (TAG_FLUSHED_LOG, number),
            Change::ToLevel1(id) => (TAG_TO_LEVEL_1, id),
            Change::LastSeq(seq) => (TAG_LAST_SEQ, seq),
        };
        covered.push(tag);
        covered.extend_from_slice(&number.to_le_bytes());
    }
    let mut out = crc32c::crc32c(&covered).to_le_bytes().to_vec();
    out.extend_from_slice(&covered);
    out
}

/// If `buf` starts with a complete edit whose checksum matches, return its
/// changes (still encoded) and the edit's total length.
fn checked_edit(buf: &[u8]) -> Option<(&[u8], usize)> {
    let (crc, covered) = buf.split_first_chunk::<4>()?;
    let (len, _) = covered.split_first_chunk::<4>()?;
    let total = EDIT_HEADER_LEN.checked_add(u32::from_le_bytes(*len) as usize)?;
    let changes = buf.get(EDIT_HEADER_LEN..total)?;
    let matches = crc32c::crc32c(&buf[4..total]) == u32::from_le_bytes(*crc);
    matches.then_some((changes, total))
}

/// Decode changes whose checksum already matched. Anything odd here was
/// written that way, by a bug or a newer version, so it's never a torn write.
fn decode(mut bytes: &[u8]) -> Result<Vec<Change>> {
    let mut edit = Vec::new();
    while let Some((&[tag, ref number @ ..], rest)) = bytes.split_first_chunk::<CHANGE_LEN>() {
        let number = u64::from_le_bytes(*number);
        edit.push(match tag {
            TAG_ADD_TABLE => Change::AddTable(number),
            TAG_REMOVE_TABLE => Change::RemoveTable(number),
            TAG_FLUSHED_LOG => Change::FlushedLog(number),
            TAG_TO_LEVEL_1 => Change::ToLevel1(number),
            TAG_LAST_SEQ => Change::LastSeq(number),
            other => return Err(corrupt(format!("unknown change type {other}"))),
        });
        bytes = rest;
    }
    if !bytes.is_empty() {
        return Err(corrupt("edit has trailing bytes"));
    }
    Ok(edit)
}

fn corrupt(msg: impl std::fmt::Display) -> Error {
    Error::Corruption(format!("MANIFEST: {msg}"))
}

#[cfg(test)]
mod tests {
    use super::Change::*;
    use super::*;

    fn open(dir: &Path) -> Result<Manifest> {
        Manifest::open(dir, std::iter::empty())
    }

    /// Three edits, the last one shaped like a compaction. Returns the file's
    /// length after each, starting with the bare header.
    fn write_edits(dir: &Path) -> Result<Vec<usize>> {
        let mut manifest = open(dir)?;
        let mut ends = vec![manifest.valid_len as usize];
        for edit in [
            &[AddTable(1), FlushedLog(1)][..],
            &[AddTable(2), FlushedLog(2)],
            &[
                AddTable(3),
                ToLevel1(3),
                RemoveTable(1),
                RemoveTable(2),
                LastSeq(20),
            ],
        ] {
            manifest.append(edit)?;
            ends.push(manifest.valid_len as usize);
        }
        Ok(ends)
    }

    #[test]
    fn edits_are_replayed_on_open() -> Result<()> {
        let dir = tempfile::tempdir()?;
        write_edits(dir.path())?;
        let manifest = open(dir.path())?;
        assert_eq!(manifest.tables(), &BTreeSet::from([3]));
        assert_eq!(manifest.level1(), &BTreeSet::from([3]));
        assert_eq!(manifest.last_seq(), 20);
        assert_eq!(manifest.flushed_log(), Some(2));
        assert_eq!(manifest.next_table_id(), 4);
        Ok(())
    }

    #[test]
    fn table_zero_is_a_valid_first_table() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut manifest = open(dir.path())?;
        assert_eq!(manifest.next_table_id(), 1);
        manifest.append(&[AddTable(0), FlushedLog(0)])?;
        assert_eq!(manifest.next_table_id(), 1);
        // IDs still can't repeat or go backwards.
        assert!(manifest.append(&[AddTable(0)]).is_err());
        drop(manifest);
        assert_eq!(open(dir.path())?.tables(), &BTreeSet::from([0]));

        // Adopting a pre-manifest database whose only table is 0.
        let old = tempfile::tempdir()?;
        let adopted = Manifest::open(old.path(), [0].into_iter())?;
        assert_eq!(adopted.tables(), &BTreeSet::from([0]));
        assert_eq!(adopted.flushed_log(), Some(0));
        Ok(())
    }

    #[test]
    fn ids_are_not_reused_after_the_newest_table_is_removed() -> Result<()> {
        let dir = tempfile::tempdir()?;
        write_edits(dir.path())?;
        open(dir.path())?.append(&[RemoveTable(3)])?;
        let manifest = open(dir.path())?;
        assert!(manifest.tables().is_empty());
        assert!(manifest.level1().is_empty());
        assert_eq!(manifest.next_table_id(), 4);
        Ok(())
    }

    /// An edit is all or nothing: no cut may show table 3 added while tables 1
    /// and 2 are still there.
    #[test]
    fn a_cut_at_any_byte_keeps_exactly_the_complete_edits() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let ends = write_edits(dir.path())?;
        let path = dir.path().join(FILE_NAME);
        let full = fs::read(&path)?;
        let expected = [vec![], vec![1], vec![1, 2], vec![3]];

        for cut in ends[0]..=full.len() {
            fs::write(&path, &full[..cut])?;
            let complete = ends.iter().filter(|&&end| end <= cut).count() - 1;

            let mut manifest = open(dir.path())?;
            let tables: Vec<u64> = manifest.tables().iter().copied().collect();
            assert_eq!(tables, expected[complete], "cut at {cut}");

            // New edits land after the last complete one, not after garbage.
            manifest.settle()?;
            let id = manifest.next_table_id();
            manifest.append(&[AddTable(id)])?;
            assert!(open(dir.path())?.tables().contains(&id), "cut at {cut}");
        }
        Ok(())
    }

    #[test]
    fn damage_before_the_last_edit_is_corruption() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let ends = write_edits(dir.path())?;
        let path = dir.path().join(FILE_NAME);
        let full = fs::read(&path)?;
        for at in 0..ends[2] {
            let mut bytes = full.clone();
            bytes[at] ^= 0xff;
            fs::write(&path, &bytes)?;
            let result = open(dir.path());
            assert!(matches!(result, Err(Error::Corruption(_))), "byte {at}");
        }
        Ok(())
    }

    #[test]
    fn edits_that_contradict_the_state_are_refused_and_not_written() -> Result<()> {
        let dir = tempfile::tempdir()?;
        write_edits(dir.path())?;
        let before = fs::read(dir.path().join(FILE_NAME))?;
        let mut manifest = open(dir.path())?;
        for edit in [
            AddTable(3),
            AddTable(2),
            RemoveTable(1),
            FlushedLog(2),
            ToLevel1(1), // not live
            ToLevel1(3), // already there
            LastSeq(19),
        ] {
            let result = manifest.append(&[edit]);
            assert!(matches!(result, Err(Error::Corruption(_))), "{edit:?}");
        }
        assert_eq!(fs::read(dir.path().join(FILE_NAME))?, before);
        Ok(())
    }

    /// A flush can still be running when a compaction's append fails, or the
    /// other way round. Its edit must not land after a possibly torn one.
    #[test]
    fn nothing_is_appended_after_a_failed_append() -> Result<()> {
        let dir = tempfile::tempdir()?;
        write_edits(dir.path())?;
        let path = dir.path().join(FILE_NAME);
        let before = fs::read(&path)?;
        let mut manifest = open(dir.path())?;

        // Writing to a file opened for reading fails.
        let writable = std::mem::replace(&mut manifest.file, File::open(&path)?);
        assert!(matches!(manifest.append(&[AddTable(4)]), Err(Error::Io(_))));
        manifest.file = writable;
        assert!(matches!(
            manifest.append(&[AddTable(4)]),
            Err(Error::Poisoned)
        ));
        assert_eq!(fs::read(&path)?, before);
        assert_eq!(manifest.tables(), &BTreeSet::from([3]));
        Ok(())
    }
}
