//! Shared by both comparison benchmarks and the test that checks them
//! (`tests/same_workload.rs`). The keys, values and shuffles come from the 5.1
//! helpers (`crates/storage/benches/common`), included next to this module by
//! every file that uses it, so the comparison runs exactly the 5.1 workload.

// Each file that includes this module uses a different part of it.
#![allow(dead_code)]

use minidb_compare::{Durability, Engine, MiniDb, Opener, Result};

use super::common::{bench_dir, present_key, shuffled, value_for};

/// An engine's name, as shown in results, and the function that opens it.
pub type Named = (&'static str, Opener);

/// Engines whose writes are compared.
pub fn write_engines() -> Vec<Named> {
    #[allow(unused_mut)] // Only changed when RocksDB is built.
    let mut engines: Vec<Named> = vec![("minidb", MiniDb::open_boxed)];
    #[cfg(feature = "rocksdb")]
    engines.push(("rocksdb", minidb_compare::RocksDb::open_boxed));
    engines
}

/// Engines whose reads are compared: the write engines, plus RocksDB with its
/// block cache turned off. Writes don't use the block cache, so that variant
/// would only repeat the RocksDB write numbers.
pub fn read_engines() -> Vec<Named> {
    #[allow(unused_mut)] // Only changed when RocksDB is built.
    let mut engines = write_engines();
    #[cfg(feature = "rocksdb")]
    engines.push((
        "rocksdb-nocache",
        minidb_compare::RocksDb::open_boxed_nocache,
    ));
    engines
}

/// A fresh, empty database in its own temporary directory. The directory is
/// returned too, because it is deleted when dropped.
pub fn fresh(open: Opener, durability: Durability) -> Result<(tempfile::TempDir, Box<dyn Engine>)> {
    let dir = bench_dir()?;
    let engine = open(dir.path(), durability)?;
    Ok((dir, engine))
}

/// The 5.1 read data set, for any engine: `n` present keys in the same
/// shuffled order as `common::load` (seed 1), then a wait for compaction.
pub fn load(engine: &mut dyn Engine, n: u64) -> Result<()> {
    for i in shuffled(n, 1) {
        let key = present_key(i);
        engine.put(&key, &value_for(&key))?;
    }
    engine.wait_for_compaction()
}

/// Number of entries with `start <= key < end`, visiting each one. Every
/// entry passes through `black_box`, so the compiler can't skip reading it.
pub fn count(engine: &dyn Engine, start: &[u8], end: &[u8]) -> Result<u64> {
    let mut count = 0;
    engine.scan(start, end, &mut |key, value| {
        std::hint::black_box((key, value));
        count += 1;
    })?;
    Ok(count)
}
