//! RocksDB behind the [`Engine`] trait, set up to match minidb where it can.
//!
//! RocksDB has hundreds of options. Left at their defaults, the comparison
//! would mostly measure option choices (a 64 MB memtable against minidb's
//! 4 MB, compression that minidb doesn't do, no bloom filters at all). So the
//! settings that minidb has an equivalent for are set to minidb's values, and
//! everything else is left as RocksDB ships it. `docs/benchmarks.md` lists the
//! differences that remain and what they do to the numbers.

use std::path::Path;

use rocksdb::{
    BlockBasedOptions, DBCompressionType, Options, ReadOptions, WaitForCompactOptions,
    WriteOptions, DB,
};

use crate::{Durability, Engine, Result};

/// Whether RocksDB keeps recently read blocks in its own memory cache.
///
/// minidb has no cache of its own: every lookup reads a block from the OS page
/// cache with a system call and checks its checksum. RocksDB's block cache
/// skips both for blocks it has seen. Running reads with and without it shows
/// how much of RocksDB's read advantage is the cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockCache {
    /// RocksDB's default block cache (32 MB LRU in RocksDB 11), which holds
    /// the whole read benchmark's data set.
    Default,
    /// No block cache: blocks come from the OS page cache, as in minidb.
    Off,
}

/// The settings minidb has an equivalent for, set to minidb's values.
/// Everything not set here is RocksDB's default.
fn options(cache: BlockCache) -> Options {
    let mut table = BlockBasedOptions::default();
    // minidb: ~4 KB data blocks (`sst/writer.rs`). Also RocksDB's default.
    table.set_block_size(4 * 1024);
    // minidb: one bloom filter per table, 10 bits per key (`sst/bloom.rs`).
    // RocksDB's default is no filter at all. `false` asks for a "full" filter
    // (one per table), not the old one-per-block kind.
    table.set_bloom_filter(10.0, false);
    if cache == BlockCache::Off {
        table.disable_cache();
    }

    let mut options = Options::default();
    options.create_if_missing(true);
    options.set_block_based_table_factory(&table);
    // minidb: flush after ~4 MB (`Options::memtable_limit`). RocksDB's default
    // is 64 MB. RocksDB counts memory used, including its skiplist's overhead,
    // while minidb counts key and value bytes, so RocksDB flushes a little
    // sooner for the same data.
    options.set_write_buffer_size(4 * 1024 * 1024);
    // minidb doesn't compress. RocksDB compresses with Snappy by default.
    options.set_compression_type(DBCompressionType::None);
    // minidb compacts level 0 at 4 tables. Also RocksDB's default; set here so
    // the match is written down.
    options.set_level_zero_file_num_compaction_trigger(4);
    // minidb splits compaction output into tables of about `memtable_limit`
    // (`db/compaction.rs`). RocksDB's default is 64 MB, which would leave the
    // whole read benchmark's data set in one table.
    options.set_target_file_size_base(4 * 1024 * 1024);
    options
}

/// A RocksDB database opened with [`options`].
pub struct RocksDb {
    db: DB,
    write: WriteOptions,
}

impl RocksDb {
    /// Opens (or creates) a RocksDB database in `dir`.
    pub fn open(dir: &Path, durability: Durability, cache: BlockCache) -> Result<Self> {
        let db = DB::open(&options(cache), dir)?;
        // The write-ahead log is on by default, and every write is appended
        // to it before `put` returns, like minidb. `sync` decides whether
        // that append is also `fsync`ed.
        let mut write = WriteOptions::default();
        write.set_sync(durability == Durability::Disk);
        Ok(Self { db, write })
    }

    /// RocksDB with its default block cache, boxed, for use as an
    /// [`Opener`](crate::Opener).
    pub fn open_boxed(dir: &Path, durability: Durability) -> Result<Box<dyn Engine>> {
        Ok(Box::new(Self::open(dir, durability, BlockCache::Default)?))
    }

    /// RocksDB without a block cache, boxed, for use as an
    /// [`Opener`](crate::Opener).
    pub fn open_boxed_nocache(dir: &Path, durability: Durability) -> Result<Box<dyn Engine>> {
        Ok(Box::new(Self::open(dir, durability, BlockCache::Off)?))
    }
}

impl Engine for RocksDb {
    fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        Ok(self.db.put_opt(key, value, &self.write)?)
    }

    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        // `get` copies the value into a new `Vec`, the same as minidb's `get`.
        // (`get_pinned` would avoid the copy; minidb has no equivalent, so it
        // isn't used here.)
        Ok(self.db.get(key)?)
    }

    fn scan(&self, start: &[u8], end: &[u8], visit: &mut dyn FnMut(&[u8], &[u8])) -> Result<()> {
        // The upper bound lets RocksDB stop at `end` by itself, and skip
        // tables that start past it, instead of us comparing every key.
        let mut read = ReadOptions::default();
        read.set_iterate_upper_bound(end);
        let mut iter = self.db.raw_iterator_opt(read);
        iter.seek(start);
        while iter.valid() {
            if let (Some(key), Some(value)) = (iter.key(), iter.value()) {
                visit(key, value);
            }
            iter.next();
        }
        // An iterator that stops early because of an I/O error just becomes
        // "not valid"; `status` is where the error is.
        Ok(iter.status()?)
    }

    fn tables(&self) -> Result<String> {
        // RocksDB's own count of table files per level. Seven levels is
        // RocksDB's default; only the non-empty ones are shown.
        let mut levels = Vec::new();
        for level in 0..7 {
            let property = format!("rocksdb.num-files-at-level{level}");
            let files = self.db.property_int_value(property.as_str())?.unwrap_or(0);
            if files > 0 {
                levels.push(format!("L{level}: {files}"));
            }
        }
        Ok(levels.join(", "))
    }

    fn wait_for_compaction(&self) -> Result<()> {
        // The default options don't flush the memtable first, matching minidb's
        // `wait_for_compaction`.
        Ok(self
            .db
            .wait_for_compact(&WaitForCompactOptions::default())?)
    }
}
