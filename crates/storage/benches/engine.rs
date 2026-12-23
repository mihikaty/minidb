//! Task 5.1: throughput benchmarks, measured with `criterion`.
//!
//! ```text
//! cargo bench -p minidb-storage --bench engine
//! cargo bench -p minidb-storage --bench engine -- read/   # one group
//! cargo bench -p minidb-storage --bench engine -- --test  # run each once, as a smoke test
//! ```
//!
//! Criterion runs each benchmark many times and reports a confidence interval
//! for the *mean* time per operation. It doesn't report tail latency (p99),
//! because it times batches of operations, not single ones; `latency.rs` does
//! that. Results and machine specs are recorded in `docs/benchmarks.md`.

use std::hint::black_box;
use std::time::Duration;

use criterion::{criterion_group, criterion_main, BatchSize, Criterion, Throughput};
use minidb_storage::{Db, Options, SyncMode};

mod common;
use common::{
    absent_key, bench_dir, bench_options, load, present_key, shuffled, table_count, value_for, Rng,
    LOADED_KEYS,
};

/// Keys written per measured write iteration. 100,000 × ~116 bytes is ~11.6 MB,
/// so each iteration includes two flushes: the number covers the whole write
/// path, not just appending to the log and a `BTreeMap`. It stays under four
/// flushes, so no compaction starts inside the measurement.
const WRITE_KEYS: u64 = 100_000;

/// Writes per iteration with `fsync` after each one. Far fewer, because each
/// takes as long as the disk needs.
const FSYNC_KEYS: u64 = 1_000;

/// Writing `keys` (in that order) into a fresh database is one iteration.
///
/// The fresh directory and `Db::open` are set up outside the timing, and the
/// `Db` is returned so that criterion drops it (closing files, joining the
/// compaction thread) outside the timing too.
fn bench_writes(c: &mut Criterion, name: &str, keys: &[Vec<u8>], options: Options) {
    let mut group = c.benchmark_group("write");
    group.throughput(Throughput::Elements(keys.len() as u64));
    group.sample_size(10);
    group.bench_function(name, |b| {
        b.iter_batched(
            || {
                let dir = bench_dir().expect("temp dir");
                let db = Db::open_with(dir.path(), options).expect("open");
                (dir, db)
            },
            |(dir, mut db)| {
                for key in keys {
                    db.put(key, &value_for(key)).expect("put");
                }
                (dir, db)
            },
            BatchSize::PerIteration,
        );
    });
    group.finish();
}

fn writes(c: &mut Criterion) {
    let in_order: Vec<Vec<u8>> = (0..WRITE_KEYS).map(present_key).collect();
    let random: Vec<Vec<u8>> = shuffled(WRITE_KEYS, 2)
        .into_iter()
        .map(present_key)
        .collect();
    bench_writes(c, "sequential", &in_order, bench_options());
    bench_writes(c, "random", &random, bench_options());

    let fsynced: Vec<Vec<u8>> = (0..FSYNC_KEYS).map(present_key).collect();
    let every_write = Options {
        sync: SyncMode::EveryWrite,
        ..Options::default()
    };
    bench_writes(c, "fsync_every_write", &fsynced, every_write);
}

/// Point reads and scans against one loaded database.
fn reads(c: &mut Criterion) {
    let dir = bench_dir().expect("temp dir");
    let db = load(dir.path(), LOADED_KEYS, bench_options()).expect("load");
    eprintln!(
        "read benchmarks: {LOADED_KEYS} keys in {} tables (plus the memtable)",
        table_count(dir.path()).expect("count tables")
    );

    // Lookups go through the keys in a shuffled order, so consecutive reads
    // don't hit the same block and get it for free from the CPU cache.
    let order = shuffled(LOADED_KEYS, 3);
    let present: Vec<Vec<u8>> = order.iter().map(|&i| present_key(i)).collect();
    let absent: Vec<Vec<u8>> = order.iter().map(|&i| absent_key(i)).collect();

    let mut group = c.benchmark_group("read");
    group.throughput(Throughput::Elements(1));
    let mut next = 0;
    group.bench_function("get_present", |b| {
        b.iter(|| {
            next = (next + 1) % present.len();
            let value = db.get(black_box(&present[next])).expect("get");
            debug_assert!(value.is_some());
            value
        });
    });
    group.bench_function("get_absent", |b| {
        b.iter(|| {
            next = (next + 1) % absent.len();
            let value = db.get(black_box(&absent[next])).expect("get");
            debug_assert!(value.is_none());
            value
        });
    });
    group.finish();

    // A short range scan from a random start: the "list the next page" query.
    // Most of its cost is setting up the k-way merge (one iterator per table).
    let mut group = c.benchmark_group("scan");
    const SHORT: u64 = 100;
    group.throughput(Throughput::Elements(SHORT));
    let mut rng = Rng::new(4);
    group.bench_function("100_keys", |b| {
        b.iter(|| {
            let start = rng.below(LOADED_KEYS - SHORT);
            let (from, to) = (present_key(start), present_key(start + SHORT));
            let mut count = 0;
            for entry in db.scan(&from, &to).expect("scan") {
                black_box(entry.expect("entry"));
                count += 1;
            }
            debug_assert_eq!(count, SHORT);
            count
        });
    });

    // Every key once: how fast the merge streams once it's set up.
    group.throughput(Throughput::Elements(LOADED_KEYS));
    group.sample_size(10);
    group.bench_function("all_keys", |b| {
        b.iter(|| {
            let mut count = 0u64;
            for entry in db.scan(b"", b"\xff").expect("scan") {
                black_box(entry.expect("entry"));
                count += 1;
            }
            debug_assert_eq!(count, LOADED_KEYS);
            count
        });
    });
    group.finish();
}

criterion_group! {
    name = benches;
    // Shorter than criterion's default 5 s per benchmark: the results are
    // stable well before that, and the whole run stays under a few minutes.
    config = Criterion::default().measurement_time(Duration::from_secs(3));
    targets = writes, reads
}
criterion_main!(benches);
