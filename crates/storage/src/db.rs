use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::ops::Bound;
use std::path::Path;
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use crate::error::{Error, Result};
use crate::files::{self, log_path, table_path, Listing};
use crate::levels::{Levels, Table};
use crate::manifest::{Change, Manifest};
use crate::merge::{Scan, Source};
use crate::sst;
use crate::value::Value;
use crate::wal::record::{Op, Record, MAX_KEY_LEN, MAX_VALUE_LEN};
use crate::wal::{Recovery, SyncMode, Wal};

mod compaction;
mod shared;

use shared::{Shared, Step};

/// Name of the lock file inside the database directory.
const LOCK_FILE_NAME: &str = "LOCK";

/// Settings for opening a database. `Options::default()` is the safe choice.
#[derive(Debug, Clone, Copy)]
pub struct Options {
    /// When writes are forced onto the physical disk. See [`SyncMode`].
    pub sync: SyncMode,
    /// Once this many key and value bytes have been written, the memtable is
    /// flushed to a table before the next write. Overwrites count too, which
    /// keeps the log (and so replay time) bounded.
    pub memtable_limit: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            sync: SyncMode::default(),
            memtable_limit: 4 * 1024 * 1024,
        }
    }
}

/// The database handle.
///
/// Keys and values are raw bytes (`Vec<u8>`), not strings. Real storage
/// engines work on bytes so that callers can store anything, and so the
/// vector index and SQL layer can encode keys however they need.
///
/// Every write goes to the write-ahead log first, then to the in-memory
/// sorted map (the memtable). A full memtable is flushed to an SSTable and a
/// new log is started. When enough tables have been flushed, a background thread
/// merges them (compaction). Reads check the memtable, then tables newest first.
///
/// To use one database from several threads, put it in an `RwLock`: reads take
/// `&self` and can run side by side, writes take `&mut self` and need it alone.
/// Compaction doesn't need that lock.
#[derive(Debug)]
pub struct Db {
    /// The tables and the manifest, which the compaction thread uses too.
    shared: Arc<Shared>,
    /// The compaction thread. Only `None` while the database is being dropped.
    compactor: Option<JoinHandle<()>>,
    /// A deleted key stays here as `None` (a tombstone). Forgetting it would
    /// bring back its old value from an older table.
    memtable: BTreeMap<Vec<u8>, Value>,
    /// Key and value bytes written since the last flush.
    memtable_bytes: usize,
    wal: Wal,
    log_number: u64,
    /// Sequence number for the next write. Starts after the last one in the
    /// tables and log, so numbers keep increasing across restarts.
    next_seq: u64,
    recovery: Recovery,
    /// Held for as long as the `Db` exists. The OS releases the lock when
    /// the file is closed, including when the process crashes, so a stale
    /// lock can never block a restart.
    _lock: File,
}

impl Db {
    /// Open the database in directory `path` with default options, creating
    /// it if it doesn't exist.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with(path, Options::default())
    }

    /// Open the database with custom options.
    pub fn open_with(path: impl AsRef<Path>, options: Options) -> Result<Self> {
        let dir = path.as_ref().to_path_buf();
        fs::create_dir_all(&dir)?;

        let lock = lock_dir(&dir)?;
        let mut found = files::list(&dir)?;
        let mut manifest = Manifest::open(&dir, found.tables.keys().copied())?;

        // Check the tables before deleting anything, so if one is missing or
        // damaged, every file is still there to repair from.
        let mut tables = Vec::new();
        let mut last_seq = manifest.last_seq();
        for &id in manifest.tables() {
            let path = found.tables.get(&id).ok_or_else(|| {
                Error::Corruption(format!("the manifest lists table {id}, but it is missing"))
            })?;
            let reader = sst::Reader::open(path)?;
            last_seq = last_seq.max(reader.max_seq());
            let reader = Arc::new(reader);
            tables.push(Table { id, reader });
        }
        let levels = Levels::new(tables, manifest.level1());
        check_unlisted_tables(&found, &manifest)?;

        manifest.settle()?;
        let flushed = manifest.flushed_log();
        remove_leftovers(&found, manifest.tables(), flushed)?;
        found.logs.retain(|&number, _| Some(number) > flushed);

        // Replay what's left, oldest first. The newest stays open for writes.
        let log_number = found
            .logs
            .keys()
            .next_back()
            .copied()
            .unwrap_or_else(|| flushed.map_or(1, |n| n + 1));
        let mut memtable = BTreeMap::new();
        let mut memtable_bytes = 0;
        let mut recovery = Recovery::default();
        let mut replay = |number: u64| -> Result<Wal> {
            let (wal, seq, found) = Wal::open(&log_path(&dir, number), options.sync, |record| {
                memtable_bytes += apply(&mut memtable, record.op);
            })?;
            last_seq = last_seq.max(seq);
            recovery.records += found.records;
            recovery.truncated_bytes += found.truncated_bytes;
            Ok(wal)
        };
        for &number in found.logs.keys().filter(|&&n| n != log_number) {
            replay(number)?;
        }
        let wal = replay(log_number)?;

        let shared = Arc::new(Shared::new(dir, options, manifest, levels));
        let for_thread = Arc::clone(&shared);
        let compactor = thread::Builder::new()
            .name("minidb-compaction".to_string())
            .spawn(move || compaction::run(&for_thread))?;

        Ok(Self {
            shared,
            compactor: Some(compactor),
            memtable,
            memtable_bytes,
            wal,
            log_number,
            next_seq: last_seq + 1,
            recovery,
            _lock: lock,
        })
    }

    /// The directory this database lives in.
    pub fn path(&self) -> &Path {
        &self.shared.dir
    }

    /// What replaying the log found when this database was opened.
    pub fn recovery(&self) -> Recovery {
        self.recovery
    }

    /// Insert or overwrite `key` with `value`.
    ///
    /// When this returns `Ok`, the write is in the log and will survive a
    /// crash. Fails with `Error::TooLarge` if the key is over 64 KB or the
    /// value is over 16 MB, without changing anything.
    pub fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        check_len("key", key, MAX_KEY_LEN)?;
        check_len("value", value, MAX_VALUE_LEN)?;
        self.write(Op::Put {
            key: key.to_vec(),
            value: value.to_vec(),
        })
    }

    /// Return the value for `key`, or `None` if it doesn't exist.
    ///
    /// The newest source that knows the key decides: the memtable, then each
    /// table from newest to oldest.
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        if let Some(value) = self.memtable.get(key) {
            return Ok(value.clone());
        }
        Ok(self.shared.levels().get(key)?.flatten())
    }

    /// Remove `key`. Deleting a key that doesn't exist is not an error.
    ///
    /// The delete is logged even if the key is missing. It's cheap, keeps the
    /// rule simple ("every write is logged"), and Task 3's tombstones will
    /// need it anyway.
    pub fn delete(&mut self, key: &[u8]) -> Result<()> {
        check_len("key", key, MAX_KEY_LEN)?;
        self.write(Op::Delete { key: key.to_vec() })
    }

    /// Iterate over the key-value pairs with `start <= key < end`, in key
    /// order.
    ///
    /// The range is half-open (end excluded) so that adjacent scans like
    /// `[a, m)` and `[m, z)` never overlap or skip a key.
    ///
    /// If `start >= end`, the iterator is empty.
    pub fn scan(&self, start: &[u8], end: &[u8]) -> Result<Scan<'_>> {
        // `BTreeMap::range` panics when start > end.
        if start >= end {
            return Scan::new(Vec::new());
        }
        self.merged(start, Some(end))
    }

    /// Number of live keys. This merges the memtable and every table, so it
    /// costs a full scan.
    pub fn len(&self) -> Result<usize> {
        let mut count = 0;
        for entry in self.merged(&[], None)? {
            entry?;
            count += 1;
        }
        Ok(count)
    }

    /// True if the database holds no keys.
    pub fn is_empty(&self) -> Result<bool> {
        Ok(self.merged(&[], None)?.next().transpose()?.is_none())
    }

    fn merged(&self, start: &[u8], end: Option<&[u8]>) -> Result<Scan<'_>> {
        let bounds = (
            Bound::Included(start),
            end.map_or(Bound::Unbounded, Bound::Excluded),
        );
        // Newest first: that order is how the merge breaks ties.
        let mut sources: Vec<Source<'_>> = vec![Box::new(
            self.memtable
                .range::<[u8], _>(bounds)
                .map(|(k, v)| Ok((k.clone(), v.clone()))),
        )];
        sources.extend(self.shared.levels().sources(start, end));
        Scan::new(sources)
    }

    /// Wait until no compaction is running or due.
    ///
    /// Never needed for correct results. It's for measuring disk usage or read
    /// speed at a settled point, and for finding out whether the last compaction
    /// worked: with no write after it, there is nothing else to return its error.
    pub fn wait_for_compaction(&self) -> Result<()> {
        self.shared.wait_until_idle()
    }

    /// The write path: log first, then memory.
    ///
    /// If the log append fails, the memtable is untouched and the sequence
    /// number isn't used up, so memory never holds a write the log lacks.
    ///
    /// A due flush happens before the new write is logged, and so does the check
    /// for a failed compaction. That way, if either gives an error, it
    /// truthfully means "this write didn't happen".
    fn write(&mut self, op: Op) -> Result<()> {
        self.shared.check()?;
        if self.wal.is_poisoned() {
            return Err(Error::Poisoned);
        }
        if self.memtable_bytes >= self.shared.options.memtable_limit && !self.memtable.is_empty() {
            self.flush()?;
        }

        let record = Record {
            seq: self.next_seq,
            op,
        };
        self.wal.append(&record)?;
        self.next_seq += 1;
        self.memtable_bytes += apply(&mut self.memtable, record.op);
        Ok(())
    }

    /// Flush the memtable, first waiting for room in level 0 if compaction has
    /// fallen behind. If it fails, no more writes are accepted.
    fn flush(&mut self) -> Result<()> {
        self.shared.wait_for_room()?;
        let result = self.write_memtable();
        if result.is_err() {
            self.shared.fail(None); // the caller gets the reason
        }
        result
    }

    /// Turn the memtable into a table and start a new log.
    ///
    /// Each step leaves the directory in a state that `open_with` can recover
    /// from, so a crash between any two of them loses nothing. Step 4 is the
    /// moment the flush "happens": before it, a reopen ignores the table and
    /// replays the old log; after it, a reopen uses the table.
    ///
    /// The manifest stays locked throughout. That makes a compaction wait before
    /// its last step, but nobody is waiting for the compaction.
    fn write_memtable(&mut self) -> Result<()> {
        let shared = Arc::clone(&self.shared);
        let mut manifest = shared.manifest();

        // 1. Write the table under a temporary name.
        let id = manifest.next_table_id();
        let path = table_path(&shared.dir, id);
        let mut writer = sst::Writer::create(&path)?;
        for (key, value) in &self.memtable {
            writer.add(key, value.as_deref())?;
        }
        shared.crash_point(Step::TableWritten)?;

        // 2. fsync it and give it its real name.
        writer.finish(self.next_seq - 1)?;
        shared.crash_point(Step::TableRenamed)?;
        let reader = Arc::new(sst::Reader::open(&path)?);

        // 3. Start the next log. Doing this before step 4 means the log after
        //    the last flushed one always exists (`check_unlisted_tables`
        //    relies on that).
        let next = self.log_number + 1;
        let (wal, _, _) = Wal::open(&log_path(&shared.dir, next), shared.options.sync, |_| {})?;
        shared.crash_point(Step::NewLogCreated)?;

        // 4. Record the table and the log it replaces, in one edit.
        manifest.append(&[Change::AddTable(id), Change::FlushedLog(self.log_number)])?;
        shared.crash_point(Step::ManifestUpdated)?;

        // 5. Delete the logs the table has replaced.
        for (number, path) in files::list(&shared.dir)?.logs {
            if number <= self.log_number {
                fs::remove_file(path)?;
            }
        }

        self.wal = wal;
        self.log_number = next;
        shared.change_levels(|levels| levels.l0.push(Table { id, reader }));
        self.memtable.clear();
        self.memtable_bytes = 0;
        Ok(())
    }
}

impl Drop for Db {
    /// Stop the compaction thread and wait for it. This has to happen before the
    /// `LOCK` file is released, or the thread could still be changing files after
    /// someone else has opened the database.
    ///
    /// A merge that is still running is abandoned; the next open starts it again.
    fn drop(&mut self) {
        self.shared.close();
        if let Some(thread) = self.compactor.take() {
            // An error means it panicked, and there is nothing left to clean up.
            let _ = thread.join();
        }
    }
}

/// Make sure that tables the manifest doesn't list are safe to delete.
///
/// Normally they are leftovers: a crash came before the edit that would have
/// listed them, so the data is still in the log. But if the manifest's last
/// edit was damaged *after* a flush finished, the file looks the same as a torn
/// write, and the table it listed is the only copy of its data. The logs tell
/// the two apart: the first log that still needs replaying must be the one
/// right after the last flushed log. If that one is gone, its flush finished.
fn check_unlisted_tables(found: &Listing, manifest: &Manifest) -> Result<()> {
    let Some(id) = found
        .tables
        .keys()
        .find(|id| !manifest.tables().contains(id))
    else {
        return Ok(());
    };
    let flushed = manifest.flushed_log();
    let expected = flushed.map_or(1, |n| n + 1);
    let oldest = found.logs.keys().find(|&&n| Some(n) > flushed);
    // `<=` because a database from before numbered logs starts at log 0.
    if oldest.is_some_and(|&n| n <= expected) {
        return Ok(());
    }
    Err(Error::Corruption(format!(
        "table {id} is not in the manifest, and log {expected} is missing, \
         so the manifest may have lost an edit"
    )))
}

/// Delete files a crash left behind: half-written tables, tables the manifest
/// doesn't list, and logs that tables already cover.
fn remove_leftovers(found: &Listing, live: &BTreeSet<u64>, flushed: Option<u64>) -> Result<()> {
    let unlisted = found.tables.iter().filter(|(id, _)| !live.contains(id));
    let covered = found.logs.iter().filter(|(&n, _)| Some(n) <= flushed);
    let paths = unlisted.chain(covered).map(|(_, path)| path);
    for path in paths.chain(&found.unfinished) {
        fs::remove_file(path)?;
    }
    Ok(())
}

/// Apply one logged operation to the memtable and return the key and value
/// bytes it added. Shared by the write path and replay, so a write and its
/// replay can never behave differently.
fn apply(memtable: &mut BTreeMap<Vec<u8>, Value>, op: Op) -> usize {
    let (key, value) = match op {
        Op::Put { key, value } => (key, Some(value)),
        Op::Delete { key } => (key, None),
    };
    let bytes = key.len() + value.as_ref().map_or(0, Vec::len);
    memtable.insert(key, value);
    bytes
}

fn check_len(what: &'static str, bytes: &[u8], max: usize) -> Result<()> {
    if bytes.len() > max {
        return Err(Error::TooLarge {
            what,
            len: bytes.len(),
            max,
        });
    }
    Ok(())
}

/// Take an exclusive lock on the directory's LOCK file, so two `Db`s can't
/// append to the same log at once.
fn lock_dir(dir: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(LOCK_FILE_NAME))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(Error::Locked(dir.to_path_buf())),
        Err(TryLockError::Error(e)) => Err(Error::Io(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn small(limit: usize) -> Options {
        Options {
            memtable_limit: limit,
            ..Options::default()
        }
    }

    pub(super) fn pairs(db: &Db) -> Result<BTreeMap<Vec<u8>, Vec<u8>>> {
        db.scan(b"", &[0xff])?.collect()
    }

    /// The directory holds the manifest's tables, the current log, and no
    /// leftovers.
    pub(super) fn assert_only_live_files(db: &Db) -> Result<()> {
        db.wait_for_compaction()?;
        let found = files::list(db.path())?;
        let levels = db.shared.levels();
        let manifest = db.shared.manifest();
        assert!(found.unfinished.is_empty());
        assert!(found.tables.keys().eq(manifest.tables()));
        let open = levels.l0.iter().chain(&levels.l1).map(|t| t.id);
        assert_eq!(&open.collect::<BTreeSet<_>>(), manifest.tables());
        assert!(found.logs.keys().all(|&n| Some(n) > manifest.flushed_log()));
        assert!(found.logs.contains_key(&db.log_number));
        Ok(())
    }

    #[test]
    fn delete_leaves_a_tombstone_that_survives_replay() -> Result<()> {
        let dir = tempfile::tempdir()?;
        {
            let mut db = Db::open(dir.path())?;
            db.put(b"k", b"v")?;
            db.delete(b"k")?;
            db.delete(b"never-existed")?;
            assert_eq!(db.memtable.get(&b"k"[..]), Some(&None));
        }
        let mut db = Db::open(dir.path())?;
        assert_eq!(db.memtable.get(&b"k"[..]), Some(&None));
        assert_eq!(db.memtable.get(&b"never-existed"[..]), Some(&None));
        assert_eq!(db.get(b"k")?, None);
        assert!(db.is_empty()?);

        db.put(b"k", b"again")?;
        assert_eq!(db.get(b"k")?, Some(b"again".to_vec()));
        assert_eq!(db.len()?, 1);
        Ok(())
    }

    #[test]
    fn deletes_and_overwrites_survive_flush() -> Result<()> {
        let dir = tempfile::tempdir()?;
        // A limit of 8 flushes after every two writes. Two tables is too few to
        // trigger a compaction, so the old versions are still on disk.
        let mut db = Db::open_with(dir.path(), small(8))?;
        db.put(b"gone", b"old")?;
        db.put(b"kept", b"old")?;
        db.delete(b"gone")?;
        db.put(b"kept", b"new")?;
        db.put(b"last", b"x")?;
        assert_eq!(db.shared.levels().l0.len(), 2);
        drop(db);

        let db = Db::open(dir.path())?;
        assert_eq!(db.get(b"gone")?, None);
        assert_eq!(db.get(b"kept")?, Some(b"new".to_vec()));
        assert_eq!(db.len()?, 2);
        Ok(())
    }

    #[test]
    fn default_options_flush_at_about_4mb() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let options = Options {
            sync: SyncMode::OsDecides,
            ..Options::default()
        };
        let mut db = Db::open_with(dir.path(), options)?;
        let value = vec![0u8; 100 * 1024];
        for i in 0..40 {
            db.put(format!("k{i:02}").as_bytes(), &value)?;
        }
        assert!(db.shared.levels().l0.is_empty(), "flushed below 4 MB");
        for i in 40..50 {
            db.put(format!("k{i:02}").as_bytes(), &value)?;
        }
        assert_eq!(db.shared.levels().l0.len(), 1);
        assert_eq!(db.len()?, 50);
        let found = files::list(dir.path())?;
        assert_eq!(found.tables.keys().collect::<Vec<_>>(), [&1]);
        assert_eq!(found.logs.keys().collect::<Vec<_>>(), [&2]);
        Ok(())
    }

    #[test]
    fn a_crash_at_any_flush_step_loses_nothing() -> Result<()> {
        for step in [
            Step::TableWritten,
            Step::TableRenamed,
            Step::NewLogCreated,
            Step::ManifestUpdated,
        ] {
            let dir = tempfile::tempdir()?;
            let mut db = Db::open_with(dir.path(), small(64))?;
            let mut model = BTreeMap::new();

            // Get one good flush in first, so there is an older table.
            for i in 0..10 {
                let key = format!("key{i}").into_bytes();
                db.put(&key, b"0123456789")?;
                model.insert(key, b"0123456789".to_vec());
            }
            assert!(!db.shared.levels().l0.is_empty());
            db.delete(b"key0")?;
            model.remove(&b"key0"[..]);

            db.shared.crash_at(step);
            let mut i = 10;
            loop {
                let key = format!("key{i}").into_bytes();
                if db.put(&key, b"0123456789").is_err() {
                    break;
                }
                model.insert(key, b"0123456789".to_vec());
                i += 1;
            }
            assert!(matches!(db.put(b"x", b"y"), Err(Error::Poisoned)));
            assert_eq!(pairs(&db)?, model, "{step:?}: before reopening");
            drop(db);

            let mut db = Db::open_with(dir.path(), small(64))?;
            assert_eq!(pairs(&db)?, model, "{step:?}: after reopening");
            assert_only_live_files(&db)?;

            // The recovered database keeps working through more flushes.
            for i in 100..120 {
                let key = format!("key{i}").into_bytes();
                db.put(&key, b"after")?;
                model.insert(key, b"after".to_vec());
            }
            drop(db);
            assert_eq!(pairs(&Db::open(dir.path())?)?, model, "{step:?}: later");
        }
        Ok(())
    }

    #[test]
    fn sequence_numbers_continue_after_the_log_is_deleted() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = Db::open_with(dir.path(), small(1))?;
        db.put(b"a", b"1")?;
        db.put(b"b", b"2")?;
        drop(db);
        // Remove the current log, leaving only the flushed table.
        fs::remove_file(log_path(dir.path(), 2))?;
        let db = Db::open(dir.path())?;
        assert_eq!(db.next_seq, 2);
        Ok(())
    }

    #[test]
    fn a_log_from_before_numbering_is_replayed_and_flushed() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut db = Db::open(dir.path())?;
        db.put(b"old", b"data")?;
        drop(db);
        fs::rename(log_path(dir.path(), 1), log_path(dir.path(), 0))?;

        let mut db = Db::open_with(dir.path(), small(1))?;
        assert_eq!(db.get(b"old")?, Some(b"data".to_vec()));
        db.put(b"new", b"data")?;
        assert!(!log_path(dir.path(), 0).exists());
        assert_eq!(db.len()?, 2);
        Ok(())
    }

    /// The manifest write itself can be cut short. Stop a flush right after
    /// that write, then cut the file at every byte of the new edit.
    #[test]
    fn a_torn_manifest_edit_loses_nothing() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let manifest = dir.path().join("MANIFEST");
        let mut db = Db::open_with(dir.path(), small(1))?;
        db.put(b"a", b"1")?;
        db.put(b"b", b"2")?; // flushes a
        let before = fs::read(&manifest)?.len();
        db.shared.crash_at(Step::ManifestUpdated);
        assert!(db.put(b"c", b"3").is_err()); // flushes b, then "crashes"
        let model = pairs(&db)?;
        assert_eq!(model.len(), 2);
        drop(db);
        let after = fs::read(&manifest)?.len();
        assert!(after > before);

        for cut in before..=after {
            let copy = tempfile::tempdir()?;
            for entry in fs::read_dir(dir.path())? {
                let entry = entry?;
                fs::copy(entry.path(), copy.path().join(entry.file_name()))?;
            }
            let file = OpenOptions::new()
                .write(true)
                .open(copy.path().join("MANIFEST"))?;
            file.set_len(cut as u64)?;

            let mut db = Db::open_with(copy.path(), small(1))?;
            assert_eq!(pairs(&db)?, model, "cut at {cut}");
            assert_only_live_files(&db)?;
            db.put(b"later", b"x")?;
            drop(db);
            assert_eq!(Db::open(copy.path())?.len()?, 3, "cut at {cut}");
        }
        Ok(())
    }
}
