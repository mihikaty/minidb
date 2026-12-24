//! Task 5.2: the 5.1 throughput benchmarks, run for minidb and RocksDB.
//!
//! ```text
//! cargo bench -p minidb-compare --features rocksdb --bench compare
//! cargo bench -p minidb-compare --features rocksdb --bench compare -- read/   # one group
//! cargo bench -p minidb-compare --features rocksdb --bench compare -- --test  # each once
//! ```
//!
//! Same benchmarks as `crates/storage/benches/engine.rs`, with the engine as a
//! parameter: criterion names them `write/random/minidb`,
//! `write/random/rocksdb` and so on, and prints them one after another.
//! Results and explanations are in `docs/benchmarks.md`.

use std::hint::black_box;
use std::time::Duration;

use criterion::{criterion_group, criterion_main, BatchSize, BenchmarkId, Criterion, Throughput};
use minidb_compare::{Durability, Opener};

#[path = "../../storage/benches/common/mod.rs"]
mod common;
mod shared;

use common::{absent_key, present_key, shuffled, Rng, LOADED_KEYS};
use shared::{count, fresh, load, read_engines, write_engines};

/// Same sizes as `engine.rs`: two flushes per iteration, no compaction.
const WRITE_KEYS: u64 = 100_000;
const FSYNC_KEYS: u64 = 1_000;

/// Writing `keys` (in that order) into a fresh database is one iteration. The
/// directory and the open, and the close when the engine is dropped, happen
/// outside the timing.
fn bench_writes(c: &mut Criterion, name: &str, keys: &[Vec<u8>], durability: Durability) {
    let mut group = c.benchmark_group("write");
    group.throughput(Throughput::Elements(keys.len() as u64));
    group.sample_size(10);
    for (engine_name, open) in write_engines() {
        group.bench_function(BenchmarkId::new(name, engine_name), |b| {
            b.iter_batched(
                || fresh(open, durability).expect("open"),
                |(dir, mut engine)| {
                    for key in keys {
                        engine.put(key, &common::value_for(key)).expect("put");
                    }
                    (dir, engine)
                },
                BatchSize::PerIteration,
            );
        });
    }
    group.finish();
}

fn writes(c: &mut Criterion) {
    let in_order: Vec<Vec<u8>> = (0..WRITE_KEYS).map(present_key).collect();
    let random: Vec<Vec<u8>> = shuffled(WRITE_KEYS, 2)
        .into_iter()
        .map(present_key)
        .collect();
    let fsynced: Vec<Vec<u8>> = (0..FSYNC_KEYS).map(present_key).collect();
    bench_writes(c, "sequential", &in_order, Durability::Os);
    bench_writes(c, "random", &random, Durability::Os);
    bench_writes(c, "fsync_every_write", &fsynced, Durability::Disk);
}

/// Point reads and scans, one loaded database per engine.
fn reads_for(c: &mut Criterion, name: &str, open: Opener) {
    let (_dir, mut engine) = fresh(open, Durability::Os).expect("open");
    load(engine.as_mut(), LOADED_KEYS).expect("load");
    eprintln!(
        "{name}: {LOADED_KEYS} keys, {} (plus the memtable)",
        engine.tables().expect("tables")
    );

    let order = shuffled(LOADED_KEYS, 3);
    let present: Vec<Vec<u8>> = order.iter().map(|&i| present_key(i)).collect();
    let absent: Vec<Vec<u8>> = order.iter().map(|&i| absent_key(i)).collect();

    let mut group = c.benchmark_group("read");
    group.throughput(Throughput::Elements(1));
    let mut next = 0;
    group.bench_function(BenchmarkId::new("get_present", name), |b| {
        b.iter(|| {
            next = (next + 1) % present.len();
            let value = engine.get(black_box(&present[next])).expect("get");
            debug_assert!(value.is_some());
            value
        });
    });
    group.bench_function(BenchmarkId::new("get_absent", name), |b| {
        b.iter(|| {
            next = (next + 1) % absent.len();
            let value = engine.get(black_box(&absent[next])).expect("get");
            debug_assert!(value.is_none());
            value
        });
    });
    group.finish();

    let mut group = c.benchmark_group("scan");
    const SHORT: u64 = 100;
    group.throughput(Throughput::Elements(SHORT));
    let mut rng = Rng::new(4);
    group.bench_function(BenchmarkId::new("100_keys", name), |b| {
        b.iter(|| {
            let start = rng.below(LOADED_KEYS - SHORT);
            let (from, to) = (present_key(start), present_key(start + SHORT));
            let n = count(engine.as_ref(), &from, &to).expect("scan");
            debug_assert_eq!(n, SHORT);
            n
        });
    });
    group.throughput(Throughput::Elements(LOADED_KEYS));
    group.sample_size(10);
    group.bench_function(BenchmarkId::new("all_keys", name), |b| {
        b.iter(|| {
            let n = count(engine.as_ref(), b"", b"\xff").expect("scan");
            debug_assert_eq!(n, LOADED_KEYS);
            n
        });
    });
    group.finish();
}

fn reads(c: &mut Criterion) {
    for (name, open) in read_engines() {
        reads_for(c, name, open);
    }
}

criterion_group! {
    name = benches;
    config = Criterion::default().measurement_time(Duration::from_secs(3));
    targets = writes, reads
}
criterion_main!(benches);
