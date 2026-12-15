# minidb (working name)

A storage engine and vector database written in Rust from scratch, to learn how databases work under the hood.

- **Storage engine:** a log-structured merge-tree (LSM) key-value store with a write-ahead log, memtable, SSTables, compaction and bloom filters. This is the same basic design as RocksDB and LevelDB.
- **Vector index:** an HNSW approximate-nearest-neighbor index that is persisted through the storage engine, so it survives restarts and crashes.
- **Later:** a SQL layer and network server on top of the same engine.

## Quick start

```bash
cargo test            # run all tests
cargo run -p minidb-cli
```

```
> put name mihika
OK
> get name
mihika
> scan a z
name = mihika
(1 rows)
```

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
| Durability | WAL with CRC32 checksums, fsync on commit (configurable) | Crash recovery is the core of what makes it a database |
| SSTable format | Data blocks + index block + bloom filter + footer | Standard layout, easy to explain |
| Compaction | Simple leveled (L0 → L1) | Size-tiered vs leveled tradeoffs can come later |
| Vector index | HNSW, nodes stored in a `Vec` and referenced by index | Avoids borrow-checker fights with graph references |

---

## Winter break plan

Each milestone ends with passing tests and a tagged commit.

### M1 — In-memory KV + REPL (week 1) ✓ done
- `get`, `put`, `delete`, `scan(start, end)` over a `BTreeMap`
- Make `cargo test -p minidb-storage` pass (tests are in `crates/storage/tests/m1_basic.rs`)
- Learn Rust as you go: ownership, borrowing, `Option`, slices vs `Vec`

### M2 — Write-ahead log + crash recovery (week 2) ← **current**
- Append every write to `wal.log` as `[len][crc32][payload]`
- Replay the WAL on startup
- Handle a torn (half-written) last record
- Test: kill the process mid-write, restart, confirm no corrupted data
- Switch the API to return `Result` for I/O errors

### M3 — SSTables + flush (week 3)
- Freeze the memtable at a size limit and flush to an immutable sorted `.sst` file
- Read path: memtable → newest SSTable → oldest
- Tombstones for deletes
- MANIFEST file tracking live SSTables

### M4 — Compaction + bloom filters + benchmarks (week 4)
- Merge SSTables, dropping overwritten keys and old tombstones
- Bloom filter per SSTable to skip files on reads
- `criterion` benchmarks: write throughput, read latency (p50/p99), bloom filter effectiveness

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
│   │   └── tests/
│   └── cli/                # REPL binary
├── docs/
│   └── devlog.md
└── .github/workflows/ci.yml
```
