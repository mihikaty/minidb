//! Write-ahead log.
//!
//! Every write is appended here before it touches the memtable, so a crash
//! can never lose a write that `put` or `delete` reported as successful.
//! On open, the log is replayed to rebuild the memtable.
//!
//! - `record`: the byte format of one entry (Task 2.2).
//! - `Wal`: appending entries and syncing them to disk (Task 2.3).
//! - `replay`: reading the log back on open, including a torn last entry
//!   left by a crash (Task 2.4).

pub(crate) mod record;

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;

use crate::error::{Error, Result};
use record::{Decoded, Record};

/// When to force written data from the OS's cache onto the physical disk.
///
/// The tradeoff in one line: `EveryWrite` survives power loss but each write
/// waits for the disk; `OsDecides` is much faster but survives only a crash
/// of this process, not of the whole machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SyncMode {
    /// Call `fsync` after every write before returning. A successful `put`
    /// is on disk even if the power is cut a moment later. The default,
    /// because a database should be safe unless told otherwise.
    #[default]
    EveryWrite,

    /// Hand writes to the operating system and let it decide when to save
    /// them to disk (usually within a few seconds). If *this process*
    /// crashes, the OS still has the data and nothing is lost. If the
    /// *machine* crashes or loses power, the last few seconds of writes can
    /// be lost.
    OsDecides,
}

/// What replay found while opening the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Recovery {
    /// Complete records read and applied.
    pub records: u64,
    /// Bytes cut off the end of the log because they held a partial record
    /// from a crash mid-write. 0 after a clean shutdown.
    pub truncated_bytes: u64,
}

/// The open log file.
#[derive(Debug)]
pub(crate) struct Wal {
    file: File,
    sync: SyncMode,
    /// Length of the file in valid, complete records. Used to undo a
    /// partly-written record if an append fails.
    len: u64,
    /// Set after a failed write or sync. From then on we can't be sure what
    /// is on disk, so every write is refused until the database is reopened
    /// (which re-reads the log and finds out).
    poisoned: bool,
    /// Reused for every append, so encoding doesn't allocate each time.
    buf: Vec<u8>,
}

impl Wal {
    /// Open (or create) the log at `path` and replay it.
    ///
    /// `apply` is called once per record, in order. Returns the open log,
    /// the last sequence number seen (0 for an empty log), and what replay
    /// found.
    pub(crate) fn open(
        path: &Path,
        sync: SyncMode,
        mut apply: impl FnMut(Record),
    ) -> Result<(Wal, u64, Recovery)> {
        let created = !path.exists();

        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .open(path)?;

        if created {
            // A new file's *name* lives in the directory, and the directory
            // has to be synced too, or a power cut could lose the file itself.
            if let Some(dir) = path.parent() {
                sync_dir(dir)?;
            }
        }

        let (len, last_seq, recovery) = replay(&mut file, &mut apply)?;

        let wal = Wal {
            file,
            sync,
            len,
            poisoned: false,
            buf: Vec::new(),
        };
        Ok((wal, last_seq, recovery))
    }

    /// True once a write has failed and no more are accepted.
    pub(crate) fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    /// Append one record. When this returns `Ok`, the record is in the log
    /// (and on the physical disk, under `SyncMode::EveryWrite`).
    pub(crate) fn append(&mut self, record: &Record) -> Result<()> {
        if self.poisoned {
            return Err(Error::Poisoned);
        }

        self.buf.clear();
        record::encode(record, &mut self.buf);

        // One `write_all` per record: the file is opened in append mode, so
        // each record lands at the current end of the file.
        let result = self
            .file
            .write_all(&self.buf)
            .and_then(|()| match self.sync {
                SyncMode::EveryWrite => self.file.sync_data(),
                SyncMode::OsDecides => Ok(()),
            });

        match result {
            Ok(()) => {
                self.len += self.buf.len() as u64;
                Ok(())
            }
            Err(e) => {
                // The write may have landed partway. Try to cut the file back
                // to the last complete record so a later append can't land
                // after garbage. Either way, stop accepting writes: after a
                // failed fsync the OS may have dropped the data while marking
                // it clean, so retrying could silently lose it.
                let _ = self.file.set_len(self.len);
                self.poisoned = true;
                Err(Error::Io(e))
            }
        }
    }
}

/// Read every record from the start of the log, applying each in order.
///
/// What counts as a crash leftover (safe to cut off) versus real damage
/// (refuse to open):
///
/// 1. The file ends partway through a record → a write was interrupted.
///    Cut it off.
/// 2. The last record is complete in length but fails its checksum, and it
///    ends exactly at the end of the file → its bytes were only partly saved
///    before a crash. Cut it off.
/// 3. Everything from this point to the end of the file is zero bytes →
///    some filesystems grow a file before writing its contents, so a crash
///    can leave zeros. Cut them off.
/// 4. Anything else, such as a bad record with valid records after it, is
///    real corruption. Refuse to open rather than silently drop data.
fn replay(file: &mut File, apply: &mut impl FnMut(Record)) -> Result<(u64, u64, Recovery)> {
    use std::io::Read;

    // Read the whole log into memory. The memtable already holds all of it,
    // so this is the same order of size. (Task 3 keeps logs small by
    // starting a new one after every flush.)
    let mut data = Vec::new();
    file.read_to_end(&mut data)?;

    let mut offset = 0usize;
    let mut last_seq = 0u64;
    let mut records = 0u64;

    while offset < data.len() {
        let rest = &data[offset..];
        match record::decode(rest) {
            Ok(Decoded::Record(record, used)) => {
                if record.seq <= last_seq {
                    return Err(Error::Corruption(format!(
                        "WAL sequence went from {last_seq} to {} at byte {offset}",
                        record.seq
                    )));
                }
                last_seq = record.seq;
                apply(record);
                records += 1;
                offset += used;
            }
            Ok(Decoded::Incomplete) => {
                // Usually a torn last write (rule 1). But a damaged length
                // field in the *middle* of the log looks the same: it claims
                // more bytes than are left. If a valid record shows up
                // anywhere further on, this wasn't the end of the log.
                if let Some(at) = valid_record_after(rest, last_seq) {
                    return Err(Error::Corruption(format!(
                        "WAL record at byte {offset} has a bad length, \
                         but a valid record follows at byte {}",
                        offset + at
                    )));
                }
                break;
            }
            Err(Error::Corruption(msg)) => {
                if ends_exactly_at_eof(rest) || rest.iter().all(|&b| b == 0) {
                    break; // rules 2 and 3
                }
                return Err(Error::Corruption(format!("{msg} at byte {offset}")));
                // rule 4
            }
            Err(e) => return Err(e),
        }
    }

    let truncated_bytes = (data.len() - offset) as u64;
    if truncated_bytes > 0 {
        file.set_len(offset as u64)?;
        file.sync_all()?;
    }

    Ok((
        offset as u64,
        last_seq,
        Recovery {
            records,
            truncated_bytes,
        },
    ))
}

/// True if the record starting at `rest` claims a length that ends exactly
/// at the end of the file, meaning it's the last thing that was written.
fn ends_exactly_at_eof(rest: &[u8]) -> bool {
    match record::read_header(rest) {
        Some((_, payload_len)) => 8 + payload_len == rest.len(),
        None => false,
    }
}

/// Search `rest` (skipping its first byte) for any position where a valid
/// record with a newer sequence number decodes. Returns its offset.
///
/// Only runs when replay hits an incomplete record, which normally happens
/// once, on the last few bytes after a crash, so it's cheap in practice.
fn valid_record_after(rest: &[u8], last_seq: u64) -> Option<usize> {
    (1..rest.len()).find(|&at| {
        matches!(
            record::decode(&rest[at..]),
            Ok(Decoded::Record(ref r, _)) if r.seq > last_seq
        )
    })
}

/// Make a directory's entries (new files, renames) durable.
#[cfg(unix)]
pub(crate) fn sync_dir(dir: &Path) -> Result<()> {
    File::open(dir)?.sync_all()?;
    Ok(())
}

/// Windows doesn't allow opening a directory as a file, and NTFS makes
/// directory entries durable on its own, so there's nothing to do.
#[cfg(not(unix))]
pub(crate) fn sync_dir(_dir: &Path) -> Result<()> {
    Ok(())
}
