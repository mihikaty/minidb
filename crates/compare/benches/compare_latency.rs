//! Task 5.2: the 5.1 tail-latency measurements, run for minidb and RocksDB.
//!
//! ```text
//! cargo bench -p minidb-compare --features rocksdb --bench compare_latency
//! ```
//!
//! Same method as `crates/storage/benches/latency.rs`: every operation is
//! timed on its own with `Instant`, and the samples are sorted for
//! percentiles. A plain program (`harness = false`), not a criterion benchmark.

use std::hint::black_box;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use minidb_compare::{Durability, Opener, Result};

#[path = "../../storage/benches/common/mod.rs"]
mod common;
mod shared;

use common::{absent_key, percentiles, present_key, shuffled, value_for, LOADED_KEYS};
use shared::{fresh, load, read_engines, write_engines};

/// Same counts as `latency.rs`.
const READS: u64 = 200_000;
const WRITES: u64 = 500_000;

/// A put this slow did more than append to the log and memtable.
const SLOW_PUT: Duration = Duration::from_millis(1);

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("latency comparison failed: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    println!(
        "{:<32} {:>9} {:>9} {:>9} {:>9} {:>9}",
        "operation", "p50", "p90", "p99", "p99.9", "max"
    );
    for (name, open) in write_engines() {
        writes(name, open)?;
    }
    for (name, open) in read_engines() {
        reads(name, open)?;
    }
    Ok(())
}

/// Random-order writes into a fresh database, each one timed.
fn writes(name: &str, open: Opener) -> Result<()> {
    let (_dir, mut engine) = fresh(open, Durability::Os)?;
    let mut samples = Vec::with_capacity(WRITES as usize);
    for i in shuffled(WRITES, 5) {
        let key = present_key(i);
        let value = value_for(&key);
        let start = Instant::now();
        engine.put(&key, &value)?;
        samples.push(start.elapsed());
    }
    let slow = samples.iter().filter(|d| **d >= SLOW_PUT).count();
    let total: Duration = samples.iter().sum();
    report(&format!("{name} put (random)"), &mut samples);
    println!(
        "  {slow} puts took {} or more; all {WRITES} took {:.2} s",
        show(SLOW_PUT),
        total.as_secs_f64()
    );
    Ok(())
}

/// Present and absent lookups against the loaded data set, after one warm-up
/// pass over every key (so the OS, and RocksDB's block cache if it has one,
/// hold the data).
fn reads(name: &str, open: Opener) -> Result<()> {
    let (_dir, mut engine) = fresh(open, Durability::Os)?;
    load(engine.as_mut(), LOADED_KEYS)?;
    for i in 0..LOADED_KEYS {
        black_box(engine.get(&present_key(i))?);
    }

    let order = shuffled(READS, 6);
    let mut samples = Vec::with_capacity(READS as usize);
    for &i in &order {
        let key = present_key(i % LOADED_KEYS);
        let start = Instant::now();
        let value = engine.get(&key)?;
        samples.push(start.elapsed());
        if value.is_none() {
            return Err(format!("{name}: present key missing").into());
        }
    }
    report(&format!("{name} get present"), &mut samples);

    samples.clear();
    for &i in &order {
        let key = absent_key(i % LOADED_KEYS);
        let start = Instant::now();
        let value = engine.get(&key)?;
        samples.push(start.elapsed());
        if value.is_some() {
            return Err(format!("{name}: absent key found").into());
        }
    }
    report(&format!("{name} get absent"), &mut samples);
    println!("  tables: {}", engine.tables()?);
    Ok(())
}

fn report(name: &str, samples: &mut [Duration]) {
    let Some(p) = percentiles(samples) else {
        println!("{name:<32} (no samples)");
        return;
    };
    println!(
        "{name:<32} {:>9} {:>9} {:>9} {:>9} {:>9}",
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
