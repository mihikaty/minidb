//! Task 5.2: the same workload against minidb and RocksDB.
//!
//! The benchmarks in `benches/` are written once, against the [`Engine`]
//! trait, and run for every engine. That is the point of the trait: if each
//! engine had its own copy of the benchmark, a small difference between the
//! copies (a different key order, a forgotten `fsync`) would show up as a
//! difference between the engines.
//!
//! The minidb side is always built. The RocksDB side needs the `rocksdb`
//! feature, because RocksDB is a large C++ library that takes minutes to
//! compile (see `Cargo.toml`).
//!
//! Results and the explanation of each difference are in
//! `docs/benchmarks.md`, under "minidb vs RocksDB".

use std::path::Path;

mod minidb;
pub use minidb::MiniDb;

#[cfg(feature = "rocksdb")]
mod rocks;
#[cfg(feature = "rocksdb")]
pub use rocks::{BlockCache, RocksDb};

/// Any error from either engine.
///
/// A boxed trait object instead of an enum of both engines' errors: this crate
/// is a benchmark harness, so callers only ever print an error, never match on
/// it. `Send + Sync` so it can cross threads like any other error.
pub type Error = Box<dyn std::error::Error + Send + Sync>;

/// `Result` with this crate's [`Error`].
pub type Result<T> = std::result::Result<T, Error>;

/// How far a write must get before `put` returns. Both engines get the same
/// promise, or the benchmark compares two different jobs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Durability {
    /// The write is in the log file, handed to the OS, but not `fsync`ed.
    /// Survives the process crashing, not a power cut. minidb's
    /// `SyncMode::OsDecides`; RocksDB's default (`sync = false`, WAL on).
    Os,
    /// The log is `fsync`ed before `put` returns. Survives a power cut.
    /// minidb's `SyncMode::EveryWrite`; RocksDB's `sync = true`.
    Disk,
}

/// The operations the 5.1 workload uses, in a shape both engines can provide.
///
/// The method signatures follow minidb's API (`get` returns an owned `Vec`,
/// `put` takes `&mut self`), so the minidb side is a thin wrapper and the
/// RocksDB side does the adapting.
pub trait Engine {
    /// Store `value` under `key`, replacing any older value.
    fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()>;

    /// The value stored under `key`, or `None`.
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>>;

    /// Call `visit` with every entry where `start <= key < end`, in key order.
    ///
    /// A callback instead of returning an iterator, because the two engines'
    /// iterators are different types with different lifetimes, and a trait
    /// method returning "some iterator borrowing `self`" would need more Rust
    /// machinery than the benchmark is worth. The callback gets slices, so
    /// RocksDB isn't forced to copy each entry into a `Vec` it doesn't need;
    /// minidb's scan already returns owned entries, and that cost is part of
    /// what's measured.
    fn scan(&self, start: &[u8], end: &[u8], visit: &mut dyn FnMut(&[u8], &[u8])) -> Result<()>;

    /// The table files on disk, in words (e.g. `"L0: 2, L1: 4"`). Printed next
    /// to results so a reader knows how many tables a read could touch.
    fn tables(&self) -> Result<String>;

    /// Block until background compaction has nothing left to do, so reads are
    /// measured against a settled set of tables. Does *not* flush the
    /// memtable: reads in both engines go through a memtable too.
    fn wait_for_compaction(&self) -> Result<()>;
}

/// Opens one kind of engine in a directory. The benchmarks take one of these
/// per engine and call it for every fresh database they need.
pub type Opener = fn(&Path, Durability) -> Result<Box<dyn Engine>>;
