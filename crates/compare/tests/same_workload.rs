//! Task 5.2: checks that the comparison compares like with like.
//!
//! A comparison is only fair if both engines do the same job. These tests run
//! the benchmark's own helpers against every engine and check that:
//!
//! - every engine returns the same answers to the same workload (so neither
//!   is skipping work, e.g. a scan that stops early or a `get` that misses),
//! - every engine keeps an acknowledged write across a reopen, so RocksDB's
//!   write-ahead log is really on, as minidb's is,
//! - RocksDB really runs with the settings `src/rocks.rs` claims (read back
//!   from the `OPTIONS` file RocksDB writes, not from our own code).
//!
//! Without `--features rocksdb` only the minidb side runs, which still checks
//! the shared helpers. With it:
//!
//! ```text
//! cargo test -p minidb-compare --features rocksdb
//! ```

use std::collections::BTreeMap;

use minidb_compare::{Durability, Result};

#[path = "../../storage/benches/common/mod.rs"]
mod common;
#[path = "../benches/shared/mod.rs"]
mod shared;

use common::{absent_key, present_key, value_for};
use shared::{count, fresh, load, read_engines, write_engines};

/// ~70,000 × 116 bytes is ~8 MB: two flushes in each engine (both flush at
/// 4 MB), so reads go through tables and a memtable, as in the benchmark.
const KEYS: u64 = 70_000;

#[test]
fn every_engine_gives_the_same_answers() -> Result<()> {
    // What every engine should return: the model is a plain BTreeMap.
    let model: BTreeMap<Vec<u8>, Vec<u8>> = (0..KEYS)
        .map(|i| {
            let key = present_key(i);
            let value = value_for(&key);
            (key, value)
        })
        .collect();

    for (name, open) in read_engines() {
        let (dir, mut engine) = fresh(open, Durability::Os)?;
        load(engine.as_mut(), KEYS)?;
        assert!(
            common::table_count(dir.path())? >= 1,
            "{name}: the data should have reached at least one table"
        );

        for i in 0..KEYS {
            let key = present_key(i);
            assert_eq!(engine.get(&key)?.as_ref(), model.get(&key), "{name} {i}");
            assert_eq!(engine.get(&absent_key(i))?, None, "{name} absent {i}");
        }

        // A short scan, like `scan/100_keys`: the same entries, in order.
        let (from, to) = (present_key(500), present_key(600));
        let mut seen = Vec::new();
        engine.scan(&from, &to, &mut |key, value| {
            seen.push((key.to_vec(), value.to_vec()));
        })?;
        let expected: Vec<_> = model
            .range(from.clone()..to.clone())
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        assert_eq!(seen, expected, "{name}: short scan");

        // A full scan, like `scan/all_keys`, through the helper it uses.
        assert_eq!(count(engine.as_ref(), b"", b"\xff")?, KEYS, "{name}: full");
        // Empty and inverted ranges are empty, not errors.
        assert_eq!(count(engine.as_ref(), &to, &to)?, 0, "{name}: empty");
    }
    Ok(())
}

#[test]
fn every_engine_keeps_a_write_across_a_reopen() -> Result<()> {
    for (name, open) in write_engines() {
        for durability in [Durability::Os, Durability::Disk] {
            let (dir, mut engine) = fresh(open, durability)?;
            engine.put(b"key", b"value")?;
            // Dropped without a flush: the write is only in the memtable and
            // the log, so only replaying the log can bring it back.
            drop(engine);
            let engine = open(dir.path(), durability)?;
            assert_eq!(
                engine.get(b"key")?,
                Some(b"value".to_vec()),
                "{name} {durability:?}"
            );
        }
    }
    Ok(())
}

/// RocksDB writes the options it is really running with to `OPTIONS-<n>` in
/// the database directory. Reading them back catches a setting that our code
/// set but RocksDB ignored or overrode.
#[cfg(feature = "rocksdb")]
#[test]
fn rocksdb_runs_with_minidb_matching_settings() -> Result<()> {
    use minidb_compare::{BlockCache, RocksDb};

    for cache in [BlockCache::Default, BlockCache::Off] {
        let dir = tempfile::tempdir()?;
        drop(RocksDb::open(dir.path(), Durability::Os, cache)?);

        // RocksDB may keep an older `OPTIONS` file too; the newest has the
        // highest number, and the numbers are zero-padded, so it sorts last.
        let mut newest = None;
        for entry in std::fs::read_dir(dir.path())? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if name.starts_with("OPTIONS-") && newest.as_ref().is_none_or(|n| &name > n) {
                newest = Some(name);
            }
        }
        let newest = newest.expect("RocksDB wrote an OPTIONS file");
        let text = std::fs::read_to_string(dir.path().join(newest))?;
        // `OPTIONS` lines look like `  write_buffer_size=4194304`.
        let has = |line: &str| text.lines().any(|l| l.trim() == line);

        assert!(has("write_buffer_size=4194304"), "4 MB memtable");
        assert!(has("compression=kNoCompression"), "no compression");
        assert!(has("level0_file_num_compaction_trigger=4"), "L0 trigger");
        assert!(
            has("target_file_size_base=4194304"),
            "4 MB compaction output"
        );
        assert!(has("block_size=4096"), "4 KB blocks");
        // The file names the filter but not its bits per key, so the "10"
        // in `set_bloom_filter(10.0, false)` can't be checked from here.
        assert!(has("filter_policy=bloomfilter"), "a bloom filter");
        assert!(has("partition_filters=false"), "one filter per table");
        assert_eq!(
            has("no_block_cache=true"),
            cache == BlockCache::Off,
            "block cache {cache:?}"
        );
    }
    Ok(())
}
