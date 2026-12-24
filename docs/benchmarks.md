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

A shared cloud VM is noisy: neighbours use the same CPUs and disk. Expect a few percent of variation between runs, and more in the slowest 0.1% of operations. A laptop will give different absolute numbers; compare minidb against other engines on the *same* machine (see "minidb vs RocksDB" below), not against these.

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
- Several writer threads at once (where RocksDB's group commit would matter).

---

# minidb vs RocksDB (Task 5.2)

The same workload, run against minidb and RocksDB in the same program, on the same machine, one after the other.

```bash
cargo bench -p minidb-compare --features rocksdb --bench compare          # criterion, ~3 min
cargo bench -p minidb-compare --features rocksdb --bench compare_latency  # percentiles, ~1 min
cargo test  -p minidb-compare --features rocksdb                          # checks the comparison is fair
```

The first build compiles RocksDB from C++ source and takes about 8 minutes (2 cores). That's why it's behind the `rocksdb` feature: `cargo test --all` builds `minidb-compare` without it.

## How it's set up

The benchmarks are written once, against a small `Engine` trait (`crates/compare/src/lib.rs`), and run for each engine. Keys, values, shuffles and percentiles come from the 5.1 helpers (`crates/storage/benches/common`), so the workload is exactly the one above.

RocksDB 11.8.1 (Rust crate `rocksdb` 0.25.0), set to minidb's values wherever minidb has an equivalent (`crates/compare/src/rocks.rs`):

| Setting | minidb | RocksDB here | RocksDB default |
|---|---|---|---|
| Memtable size before a flush | 4 MB | 4 MB (`write_buffer_size`) | 64 MB |
| Compression | none | none | Snappy |
| Bloom filter | 10 bits/key, one per table | 10 bits/key, one per table | none |
| Data block size | 4 KB | 4 KB | 4 KB |
| Level 0 tables before compaction | 4 | 4 | 4 |
| Size of compaction output tables | ~4 MB | 4 MB (`target_file_size_base`) | 64 MB |
| Write-ahead log | on, `write()` per put | on, `write()` per put | on |
| `fsync` per write | `EveryWrite` / `OsDecides` | `sync = true` / `false` | `false` |
| Index and filter | in memory | in memory | in memory |

`tests/same_workload.rs` reads these back from the `OPTIONS` file RocksDB writes, checks that both engines return identical answers to the workload, and checks that an unflushed write survives a reopen in both (so RocksDB's log really is on).

Differences that are left, because minidb has no equivalent setting:

- **Block cache.** RocksDB keeps recently read blocks in its own 32 MB cache, which holds this whole data set. minidb reads every block from the OS page cache with a system call and checks its checksum each time. `rocksdb-nocache` is RocksDB with the cache off, to see how much it matters.
- **Background flush.** RocksDB can hold 2 memtables (`max_write_buffer_number`): a full one is flushed by a background thread while a new one takes writes. minidb flushes inside the `put` that finds the memtable full.
- **Memtable.** A skiplist that is safe for concurrent writers, against minidb's `BTreeMap`.
- **Levels.** RocksDB has 7 levels and, by default since 8.4 (`level_compaction_dynamic_level_bytes`), compacts straight into the last one while the data is small. After loading, its data was in 7 tables in level 6 and none in level 0; minidb's was in 2 level 0 tables and 4 level 1 tables. So a RocksDB lookup checks one table, a minidb lookup up to three.
- **Checksums.** XXH3 against minidb's CRC32C. Both are a small part of a lookup.
- **Write stalls.** RocksDB slows writes at 20 level 0 tables and stops them at 36; minidb waits at 8. Neither was reached here.

## Machine

Recorded 2026-12-24 on branch `auto/task-5.2-rocksdb-comparison`. A different VM from the 5.1 run above, so compare the two engines with each other, not with the 5.1 tables.

| | |
|---|---|
| CPU | Intel Xeon @ 2.30 GHz, 2 vCPUs, KVM virtual machine |
| Caches | L2 4 MB, L3 shared with other tenants |
| Memory | 8 GB |
| Disk | Virtual disk, ext4. Not a RAM disk. |
| OS | Linux 6.18 |
| Rust | 1.97.0, `bench` profile; RocksDB built by the crate's build script, optimized |

This VM was noisy: the same benchmark changed by up to 2× between runs (minidb's `get_absent` went from 467 ns to 956 ns and back to 611 ns). Each number below is the range of the means over three full runs. Only differences that held in **every** run are treated as real.

## Throughput (criterion, `compare.rs`)

| Benchmark | minidb | RocksDB | RocksDB, no block cache |
|---|---|---|---|
| `write/sequential` (100,000 puts) | 79–84 ms (1.20–1.27 M/s) | 106–118 ms (0.85–0.94 M/s) | |
| `write/random` (100,000 puts) | 105–118 ms (0.85–0.95 M/s) | 158–165 ms (0.61–0.63 M/s) | |
| `write/fsync_every_write` (1,000 puts) | 100–107 ms (9.4–10.0 K/s) | 103–106 ms (9.4–9.7 K/s) | |
| `read/get_present` | 1.9–2.2 µs | 2.5–3.9 µs | 2.9–4.1 µs |
| `read/get_absent` | 0.47–0.96 µs | 0.87–1.16 µs | 0.81–1.49 µs |
| `scan/100_keys` | 31–50 µs | 18–30 µs | 19–34 µs |
| `scan/all_keys` (250,000 keys) | 52–72 ms | 28–40 ms | 34–43 ms |

## Latency (`compare_latency.rs`)

Three runs; the range shows the spread.

| Operation | p50 | p90 | p99 | p99.9 | max |
|---|---|---|---|---|---|
| minidb `put` (500,000, random order) | 0.6–0.7 µs | 1.0–1.2 µs | 2.3–2.8 µs | 25–28 µs | 15–24 ms |
| RocksDB `put` | 1.4–1.9 µs | 2.2–3.3 µs | 4.1–6.7 µs | 25–47 µs | 1.3–4.1 ms |
| minidb `get`, present | 1.8–2.1 µs | 2.3–2.9 µs | 3.4–4.3 µs | 40–44 µs | 0.06–0.25 ms |
| RocksDB `get`, present | 2.3–2.5 µs | 3.1–3.4 µs | 4.3–4.5 µs | 26–29 µs | 0.06–1.7 ms |
| RocksDB no cache `get`, present | 2.6–4.1 µs | 3.2–4.9 µs | 4.3–6.4 µs | 34–49 µs | 0.08–0.31 ms |
| minidb `get`, absent | 0.4 µs | 0.5–0.6 µs | 2.7–2.8 µs | 4.4–4.8 µs | 0.05–0.23 ms |
| RocksDB `get`, absent | 0.7 µs | 0.9–1.0 µs | 2.5–2.9 µs | 6–19 µs | 0.05–0.38 ms |
| RocksDB no cache `get`, absent | 0.7–1.1 µs | 0.9–1.5 µs | 2.7–4.4 µs | 15–33 µs | 0.04–0.12 ms |

Puts of 1 ms or more: minidb 13–15 per run (one per flush), RocksDB 1–2. All 500,000 puts together: minidb 0.54–0.63 s, RocksDB 0.82–1.06 s.

## What the numbers say

Explanations marked *guess* haven't been profiled. They are the most likely reason given how each engine works, and the thing to check first with a profiler (`perf record`, or `cargo flamegraph`).

- **minidb takes writes faster, RocksDB has the better worst case.** minidb's throughput was 1.35–1.6× RocksDB's in every run, sequential and random. But minidb's slowest put was 15–24 ms against RocksDB's 1.3–4.1 ms, and minidb had 13–15 puts over 1 ms against RocksDB's 1–2. This is the background flush: when RocksDB's memtable fills up it becomes read-only, a new one takes the writes, and a background thread writes the table. minidb writes the 4 MB table inside the `put` that found the memtable full, which is exactly the cost 5.1 predicted. The fix is the same in minidb: a second, immutable memtable and a flush thread.
- **Why RocksDB's ordinary put is slower** (*guess*). Each RocksDB put does more general-purpose work than minidb's (append to log, insert into `BTreeMap`): it wraps the write in a batch, goes through the write-group protocol that lets many threads share one log write, and inserts into a skiplist built for concurrent writers, all behind a C function call from Rust. With one writing thread, that machinery costs time and buys nothing. With many threads, it's what lets RocksDB combine their writes into one `fsync`; this benchmark doesn't test that.
- **With `fsync` on every write, they are the same.** 9.4–10 K writes/s for both: each write waits ~100 µs for the disk, and the engine's own ~1 µs disappears in that. Speeding this up means doing fewer `fsync`s (group commit across threads), not a faster engine.
- **Point reads are close; minidb was as fast or faster in every run.** Present keys 1.8–2.1 µs (minidb) against 2.3–2.5 µs (RocksDB) at p50. Both read one data block per lookup from memory. RocksDB's block cache helps a little: against `rocksdb-nocache` it was faster at p50 in all three latency runs (by 0.1–1.8 µs), but in only two of the three criterion runs. With the cache off, RocksDB is slower than minidb, though both now read from the OS page cache.
- **Absent keys look cheaper in minidb, even though it checks more tables** (*guess*). This held in all three latency runs (p50 0.4 against 0.7 µs) and two of the three criterion runs, so it's likely but less certain than the rest. minidb asks the memtable and 3 bloom filters (2 in level 0, one in level 1) and RocksDB asks its memtable and 1 filter (level 6 only). If RocksDB really is slower here, the difference is fixed work per `get` rather than filters: RocksDB takes a reference to the current set of tables and memtables, builds an internal lookup key, and searches a skiplist where minidb searches a `BTreeMap`. Absent lookups read no block in either engine, which is why turning RocksDB's cache off changes them little: both keep every table's index and filter in memory.
- **RocksDB scans 1.5–2.6× as fast.** Full scans took 28–40 ms against 52–72 ms, and short scans 18–30 µs against 31–50 µs, in every run. Two likely reasons (*guess*): minidb's `scan` returns every entry as two new `Vec`s, so it allocates and copies twice per entry, while RocksDB lends out slices of the block it already has in memory; and RocksDB's data sits in one level, so it merges the memtable with one sorted run, where minidb merges four sources. The first is something to fix in minidb: an iterator that lends out slices (`&[u8]`) instead of returning owned copies.
- **minidb's p99.9 for present keys is higher** (40–44 µs against 26–29 µs). Not explained yet; it was the same in all three runs, so it's worth a look with a profiler.
- **What this doesn't show.** One writer thread, a small data set that fits in memory, and no compression. RocksDB is built for many threads, data sets much larger than memory, and compressed tables, where its block cache, write groups and more levels matter. On this workload minidb holds up well; on those it would not.
