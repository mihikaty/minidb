//! Shared by the two benchmarks (`engine.rs` and `latency.rs`) and by the test
//! that checks them (`tests/m5_bench_support.rs`).
//!
//! Everything here is deterministic: the same seed gives the same keys in the
//! same order, so two runs (or minidb and another engine in 5.2) measure
//! exactly the same work.

// Each file that includes this module uses a different part of it.
#![allow(dead_code)]

use std::fs;
use std::path::Path;
use std::time::Duration;

use minidb_storage::{Db, Options, Result, SyncMode};

/// Keys loaded into the read benchmarks' database.
///
/// 250,000 entries of 116 bytes (16-byte key, 100-byte value) are ~29 MB, so
/// with the default 4 MB memtable there are 6 flushes: the first 4 are
/// compacted into level 1 and the last 2 stay in level 0, and the rest is in
/// the memtable. Reads then go through every kind of source. (On the machine
/// in `docs/benchmarks.md` that left 6 table files: 2 in level 0, 4 in level 1.)
pub const LOADED_KEYS: u64 = 250_000;

/// Value size. 100 bytes is the value size in RocksDB's and LevelDB's own
/// `db_bench` defaults, which makes numbers easier to compare.
pub const VALUE_LEN: usize = 100;

/// Key `i` of the data set. Only even `n` are ever written, so the odd ones
/// are absent keys that still fall *inside* every table's key range. That
/// matters: an absent key outside the range is rejected by a cheap range check
/// and would say nothing about the bloom filter.
///
/// Fixed width (12 digits), so byte order is number order and sequential
/// writes really arrive in key order.
pub fn key(n: u64) -> Vec<u8> {
    format!("user{n:012}").into_bytes()
}

/// The `i`th present key.
pub fn present_key(i: u64) -> Vec<u8> {
    key(2 * i)
}

/// The `i`th absent key: between two present ones.
pub fn absent_key(i: u64) -> Vec<u8> {
    key(2 * i + 1)
}

/// A value that depends on the key, so a test can tell a wrong value from a
/// right one. Not random: compressibility doesn't matter because minidb
/// doesn't compress.
pub fn value_for(key: &[u8]) -> Vec<u8> {
    let mut value = Vec::with_capacity(VALUE_LEN);
    while value.len() < VALUE_LEN {
        value.extend_from_slice(key);
        value.push(b'|');
    }
    value.truncate(VALUE_LEN);
    value
}

/// splitmix64: a tiny, well-known pseudo-random generator. Written here instead
/// of adding the `rand` crate, because all we need is a repeatable shuffle.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A number in `0..n`. The tiny bias of `%` doesn't matter for a benchmark.
    pub fn below(&mut self, n: u64) -> u64 {
        self.next_u64() % n
    }
}

/// `0..n` in a random but repeatable order (Fisher–Yates shuffle).
pub fn shuffled(n: u64, seed: u64) -> Vec<u64> {
    let mut order: Vec<u64> = (0..n).collect();
    let mut rng = Rng::new(seed);
    for i in (1..order.len()).rev() {
        let j = rng.below(i as u64 + 1) as usize;
        order.swap(i, j);
    }
    order
}

/// Options for the benchmarks: defaults, except that writes don't wait for
/// `fsync`. With `EveryWrite` a benchmark measures the disk, not the engine
/// (see `write/fsync_every_write` in `engine.rs` for that cost on its own).
pub fn bench_options() -> Options {
    Options {
        sync: SyncMode::OsDecides,
        ..Options::default()
    }
}

/// Where benchmark databases go. Set `MINIDB_BENCH_DIR` to put them on a
/// particular disk; otherwise the system temp directory is used. Check that it
/// isn't a RAM disk (`df -T`), or write numbers will look far too good.
pub fn bench_dir() -> Result<tempfile::TempDir> {
    Ok(match std::env::var_os("MINIDB_BENCH_DIR") {
        Some(dir) => {
            fs::create_dir_all(&dir)?;
            tempfile::tempdir_in(dir)?
        }
        None => tempfile::tempdir()?,
    })
}

/// Write `n` present keys in shuffled order, then wait for compaction to
/// finish, so reads are measured against a settled set of tables rather than
/// racing a merge.
pub fn load(dir: &Path, n: u64, options: Options) -> Result<Db> {
    let mut db = Db::open_with(dir, options)?;
    for i in shuffled(n, 1) {
        let key = present_key(i);
        db.put(&key, &value_for(&key))?;
    }
    db.wait_for_compaction()?;
    Ok(db)
}

/// Number of `.sst` files in `dir`, printed next to results so a reader knows
/// how many tables a read could have had to look at.
pub fn table_count(dir: &Path) -> Result<usize> {
    let mut count = 0;
    for entry in fs::read_dir(dir)? {
        if entry?.path().extension().is_some_and(|x| x == "sst") {
            count += 1;
        }
    }
    Ok(count)
}

/// Latency percentiles of one measured operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Percentiles {
    pub p50: Duration,
    pub p90: Duration,
    pub p99: Duration,
    pub p999: Duration,
    pub max: Duration,
}

/// Percentiles by the nearest-rank method: p99 is the smallest sample that at
/// least 99% of samples are less than or equal to. No interpolation, so every
/// reported number is a latency that really happened.
///
/// `None` for no samples. Sorts `samples` in place.
pub fn percentiles(samples: &mut [Duration]) -> Option<Percentiles> {
    if samples.is_empty() {
        return None;
    }
    samples.sort_unstable();
    let n = samples.len();
    // Rank `ceil(p * n)`, counted from 1, computed in thousandths so it stays
    // in integers: p99.9 can't be written as a whole percent.
    let at = |per_mille: usize| samples[(per_mille * n).div_ceil(1000).max(1) - 1];
    Some(Percentiles {
        p50: at(500),
        p90: at(900),
        p99: at(990),
        p999: at(999),
        max: samples[n - 1],
    })
}
