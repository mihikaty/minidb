use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::ops::Bound;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::value::Value;
use crate::wal::record::{Op, Record, MAX_KEY_LEN, MAX_VALUE_LEN};
use crate::wal::{Recovery, SyncMode, Wal};

/// Name of the lock file inside the database directory.
const LOCK_FILE_NAME: &str = "LOCK";

/// Settings for opening a database. `Options::default()` is the safe choice.
#[derive(Debug, Clone, Copy, Default)]
pub struct Options {
    /// When writes are forced onto the physical disk. See [`SyncMode`].
    pub sync: SyncMode,
}

/// The database handle.
///
/// Keys and values are raw bytes (`Vec<u8>`), not strings. Real storage
/// engines work on bytes so that callers can store anything, and so the
/// vector index and SQL layer can encode keys however they need.
///
/// Every write goes to the write-ahead log first, then to the in-memory
/// sorted map (the memtable). Opening the database replays the log to
/// rebuild the memtable.
#[derive(Debug)]
pub struct Db {
    dir: PathBuf,
    /// A deleted key stays here as `None` (a tombstone). Once flushed
    /// tables exist on disk, forgetting the key would bring back its old
    /// value from an older table.
    memtable: BTreeMap<Vec<u8>, Value>,
    wal: Wal,
    /// Sequence number for the next write. Starts after the last one in the
    /// log, so numbers keep increasing across restarts.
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

        let mut memtable = BTreeMap::new();
        let (wal, last_seq, recovery) = Wal::open(&dir, options.sync, |record| {
            apply(&mut memtable, record.op);
        })?;

        Ok(Self {
            dir,
            memtable,
            wal,
            next_seq: last_seq + 1,
            recovery,
            _lock: lock,
        })
    }

    /// The directory this database lives in.
    pub fn path(&self) -> &Path {
        &self.dir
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
    /// Returns `Result` even though it can't fail yet: once reads hit
    /// SSTables on disk (Task 3), they can.
    pub fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        // Missing and deleted look the same to the caller.
        Ok(self.memtable.get(key).cloned().flatten())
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

    /// Return all key-value pairs with `start <= key < end`, in key order.
    ///
    /// The range is half-open (end excluded) so that adjacent scans like
    /// `[a, m)` and `[m, z)` never overlap or skip a key.
    ///
    /// If `start >= end`, returns an empty vec instead of panicking.
    pub fn scan(&self, start: &[u8], end: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        // `BTreeMap::range` panics when start > end, and an empty half-open
        // range (start == end) has nothing in it anyway.
        if start >= end {
            return Ok(Vec::new());
        }

        Ok(self
            .memtable
            .range::<[u8], _>((Bound::Included(start), Bound::Excluded(end)))
            // Returning `None` from `filter_map` skips tombstones.
            .filter_map(|(k, v)| Some((k.clone(), v.clone()?)))
            .collect())
    }

    /// Number of live keys. Walks the whole memtable, because tombstones
    /// don't count.
    pub fn len(&self) -> usize {
        self.memtable.values().filter(|v| v.is_some()).count()
    }

    /// True if the database holds no keys.
    pub fn is_empty(&self) -> bool {
        self.memtable.values().all(|v| v.is_none())
    }

    /// The write path: log first, then memory.
    ///
    /// If the log append fails, the memtable is untouched and the sequence
    /// number isn't used up, so memory never holds a write the log lacks.
    fn write(&mut self, op: Op) -> Result<()> {
        let record = Record {
            seq: self.next_seq,
            op,
        };
        self.wal.append(&record)?;
        self.next_seq += 1;
        apply(&mut self.memtable, record.op);
        Ok(())
    }
}

/// Apply one logged operation to the memtable. Shared by the write path and
/// replay, so a write and its replay can never behave differently.
fn apply(memtable: &mut BTreeMap<Vec<u8>, Value>, op: Op) {
    match op {
        Op::Put { key, value } => {
            memtable.insert(key, Some(value));
        }
        Op::Delete { key } => {
            memtable.insert(key, None);
        }
    }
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
        assert!(db.scan(b"a", b"z")?.is_empty());
        assert!(db.is_empty());

        db.put(b"k", b"again")?;
        assert_eq!(db.get(b"k")?, Some(b"again".to_vec()));
        assert_eq!(db.len(), 1);
        Ok(())
    }
}
