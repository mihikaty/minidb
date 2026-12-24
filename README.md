# minidb (working name)

A storage engine and vector database written in Rust from scratch, to learn how databases work under the hood.

- **Storage engine:** a log-structured merge-tree (LSM) key-value store with a write-ahead log, memtable, SSTables, compaction and bloom filters. This is the same basic design as RocksDB and LevelDB.
- **Vector index:** an HNSW approximate-nearest-neighbor index that is persisted through the storage engine, so it survives restarts and crashes.
- **Later:** a SQL layer and network server on top of the same engine.

## Quick start

```bash
cargo test                          # all tests, including 20 crash rounds
CRASH_ROUNDS=100 cargo test m2_crash  # a longer crash run
cargo run -p minidb-cli             # REPL, stores data in ./data
cargo bench -p minidb-storage       # benchmarks, ~2 min (results in docs/benchmarks.md)
cargo bench -p minidb-compare --features rocksdb  # minidb vs RocksDB; first build compiles RocksDB (~8 min)
```

```
minidb at data (replayed 0 log records)
> put name mihika
OK
> get name
mihika
> exit
```

Data is kept on disk, so `get name` still works after restarting the REPL.

## Durability

Every `put` and `delete` is appended to the write-ahead log (`000001.log`, numbered up with each flush) before it changes anything in memory. When `put` returns `Ok`, the write survives a crash.

`SyncMode` controls how far "survives" goes:

| Mode | Survives the process crashing | Survives power loss | Speed |
|---|---|---|---|
| `SyncMode::EveryWrite` (default) | Yes | Yes | Each write waits for the disk (`fsync`) |
| `SyncMode::OsDecides` | Yes | No: the last few seconds can be lost | Much faster |

```rust
let db = Db::open_with("data", Options { sync: SyncMode::OsDecides, ..Options::default() })?;
```

On open, the log is replayed to rebuild the in-memory table. A crash mid-write can leave a partial record at the end of the log; replay cuts it off and reports it in `db.recovery()`. Damage anywhere else in the log is reported as `Error::Corruption` and the database refuses to open, rather than silently dropping data.

### Flushing

After about 4 MB of writes (`Options::memtable_limit`), the memtable is written out as a sorted table (`000001.sst`), a new log is started, the table is recorded in the manifest, and the old log is deleted. A table gets its real name only after it has been fsynced.

### The manifest

`MANIFEST` is an append-only log of edits: "added table 5", "removed tables 1 and 2", "logs up to 7 are flushed". Replaying it on open gives the set of live tables. Each edit has one checksum, so it applies completely or not at all; that is what lets compaction swap several tables at once.

Files are created before the edit that mentions them and deleted after the edit that makes them unnecessary. So a crash can only leave extra files, and open deletes any table the manifest doesn't list. If a listed table is missing, or the manifest seems to have lost an edit whose log is already gone, the database refuses to open. It also refuses if the whole `MANIFEST` is missing from a database that has been compacted.

### Compaction

Flushed tables land in level 0, where their key ranges overlap. When there are four of them, they are merged with the level 1 tables they overlap, and the result goes to level 1. Only the newest version of each key is kept, and tombstones are dropped. Level 1 tables never overlap, so at most one of them can hold a given key.

`get` checks the memtable, then level 0 from newest to oldest, then one table in level 1. `scan` merges all of them and returns an iterator.

Compaction runs on its own thread. Reads and writes carry on while it merges, and it only makes a flush wait briefly at the end, while it swaps the tables. Every read takes a snapshot of the set of tables, so it sees all of the old ones or all of the new ones. If writes come faster than compaction can merge, a flush waits once level 0 has eight tables.

A failed compaction is reported by the next write, or by `db.wait_for_compaction()`. Closing the database abandons a merge that is still running, and the next open starts it again.

To share one database between threads, wrap it in an `RwLock`: reads take `&self`, writes take `&mut self`. Every table still holds a file open.

### Bloom filters

Every table stores a bloom filter of its keys (10 bits per key, 7 hash probes), and keeps it in memory while open. `get` asks the filter before the block index: if the filter says the key isn't there, the table is skipped without reading anything. About 0.8% of lookups for absent keys get a "maybe" and read a block for nothing; the tests measure 0.82–0.85%. Tables written before filters existed (format version 1) are still read, just without skipping, and each one gets a filter when compaction rewrites it.

**How this is tested:** `tests/m2_crash.rs` starts a separate process that writes as fast as it can, kills it with SIGKILL at a different moment each round, reopens the database and checks that every write the process reported as done is present with the right value. `tests/m2_recovery.rs` cuts the log at every possible byte, garbles the last record, pads it with zeros and corrupts the middle, and checks each case. The crash test covers process crashes, not power loss; testing power loss needs a VM or a fault-injecting filesystem.

---

## Architecture

```
            ┌──────────────────────────────┐
  client →  │  REPL / (later) TCP server    │
            └──────────────┬───────────────┘
                           │
        ┌──────────────────┴──────────────────┐
        │                                     │
┌───────▼────────┐                 ┌──────────▼─────────┐
│ Vector index   │                 │ (later) SQL layer  │
│ HNSW graph     │                 │ parser → planner → │
│ insert / knn   │                 │ executor, catalog  │
└───────┬────────┘                 └──────────┬─────────┘
        │       get / put / delete / scan     │
        └──────────────────┬──────────────────┘
            ┌──────────────▼───────────────┐
            │  Storage engine (LSM)         │
            │  write: WAL → memtable        │
            │  flush: memtable → SSTable    │
            │  read:  memtable → SSTables   │
            │         (bloom filter check)  │
            │  background compaction        │
            └──────────────┬───────────────┘
                           │
               files on disk (wal.log, *.sst, MANIFEST)
```

### Key design decisions

| Decision | Choice | Why |
|---|---|---|
| Storage structure | LSM tree | Simpler to get right than a B-tree, fast writes, and each part (WAL, flush, compaction) teaches something separate |
| Keys and values | Raw bytes | Callers (vector index, SQL layer) can encode whatever they need |
| Memtable | `BTreeMap` first, skiplist later | Get it working before making it fast |
| Durability | WAL with CRC32C checksums, fsync on commit (configurable) | Crash recovery is the core of what makes it a database |
| WAL records | Sequence number on every record | Gives writes a total order; needed later for snapshots and transactions |
| Size limits | Keys ≤ 64 KB, values ≤ 16 MB | Replay loads each record into memory, so records must be bounded |
| Sync default | `fsync` on every write | Safe unless told otherwise; `OsDecides` is opt-in |
| Torn tail vs corruption | Cut a bad record only if it is the last thing in the log | Never silently drop valid records that come after damage |
| Concurrency guard | `LOCK` file with an OS file lock | Released automatically if the process dies, so a crash never leaves a stale lock |
| SSTable format | Data blocks + bloom filter + index block + footer | Standard layout, easy to explain |
| Bloom filter | 10 bits per key, double hashing from one 64-bit hash | ~0.8% false positives for 1.25 bytes per key; the hash is written by hand because it is part of the file format |
| Compaction | Simple leveled (L0 → L1) | Size-tiered vs leveled tradeoffs can come later |
| Vector index | HNSW, nodes stored in a `Vec` and referenced by index | Avoids borrow-checker fights with graph references |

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
- ✓ Every write is appended to `wal.log` before it's applied, with a configurable sync mode
- ✓ Replay on open, cutting off a torn last record; corruption mid-log refuses to open
- ✓ Crash test: a child process is killed with SIGKILL mid-write, repeatedly, and every acknowledged write must survive
- ✓ A `LOCK` file stops two processes from opening the same database

### M3 — SSTables + flush (week 3) ✓ done
- ✓ Tombstones, so deletes survive a flush
- ✓ SSTable writer and reader: ~4 KB checksummed data blocks, block index, footer; one block read per lookup (see `crates/storage/src/sst/mod.rs`)
- ✓ Flush at ~4 MB, with a crash injected at each step
- ✓ Merged reads: memtable then newest table first; `scan` is a k-way merge, checked against a `BTreeMap` with random operations

### M4 — Compaction + bloom filters + benchmarks (week 4) ← **current**
- ✓ MANIFEST file tracking live SSTables, replayed on open; leftovers from a crash are deleted (see `crates/storage/src/manifest.rs`)
- ✓ Merge SSTables, dropping overwritten keys and old tombstones (see `crates/storage/src/db/compaction.rs`)
- ✓ Run compaction on a background thread, so writes don't wait for it (see `crates/storage/src/db/shared.rs`)
- ✓ Bloom filter per SSTable (10 bits per key), so lookups skip tables that don't hold the key (see `crates/storage/src/sst/bloom.rs`)
- ✓ `criterion` benchmarks: write throughput, read latency (p50/p99), scans; results and machine specs in `docs/benchmarks.md`
- ✓ Same workload against RocksDB, side by side, with explanations; results in `docs/benchmarks.md` (see `crates/compare`)
- README write-up: architecture, decisions, benchmarks, how to run everything

### M5 — Vector index (week 5)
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

```
minidb/
├── Cargo.toml              # workspace
├── crates/
│   ├── storage/            # the engine (M1–M4)
│   │   ├── src/
│   │   ├── tests/
│   │   └── benches/        # criterion + latency benchmarks
│   ├── cli/                # REPL binary
│   └── compare/            # the same benchmarks against RocksDB (Task 5.2)
├── docs/
│   ├── devlog.md
│   └── benchmarks.md
└── .github/workflows/ci.yml
```
