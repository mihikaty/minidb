//! Task 5.1: checks that the benchmarks measure what they say they measure.
//!
//! A benchmark that silently looks up the wrong keys still prints a number.
//! These tests run the benchmarks' own helpers (from `benches/common`) on a
//! small database and check the claims the numbers depend on: present keys are
//! present with the right value, absent keys are absent but inside the tables'
//! key range, the data really spans level 0 and level 1, and the percentile
//! math is right.

use std::time::Duration;

use minidb_storage::{Options, Result, SyncMode};

#[path = "../benches/common/mod.rs"]
mod common;
use common::{absent_key, load, percentiles, present_key, shuffled, table_count, value_for};

/// A small memtable, so a few thousand keys give the same shape as the real
/// benchmark: some tables compacted into level 1, some still in level 0.
fn small_options() -> Options {
    Options {
        sync: SyncMode::OsDecides,
        memtable_limit: 20_000,
    }
}

#[test]
fn loaded_data_has_present_and_absent_keys_where_expected() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let n = 3_000;
    let db = load(dir.path(), n, small_options())?;

    // ~350 KB through a 20 KB memtable: many flushes, so several compactions
    // ran, and more than one table is left to read from.
    assert!(table_count(dir.path())? > 1);

    for i in 0..n {
        let key = present_key(i);
        assert_eq!(db.get(&key)?, Some(value_for(&key)), "present key {i}");
        assert_eq!(db.get(&absent_key(i))?, None, "absent key {i}");
    }

    // Absent keys sit between present ones, so they are inside every key
    // range and only the bloom filter (or a block read) can rule them out.
    for i in 0..n - 1 {
        assert!(present_key(i) < absent_key(i));
        assert!(absent_key(i) < present_key(i + 1));
    }

    // The scan benchmark counts on keys sorting in number order.
    let first_100: Vec<_> = db
        .scan(&present_key(10), &present_key(110))?
        .collect::<Result<_>>()?;
    assert_eq!(first_100.len(), 100);
    assert_eq!(first_100[0].0, present_key(10));
    assert_eq!(first_100[99].0, present_key(109));
    Ok(())
}

#[test]
fn shuffle_is_a_repeatable_permutation() {
    let a = shuffled(1_000, 7);
    assert_eq!(a, shuffled(1_000, 7), "same seed, same order");
    assert_ne!(a, shuffled(1_000, 8), "different seed, different order");
    let mut sorted = a.clone();
    sorted.sort_unstable();
    assert_eq!(sorted, (0..1_000).collect::<Vec<_>>(), "every index once");
    assert_ne!(a, sorted, "actually shuffled");
}

fn us(n: u64) -> Duration {
    Duration::from_micros(n)
}

#[test]
fn percentiles_use_nearest_rank() {
    assert_eq!(percentiles(&mut []), None);

    // 1..=1000 µs in reverse: p50 is the 500th smallest, p99 the 990th.
    let mut samples: Vec<Duration> = (1..=1000).rev().map(us).collect();
    let p = percentiles(&mut samples).unwrap();
    assert_eq!(p.p50, us(500));
    assert_eq!(p.p90, us(900));
    assert_eq!(p.p99, us(990));
    assert_eq!(p.p999, us(999));
    assert_eq!(p.max, us(1000));

    // One sample: every percentile is that sample.
    let p = percentiles(&mut [us(7)]).unwrap();
    assert_eq!((p.p50, p.p99, p.max), (us(7), us(7), us(7)));

    // 99 fast and 1 slow: p99 is still fast, and only max shows the slow one.
    // That's what "p99" means, and why the table also prints max.
    let mut samples = vec![us(1); 99];
    samples.push(us(500));
    let p = percentiles(&mut samples).unwrap();
    assert_eq!(p.p99, us(1));
    assert_eq!(p.p999, us(500));
    assert_eq!(p.max, us(500));
}
