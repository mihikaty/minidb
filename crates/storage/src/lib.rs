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

/// Compiles the Rust example in the README as a doctest, so the README can't
/// show an API that no longer exists. `cfg(doctest)` means this only exists
/// while `cargo test` collects doctests; normal builds never see it.
///
/// The example is marked `no_run`: it is compiled but not run, because running
/// it would create a `data` directory wherever the tests happen to run.
#[cfg(doctest)]
#[doc = include_str!("../../../README.md")]
pub struct ReadmeDoctests;
