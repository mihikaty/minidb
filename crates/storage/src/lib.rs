//! minidb storage engine.
//!
//! Task 1: an in-memory key-value store.
//! Task 2: a write-ahead log, so every successful write survives a crash.
//! Task 3: the memtable is flushed to SSTables, sorted immutable tables on
//! disk, and reads merge the two.

mod db;
mod error;
mod files;
mod merge;
mod sst;
mod value;
mod wal;

pub use db::{Db, Options};
pub use error::{Error, Result};
pub use merge::Scan;
pub use wal::{Recovery, SyncMode};
