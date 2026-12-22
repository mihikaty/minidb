//! minidb storage engine.
//!
//! Task 1: an in-memory key-value store.
//! Task 2: a write-ahead log, so every successful write survives a crash.
//! Task 3: the memtable is flushed to SSTables, sorted immutable tables on
//! disk, and reads merge the two.
//! Task 4: a manifest records which tables are live, and compaction merges
//! them on a background thread so that old versions don't pile up. Each table
//! has a bloom filter, so lookups skip tables that can't hold the key.

mod db;
mod error;
mod files;
mod levels;
mod manifest;
mod merge;
mod sst;
mod value;
mod wal;

pub use db::{Db, Options};
pub use error::{Error, Result};
pub use merge::Scan;
pub use wal::{Recovery, SyncMode};
