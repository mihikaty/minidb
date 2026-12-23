//! Task 5.1: tail latency (p50/p90/p99/p99.9/max) of single operations.
//!
//! ```text
//! cargo bench -p minidb-storage --bench latency
//! ```
//!
//! Criterion (in `engine.rs`) times batches and reports the mean. A mean hides
//! the slow operations: if 1 write in 100 waits 50 ms for a flush, the mean
//! barely moves but a user notices. So this times every operation on its own
//! with `Instant` and sorts the samples. Reading the clock twice costs a few
//! tens of nanoseconds, which is included in each sample.
//!
//! This is a plain program (`harness = false` in Cargo.toml), not a criterion
//! benchmark.

use std::hint::black_box;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use minidb_storage::{Db, Result};

mod common;
use common::{
    absent_key, bench_dir, bench_options, load, percentiles, present_key, shuffled, table_count,
    value_for, LOADED_KEYS,
};

/// Lookups timed per kind (present, absent).
const READS: u64 = 200_000;

/// Writes timed in the write test. ~58 MB, so it runs through many flushes
/// and several compactions, which is where slow writes come from.
const WRITES: u64 = 500_000;

/// A put this slow did more than append to the log and memtable.
const SLOW_PUT: Duration = Duration::from_millis(1);

fn main() -> ExitCode {
    // Arguments (`cargo bench` passes `--bench`) are ignored.
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("latency benchmark failed: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    println!(
        "{:<14} {:>9} {:>9} {:>9} {:>9} {:>9}",
        "operation", "p50", "p90", "p99", "p99.9", "max"
    );
    writes()?;
    reads()?;
    Ok(())
}

/// Random-order writes into a fresh database, each one timed. Includes the
/// writes that had to flush the memtable first, and any that waited because
/// level 0 was full.
fn writes() -> Result<()> {
    let dir = bench_dir()?;
    let mut db = Db::open_with(dir.path(), bench_options())?;
    let mut samples = Vec::with_capacity(WRITES as usize);
    for i in shuffled(WRITES, 5) {
        let key = present_key(i);
        let value = value_for(&key);
        let start = Instant::now();
        db.put(&key, &value)?;
        samples.push(start.elapsed());
    }
    // Counted before `report` sorts the samples. A flush takes milliseconds,
    // so this is roughly the number of flushes plus any waits for compaction.
    let slow = samples.iter().filter(|d| **d >= SLOW_PUT).count();
    report("put (random)", &mut samples);
    println!("  ({slow} puts took {} or more)", show(SLOW_PUT));
    Ok(())
}

fn reads() -> Result<()> {
    let dir = bench_dir()?;
    let db = load(dir.path(), LOADED_KEYS, bench_options())?;

    // Warm up: one pass over every key so the OS has the files cached and the
    // first lookups aren't measuring the disk. The benchmark then measures the
    // engine, which is what a comparison with another engine should compare.
    for i in 0..LOADED_KEYS {
        black_box(db.get(&present_key(i))?);
    }

    let order = shuffled(READS, 6);
    let mut samples = Vec::with_capacity(READS as usize);
    for &i in &order {
        let key = present_key(i % LOADED_KEYS);
        let start = Instant::now();
        let value = db.get(&key)?;
        samples.push(start.elapsed());
        assert!(value.is_some(), "present key missing");
    }
    report("get present", &mut samples);

    samples.clear();
    for &i in &order {
        let key = absent_key(i % LOADED_KEYS);
        let start = Instant::now();
        let value = db.get(&key)?;
        samples.push(start.elapsed());
        assert!(value.is_none(), "absent key found");
    }
    report("get absent", &mut samples);

    println!(
        "\nreads: {LOADED_KEYS} keys in {} tables plus the memtable",
        table_count(dir.path())?
    );
    Ok(())
}

fn report(name: &str, samples: &mut [Duration]) {
    let Some(p) = percentiles(samples) else {
        println!("{name:<14} (no samples)");
        return;
    };
    println!(
        "{name:<14} {:>9} {:>9} {:>9} {:>9} {:>9}",
        show(p.p50),
        show(p.p90),
        show(p.p99),
        show(p.p999),
        show(p.max)
    );
}

/// Microseconds with one decimal under 1 ms, else milliseconds.
fn show(d: Duration) -> String {
    let us = d.as_secs_f64() * 1e6;
    if us < 1000.0 {
        format!("{us:.1} µs")
    } else {
        format!("{:.1} ms", us / 1000.0)
    }
}
