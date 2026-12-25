# minidb (working name)

A storage engine written in Rust from scratch, to learn how databases work under the hood.

minidb is a log-structured merge-tree (LSM) key-value store: the same basic design as LevelDB and RocksDB. It has a write-ahead log with crash recovery, a memtable, SSTables with bloom filters, a manifest, and leveled compaction on a background thread. Every part is tested against crashes or damage, not just the happy path, and it has been benchmarked side by side with RocksDB.

**Status:** the storage engine (milestones M1–M4) is done. Next is an HNSW vector index stored through the engine (M5), then a network server and a SQL layer.

- [Quick start](#quick-start)
- [Using it from Rust](#using-it-from-rust)
- [Architecture](#architecture): the write path, the read path, and what's on disk
- [Durability and recovery](#durability-and-recovery)
- [Key design decisions](#key-design-decisions)
- [Benchmarks](#benchmarks), including minidb vs RocksDB
- [How it's tested](#how-its-tested)
- [Known limitations](#known-limitations)
- [Plan](#winter-break-plan), [references](#references) and [repo layout](#repo-layout)

## Quick start

Needs Rust 1.89 or newer.

```bash
cargo test --all                      # every test, including 20 crash rounds (~1 min)
CRASH_ROUNDS=100 cargo test m2_crash  # a longer crash run
cargo run -p minidb-cli               # REPL, stores data in ./data
cargo bench -p minidb-storage         # benchmarks, ~2 min (results in docs/benchmarks.md)

# minidb vs RocksDB. The first build compiles RocksDB from C++ (~8 min).
cargo test  -p minidb-compare --features rocksdb  # checks the comparison is fair
cargo bench -p minidb-compare --features rocksdb  # runs it
```

The REPL knows `put <key> <value>`, `get <key>`, `del <key>`, `scan <start> <end>`, `len` and `exit`:

```text
minidb at data (replayed 0 log records)
> put name mihika
OK
> get name
mihika
> exit
```

Data is kept on disk, so `get name` still works after restarting the REPL.

## Using it from Rust

The engine is the `minidb-storage` crate. Keys and values are raw bytes, and every call that can touch the disk returns a `Result`.

```rust,no_run
use minidb_storage::{Db, Options, SyncMode};

fn main() -> minidb_storage::Result<()> {
    // Default options: every write is fsynced before `put` returns.
    let mut db = Db::open("data")?;

    db.put(b"apple", b"red")?;
    db.put(b"banana", b"yellow")?;
    db.delete(b"apple")?;
    assert_eq!(db.get(b"banana")?, Some(b"yellow".to_vec()));
    assert_eq!(db.get(b"apple")?, None);

    // A scan is half-open: `start <= key < end`, in key order.
    for entry in db.scan(b"a", b"z")? {
        let (key, value) = entry?;
        println!("{} = {}", String::from_utf8_lossy(&key), String::from_utf8_lossy(&value));
    }
    drop(db);

    // Faster writes that survive a process crash but not a power cut.
    let options = Options { sync: SyncMode::OsDecides, ..Options::default() };
    let db = Db::open_with("data", options)?;
    println!("replayed {} log records", db.recovery().records);
    Ok(())
}
```

A database directory can be open in only one `Db` at a time (a `LOCK` file enforces it, across processes too). To share one `Db` between threads, wrap it in an `RwLock`: reads take `&self`, writes take `&mut self`. Compaction runs on its own thread and doesn't need that lock.

---

## Architecture

```text
             put / delete                              get / scan
                   │                                        │
                   ▼                                        ▼
         ┌────────────────────┐                   ┌────────────────────┐
         │ 1. write-ahead log │  000007.log       │ memtable           │  newest
         │    (append, fsync) │                   ├────────────────────┤
         └─────────┬──────────┘                   │ level 0, newest    │
                   ▼                              │ table first        │
         ┌────────────────────┐                   │ (bloom filter,     │
         │ 2. memtable        │  BTreeMap         │  then one block)   │
         │    (sorted, RAM)   │                   ├────────────────────┤
         └─────────┬──────────┘                   │ level 1: the one   │
                   │ full (~4 MB): flush          │ table whose range  │  oldest
                   ▼                              │ holds the key      │
         ┌────────────────────┐                   └────────────────────┘
         │ level 0 SSTables   │  000012.sst ...     first match wins;
         │ (ranges overlap)   │                     a tombstone means "not found"
         └─────────┬──────────┘
                   │ 4 tables: background compaction
                   ▼
         ┌────────────────────┐
         │ level 1 SSTables   │  never overlap
         └────────────────────┘

   MANIFEST: append-only log of "added table N / removed tables X, Y" edits
```

### The write path

1. **Log.** `put` and `delete` append a checksummed record to the write-ahead log, and (by default) `fsync` it. Only then does anything change in memory, so a write that returned `Ok` can always be rebuilt from the log (`crates/storage/src/wal/record.rs`).
2. **Memtable.** The write goes into a sorted in-memory `BTreeMap`. A delete is stored as a *tombstone* (`None`), not removed, because older tables on disk may still hold the key and the tombstone has to hide them.
3. **Flush.** After about 4 MB (`Options::memtable_limit`), the memtable is written out as a sorted, immutable table (an SSTable) in level 0, a new log is started, the table is recorded in the manifest, and the old log is deleted. This happens inside the `put` that found the memtable full.
4. **Compaction.** When level 0 has 4 tables, a background thread merges all of them with the level 1 tables they overlap, keeps only the newest version of each key, drops tombstones, and swaps the result into level 1 in one manifest edit (`crates/storage/src/db/compaction.rs`).

### The read path

- **`get`** asks the memtable, then each level 0 table from newest to oldest, then the single level 1 table whose key range covers the key. The first answer wins; a tombstone means "not found" and stops the search. In each table the bloom filter is asked first, so most tables that don't hold the key cost no disk read at all; otherwise the in-memory index points at the one 4 KB block to read (`crates/storage/src/levels.rs`).
- **`scan`** is a k-way merge (`crates/storage/src/merge.rs`). Every source (the memtable, each level 0 table, and level 1 read as one chain) is already sorted, so a min-heap picks the smallest next key. When several sources hold the same key, the newest wins and the others are skipped; tombstones are dropped from the output. The result is a lazy iterator, so a scan of a million keys doesn't load them all.
- **Consistent snapshots.** A read takes a reference (`Arc`) to the current set of tables and lets go of the lock. Compaction never changes that set in place: it builds a new one and swaps it in. So a read sees all of the old tables or all of the new ones, never a mix, and never waits for a disk write (`crates/storage/src/db/shared.rs`).

### Files on disk

| File | What it is |
|---|---|
| `000007.log` | A write-ahead log. Only the newest is written to; older ones are waiting to be flushed or deleted. |
| `000012.sst` | Table 12. It only counts if the manifest lists it. |
| `MANIFEST` | Append-only log of edits: tables added, tables removed, which logs are already flushed. |
| `LOCK` | Held with an OS file lock while the database is open. |
| `*.sst.tmp` | A table that was never finished. Deleted on open. |

An SSTable is laid out like LevelDB's (`crates/storage/src/sst/mod.rs` has the byte-level format):

```text
┌──────────────┬─────┬──────────────┬──────────────┬─────────────┬────────┐
│ data block 0 │ ... │ data block n │ filter block │ index block │ footer │
└──────────────┴─────┴──────────────┴──────────────┴─────────────┴────────┘
```

Data blocks hold sorted entries, about 4 KB each. The index holds the last key and position of every block, and the filter block holds the bloom filter; both are loaded into memory on open. Every block has its own CRC32C checksum, so a read verifies exactly the bytes it loaded.

---

## Durability and recovery

When `put` returns `Ok`, the write survives a crash. `SyncMode` controls how far "survives" goes:

| Mode | Survives the process crashing | Survives power loss | Speed |
|---|---|---|---|
| `SyncMode::EveryWrite` (default) | Yes | Yes | Each write waits for the disk (`fsync`), ~10 K writes/s here |
| `SyncMode::OsDecides` | Yes | No: the last few seconds can be lost | ~100× faster |

**The log.** On open, the logs that haven't been flushed are replayed to rebuild the memtable. A crash mid-write can leave a partial record at the very end of the log; replay cuts it off and reports it in `db.recovery()`. Damage anywhere else is reported as `Error::Corruption` and the database refuses to open, rather than silently dropping the valid records that come after it.

**Flushes.** A table gets its real name only after it has been fsynced, and it counts only once the manifest lists it. The old log is deleted only after that. A crash at any step leaves either the old log (replayed again) or the finished table, never neither.

**The manifest.** Each edit has one checksum, so it applies completely or not at all; that is what lets compaction swap several tables at once. Files are created before the edit that mentions them and deleted after the edit that makes them unnecessary, so a crash can only leave *extra* files, and open deletes any table the manifest doesn't list. If a listed table is missing, or the manifest seems to have lost an edit whose log is already gone, the database refuses to open.

**Compaction.** A failed compaction is reported by the next write, or by `db.wait_for_compaction()`. If writes come faster than compaction can merge, a flush waits once level 0 has 8 tables. Closing the database abandons a merge that is still running, and the next open starts it again.

**Bloom filters.** Tables written before filters existed (format version 1) are still read, just without skipping, and get a filter when compaction rewrites them.

---

## Key design decisions

The reasoning behind each of these, and the alternatives, is in [docs/devlog.md](docs/devlog.md).

| Decision | Choice | Why |
|---|---|---|
| Storage structure | LSM tree | Fast writes, simpler to get right than a B-tree, and each part (WAL, flush, compaction) teaches something separate |
| Keys and values | Raw bytes | Callers (vector index, SQL layer) can encode whatever they need |
| Memtable | `BTreeMap` | Get it working before making it fast; a skiplist only pays off with concurrent writers |
| Durability | WAL with CRC32C checksums, `fsync` on every write by default | Crash recovery is the core of what makes it a database; `OsDecides` is opt-in |
| WAL records | Sequence number on every record | Gives writes a total order; needed later for snapshots and transactions |
| Size limits | Keys ≤ 64 KB, values ≤ 16 MB | Replay loads each record into memory, so records must be bounded |
| Torn tail vs corruption | Cut a bad record only if it is the last thing in the log | Never silently drop valid records that come after damage |
| Concurrency guard | `LOCK` file with an OS file lock | Released automatically if the process dies, so a crash never leaves a stale lock |
| SSTable format | Data blocks + bloom filter + index block + footer, a checksum per block | Standard layout; one block read per lookup |
| Live tables | Append-only `MANIFEST`, one checksum per edit | Several tables can be swapped atomically; a crash can only leave extra files |
| Compaction | Leveled, two levels (L0 → L1), 4 level 0 tables trigger it | Bounds how many tables a read asks; with only two levels every tombstone can be dropped |
| Compaction thread | One background thread; reads use `Arc` snapshots of the table set | Writes don't wait for merges, and reads never see a half-swapped set |
| Bloom filter | 10 bits per key, 7 probes, double hashing from one 64-bit hash | ~0.8% false positives for 1.25 bytes per key; the hash is written by hand because it is part of the file format |
| Vector index (M5) | HNSW, nodes stored in a `Vec` and referenced by index | Avoids borrow-checker fights with graph references |

---

## Benchmarks

16-byte keys and 100-byte values (the `db_bench` defaults), one thread, 250,000 keys for reads, data in the OS page cache. Full tables, machine specs and percentiles are in [docs/benchmarks.md](docs/benchmarks.md); these are the headline numbers from the side-by-side run against RocksDB 11.8, set to minidb's memtable size, block size, bloom filter and compaction trigger, with compression off. Each range is three runs on a noisy 2-vCPU cloud VM.

| | minidb | RocksDB |
|---|---|---|
| Random writes, no `fsync` | 0.85–0.95 M/s | 0.61–0.63 M/s |
| Writes with `fsync` each | 9.4–10.0 K/s | 9.4–9.7 K/s |
| Slowest single `put` | 15–24 ms | 1.3–4.1 ms |
| `get`, present key (p50) | 1.8–2.1 µs | 2.3–2.5 µs |
| `get`, absent key (p50) | 0.4 µs | 0.7 µs |
| Full scan, 250,000 keys | 52–72 ms | 28–40 ms |

What they say:

- **minidb takes writes faster, RocksDB has the better worst case.** minidb flushes inside the `put` that finds the memtable full, so about one write in 36,000 waits for a 4 MB table to be written. RocksDB switches to a fresh memtable and flushes the full one on a background thread.
- **With `fsync` on every write, the engine doesn't matter.** Both spend ~100 µs per write waiting for the disk. Going faster needs fewer `fsync`s (group commit), not a faster engine.
- **Point reads are close.** Both read one block per lookup. Absent keys are cheap in both because the bloom filter rejects ~99% of tables without reading anything.
- **RocksDB scans 1.5–2.6× faster.** minidb's scan copies every key and value into new `Vec`s, where RocksDB lends out slices of blocks already in memory.
- **What this doesn't show:** many threads, data much larger than memory, and compression, which is where RocksDB's design pays off.

---

## How it's tested

`cargo test --all` runs everything below, and CI runs it with `cargo fmt` and `cargo clippy -D warnings` on every push. Most tests inject a crash or damage rather than only checking that things work.

| What | Test | How |
|---|---|---|
| Crash safety | `crates/storage/tests/m2_crash.rs` | A child process writes as fast as it can and is killed with SIGKILL at a different moment each round. After reopening, every write it reported as done must be there with the right value. |
| Damaged logs | `crates/storage/tests/m2_recovery.rs` | Cuts the log at every byte, garbles and zero-pads the last record, corrupts the middle; checks each case is cut off or refused, as it should be. |
| Crash at every step | `crates/storage/src/db.rs` (flush), `crates/storage/src/db/compaction/tests.rs` (compaction) | Stops a flush or compaction between each of its steps (table written, renamed, manifest updated, ...), reopens, and checks nothing was lost and no leftover survives. |
| Correctness | `crates/storage/tests/m3_random.rs`, `crates/storage/src/db/compaction/tests.rs` | Random puts, deletes, gets and scans run against the engine and a plain `BTreeMap` with a tiny memtable, so there are many flushes and compactions. Results must always match; proptest shrinks any failure to a minimal case. |
| Manifest | `crates/storage/tests/m4_manifest.rs` | Tables the manifest doesn't list are ignored and deleted; a missing listed table refuses to open. |
| Compaction | `crates/storage/tests/m4_compaction.rs` | Disk usage drops after an overwrite-heavy workload and stays bounded however much is overwritten. |
| Concurrency | `crates/storage/tests/m4_background.rs` | Readers and writers on several threads while compactions run; closing with a compaction in progress. |
| SSTables and bloom filters | `crates/storage/src/sst/tests.rs`, `crates/storage/src/sst/bloom.rs` | Every corrupted byte is detected; old-format tables still open; false-positive rate measured against the 0.82% target; the hash is pinned so old filters keep working. |
| Benchmarks measure the right thing | `crates/storage/tests/m5_bench_support.rs`, `crates/compare/tests/same_workload.rs` | Absent keys really are absent but inside every table's range; both engines give the same answers and RocksDB really has the settings asked for. |
| This README | `crates/storage/tests/m5_readme.rs` and a doctest | The Rust example above compiles, and every file and crate the README names exists. |

The crash test covers process crashes, not power loss. Testing power loss needs a VM or a fault-injecting filesystem.

## Known limitations

- **Flush blocks a write.** The `put` that fills the memtable writes the whole table (15–24 ms). Fix: a second, immutable memtable and a flush thread.
- **Scans allocate.** Every entry is copied into two new `Vec`s. Fix: an iterator that lends out `&[u8]` slices.
- **Every table keeps a file open.** Fine for hundreds of tables, not for hundreds of thousands. Fix: a cache of open files.
- **Two levels only.** Level 1 grows without limit, so a compaction can rewrite a lot of it. More levels would bound that, at the cost of keeping tombstones until they reach the last level.
- **One writer at a time,** and no block cache, compression, snapshots or transactions yet.

---

## Winter break plan

Each milestone ends with passing tests and a tagged commit.

### M1 — In-memory KV + REPL (week 1) ✓ done
- `get`, `put`, `delete`, `scan(start, end)` over a `BTreeMap`
- Make `cargo test -p minidb-storage` pass (tests are in `crates/storage/tests/m1_basic.rs`)
- Learn Rust as you go: ownership, borrowing, `Option`, slices vs `Vec`

### M2 — Write-ahead log + crash recovery (week 2) ✓ done
- ✓ Error type, `Db::open(path)`, `Result` everywhere, size limits (64 KB keys, 16 MB values)
- ✓ Record format: `[crc32c][length][seq][type][key len][key][value len][value]`, little-endian (see `crates/storage/src/wal/record.rs`)
- ✓ Every write is appended to the log before it's applied, with a configurable sync mode
- ✓ Replay on open, cutting off a torn last record; corruption mid-log refuses to open
- ✓ Crash test: a child process is killed with SIGKILL mid-write, repeatedly, and every acknowledged write must survive
- ✓ A `LOCK` file stops two processes from opening the same database

### M3 — SSTables + flush (week 3) ✓ done
- ✓ Tombstones, so deletes survive a flush
- ✓ SSTable writer and reader: ~4 KB checksummed data blocks, block index, footer; one block read per lookup (see `crates/storage/src/sst/mod.rs`)
- ✓ Flush at ~4 MB, with a crash injected at each step
- ✓ Merged reads: memtable then newest table first; `scan` is a k-way merge, checked against a `BTreeMap` with random operations

### M4 — Compaction + bloom filters + benchmarks (week 4) ✓ done
- ✓ MANIFEST file tracking live SSTables, replayed on open; leftovers from a crash are deleted (see `crates/storage/src/manifest.rs`)
- ✓ Merge SSTables, dropping overwritten keys and old tombstones (see `crates/storage/src/db/compaction.rs`)
- ✓ Run compaction on a background thread, so writes don't wait for it (see `crates/storage/src/db/shared.rs`)
- ✓ Bloom filter per SSTable (10 bits per key), so lookups skip tables that don't hold the key (see `crates/storage/src/sst/bloom.rs`)
- ✓ `criterion` benchmarks: write throughput, read latency (p50/p99), scans; results and machine specs in `docs/benchmarks.md`
- ✓ Same workload against RocksDB, side by side, with explanations; results in `docs/benchmarks.md` (see `crates/compare`)
- ✓ README write-up: architecture, decisions, benchmarks, how to run everything

### M5 — Vector index (week 5) ← **next**, waiting for design sign-off
- HNSW in memory: insert, k-nearest-neighbor search
- Persist vectors and graph through the storage engine
- Benchmark recall@10 and latency vs brute force

### Spring
- Async TCP server (`tokio`), Redis RESP subset so `redis-cli` works
- SQL layer: lexer, recursive-descent parser, catalog, executor
- Secondary indexes, `EXPLAIN`

If time runs short, cut M5 before rushing M2. A solid engine with real crash tests is worth more than a shaky one with extra features.

---

## References

- *Database Internals* by Alex Petrov — LSM trees and B-trees
- CMU 15-445 (Intro to Database Systems) lectures
- **mini-lsm** (Rust LSM tutorial) — to check designs against, not to copy
- LevelDB's `doc/impl.md` and `table_format.md`
- Malkov & Yashunin, *Efficient and robust approximate nearest neighbor search using HNSW graphs* (the HNSW paper)

## Repo layout

```text
minidb/
├── Cargo.toml              # workspace
├── crates/
│   ├── storage/            # the engine (M1–M4)
│   │   ├── src/
│   │   │   ├── db.rs       # Db: open, put, get, delete, scan, flush
│   │   │   ├── db/         # compaction thread and shared state
│   │   │   ├── wal/        # write-ahead log and record format
│   │   │   ├── sst/        # SSTable writer, reader, bloom filter
│   │   │   ├── manifest.rs # the log of live tables
│   │   │   ├── levels.rs   # level 0 and level 1, get across tables
│   │   │   └── merge.rs    # k-way merge for scan and compaction
│   │   ├── tests/          # integration, crash and random tests
│   │   └── benches/        # criterion + latency benchmarks
│   ├── cli/                # REPL binary
│   └── compare/            # the same benchmarks against RocksDB
├── docs/
│   ├── devlog.md           # every decision, newest last
│   └── benchmarks.md       # full results and machine specs
└── .github/workflows/ci.yml
```
