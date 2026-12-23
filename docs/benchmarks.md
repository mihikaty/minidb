# Benchmarks

Task 5.1. How fast minidb is, measured on one machine, with enough detail to rerun it.

```bash
cargo bench -p minidb-storage --bench engine    # throughput (criterion), ~2 min
cargo bench -p minidb-storage --bench latency   # p50/p99 of single operations, ~3 s
cargo bench -p minidb-storage --bench engine -- --test   # run each benchmark once, as a smoke test
MINIDB_BENCH_DIR=/some/disk cargo bench ...     # put the databases on a particular disk
```

Criterion keeps its reports in `target/criterion/`, and later runs print the change from the previous one.

## Machine

Recorded 2026-12-23, commit on branch `auto/task-5.1-benchmarks`.

| | |
|---|---|
| CPU | Intel Xeon @ 2.60 GHz (Ice Lake), 2 vCPUs, KVM virtual machine |
| Caches | L2 2.5 MB, L3 54 MB (shared with other tenants) |
| Memory | 8 GB |
| Disk | Virtual disk, ext4. Not a RAM disk. |
| OS | Linux 6.18 |
| Rust | 1.97.0, `bench` profile (optimized) |

A shared cloud VM is noisy: neighbours use the same CPUs and disk. Expect a few percent of variation between runs, and more in the slowest 0.1% of operations. A laptop will give different absolute numbers; compare minidb against other engines on the *same* machine (5.2), not against these.

## Workload

- Keys are `user` + a 12-digit number (16 bytes); values are 100 bytes. The same sizes as LevelDB's and RocksDB's `db_bench` defaults.
- Default options, except `SyncMode::OsDecides`: writes don't wait for `fsync`. With `fsync` on every write the benchmark measures the disk, so that has its own line.
- Reads use a database of 250,000 keys written in random order, then left to finish compacting: 6 tables (2 in level 0, 4 in level 1) plus about 33,000 keys still in the memtable.
- Only even numbers are written. Absent-key lookups use the odd numbers, which fall inside every table's key range, so the range check can't reject them and the bloom filter has to.
- The files are in the OS page cache during reads (the latency benchmark reads every key once first). These are engine numbers, not disk numbers.

## Throughput (criterion, `engine.rs`)

Mean time and the 95% confidence interval criterion reports.

| Benchmark | What one iteration does | Time | Throughput |
|---|---|---|---|
| `write/sequential` | 100,000 puts in key order into a new database (2 flushes) | 111.6 ms (109.2–114.3) | 896 K writes/s |
| `write/random` | the same 100,000 puts in random order | 136.5 ms (133.9–139.0) | 733 K writes/s |
| `write/fsync_every_write` | 1,000 puts with `SyncMode::EveryWrite` | 103.8 ms (95.9–112.7) | 9.6 K writes/s |
| `read/get_present` | one `get` of a key that exists | 2.11 µs (2.09–2.13) | 473 K reads/s |
| `read/get_absent` | one `get` of a key that doesn't | 551 ns (547–557) | 1.81 M reads/s |
| `scan/100_keys` | a scan of 100 keys from a random start | 41.1 µs (40.9–41.2) | 2.4 M keys/s |
| `scan/all_keys` | a scan of all 250,000 keys | 70.9 ms (70.6–71.2) | 3.5 M keys/s |

## Latency (`latency.rs`)

Each operation timed on its own. Six runs; the range shows the spread between them.

| Operation | p50 | p90 | p99 | p99.9 | max |
|---|---|---|---|---|---|
| `put`, random order, 500,000 into a new database | 0.8–0.9 µs | 1.3–1.7 µs | 2.8–3.4 µs | 25–26 µs | 21.5–24.6 ms |
| `get`, present key | 2.0–2.5 µs | 2.4–3.1 µs | 3.7–4.8 µs | 32–36 µs | 0.08–0.92 ms |
| `get`, absent key | 0.5 µs | 0.6–0.8 µs | 3.4–4.0 µs | 6–8 µs | 0.07–0.75 ms |

In every run exactly 13 puts took 1 ms or more: one per flush (500,000 × 116 bytes / 4 MB ≈ 13.8).

## What the numbers say

- **Sequential writes are ~20% faster than random ones.** The log and the flushed tables are the same size either way, so the difference is in memory. Most likely it's the memtable: inserting in key order always goes to the right-hand edge of the `BTreeMap`, so the nodes it touches stay in the CPU cache. (Not profiled; a guess to check.)
- **`fsync` costs about 100× throughput.** ~104 µs per write against ~1.1 µs. That's the price of `EveryWrite`, the default, and the reason `OsDecides` exists. This virtual disk acknowledges an `fsync` quickly; a laptop SSD is often slower, and a spinning disk takes milliseconds.
- **The slowest put is the flush.** p99.9 is 26 µs, but the maximum is ~24 ms: the put that found the memtable full and wrote a 4 MB table before it could go ahead. One write in ~36,000 pays for all of them. Making flush happen in the background (a second, immutable memtable) would remove this, at the cost of more moving parts.
- **No put waited for compaction.** The 500,000 writes ran through several compactions, and the only slow puts were the 13 flushes. The background thread kept level 0 under its limit of 8 tables.
- **An absent key is 4× cheaper than a present one.** A present key costs one block read from the page cache, a checksum and a binary search. An absent key usually costs only bloom filter probes (seven per table): a `get` asks the memtable, each of the 2 level 0 tables, and the one level 1 table whose range holds the key.
- **The bloom filter's misses show up at p99.** Absent lookups are 0.5–0.8 µs up to p90, then 3.4–4.0 µs at p99: about the cost of a present key. Each absent lookup asks 3 filters, each wrong 0.8% of the time, so about 2.5% of them get a "maybe" and read a block for nothing. That's more than 1%, so p99 lands among them, and less than 10%, so p90 doesn't.
- **A short scan is mostly setup.** 100 keys take 41 µs, 0.41 µs a key; the full scan streams at 0.28 µs a key. The difference is the setup: building the merge over four sources (the memtable, the 2 level 0 tables, and level 1 read as one chain) and finding the start block in each table.
- **The maximums are noise.** The slowest reads (0.1–0.9 ms) change a lot from run to run and match nothing in the engine; on a shared VM they are most likely the thread being descheduled.

## Not measured yet

- Reads while compaction runs, and reads from a cold cache (files not in memory).
- Power-loss-safe write throughput on a real SSD.
- Comparison with another engine on the same workload: Task 5.2.
