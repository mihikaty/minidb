//! minidb storage engine.
//!
//! Task 1: an in-memory key-value store.
//! Task 2: a write-ahead log, so every successful write survives a crash.
//! Task 3 (in progress): SSTables, sorted immutable tables on disk.

mod db;
mod error;
// Nothing outside the tests calls the SSTable code until flush (Task 3.4).
// Remove this `allow` then.
#[cfg_attr(not(test), allow(dead_code))]
mod sst;
mod value;
mod wal;

pub use db::{Db, Options};
pub use error::{Error, Result};
pub use wal::{Recovery, SyncMode};
