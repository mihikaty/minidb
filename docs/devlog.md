# Dev log

Short notes as I go: what I built, what broke, what I learned. These become the blog post and the interview stories later.

## Template

### YYYY-MM-DD
- **Did:**
- **Broke / stuck on:**
- **Learned:**
- **Next:**

---

### 2026-12-14
- **Did:** Task 1. `put`, `get`, `delete` and `scan` on the in-memory `BTreeMap` memtable. All 11 tests pass; clippy and fmt clean.
- **Decisions:**
  - Keys and values are raw bytes, so the vector index and SQL layer can encode whatever they need.
  - `get` returns an owned `Vec<u8>`, not a reference, because values will come from disk files in Task 3.
  - `scan` is half-open (`start <= key < end`) and returns an empty list when `start >= end` instead of panicking.
  - `scan` returns a `Vec` for now. It becomes an iterator in Task 3 for the k-way merge.
  - `delete` really removes the key for now. It becomes a tombstone write in Task 3.
- **Learned:**
- **Next:** Task 2, the write-ahead log. Decide the record format first.

### 2026-12-15
- **Did:** Task 2.1 and 2.2. Error type, `Db::open(path)`, `Result` on every method, size limits, and the WAL record encoder/decoder. 28 tests pass.
- **Decisions:**
  - Record format: `[crc32c][length][seq][type][key len][key][value len][value]`, little-endian. The checksum covers the length field too.
  - Sequence number on every record (8 bytes), for snapshots and transactions later.
  - Keys ≤ 64 KB, values ≤ 16 MB. Checked before anything changes.
  - CRC32C (same as RocksDB/LevelDB), via the `crc32c` crate.
  - The decoder reports three outcomes: a record, "incomplete" (ran out of bytes), or corruption. Whether incomplete means a torn write is decided by replay, based on position in the file.
  - Error type written by hand (no `thiserror`) to learn the pieces.
- **Learned:**
- **Next:** 2.3, appending to the log file and the fsync setting.

### 2026-12-16
- **Did:** Task 2.3–2.5. Writes go to `wal.log` before memory, replay on open, torn-tail handling, LOCK file, crash test. 42 tests pass; 100 crash rounds pass.
- **Decisions:**
  - `SyncMode::EveryWrite` (fsync per write) is the default; `OsDecides` is opt-in. A killed process loses nothing in either mode; only power loss separates them.
  - Write path: encode, append, (fsync), then memtable. If the append fails, memory is untouched and the sequence number isn't used.
  - A failed write or fsync "poisons" the log: every later write is refused until reopen. After a failed fsync the OS may have dropped the data, so retrying could lie.
  - On a failed write, the file is cut back to the last complete record so the next write can't land after garbage.
  - Replay cuts off: a record the file ends partway through, a last record that fails its checksum, or a run of zero bytes at the end. Anything else is corruption and the database refuses to open.
  - An incomplete record with a valid record after it is corruption (a damaged length field), not a torn write. Caught by `bad_length_in_the_middle_refuses_to_open`.
  - Sequence numbers must strictly increase during replay.
  - Syncing the directory after creating `wal.log`, so the file itself survives a power cut.
  - `LOCK` file with `File::try_lock` (Rust 1.89+). The OS releases it if the process dies.
- **Bug found by the crash test:** my first version of the test treated the write in flight at the kill as "unexpected" in later rounds. It's allowed to be there, and once a reopen sees it, it has to stay. The test was wrong, not the engine.
- **Observed:** 0 torn records in 100 SIGKILL rounds. A small `write()` to a file is effectively all-or-nothing when only the process dies; torn records come from power loss or the OS crashing. That's why `m2_recovery.rs` also cuts the log at every byte by hand.
- **Learned:**
- **Next:** Task 3, SSTables. Start with tombstones in the memtable.

### 2026-12-17
- **Did:** Task 3.1–3.3. Tombstones in the memtable, SSTable writer and reader. Fixed a new clippy lint in the crash test.
- **Decisions:**
  - The memtable stores `Option<Vec<u8>>`; `None` is a tombstone. A table lookup returns three answers: not here, deleted, or a value.
  - Entries are never split across blocks. A block closes before passing 4 KB.
  - CRC32C on each data block, the index and the footer, so a read verifies only what it loads.
  - The index stores each block's last key, so binary search finds the only candidate block.
  - Tables are written to `.sst.tmp`, fsynced, renamed, then the directory is synced.
  - The footer stores the newest sequence number, so numbering survives deleting the log.
  - Positional reads, so concurrent `get`s don't share a file cursor.
- **Learned:**
- **Next:** 3.4, flush: numbered WAL files, size trigger, crash injection at each step. Then 3.5, merged reads, where `len` becomes `Result<usize>` and `scan` an iterator.

### 2026-12-17 (flush and merged reads)
- **Did:** Task 3.4 and 3.5. Flush, numbered logs, reads merged across the memtable and tables, random test against a `BTreeMap`. Task 3 is done.
- **Decisions:**
  - Flush is synchronous and runs before the write that follows a full memtable, so a failed flush means that write did not happen.
  - Any failed flush refuses further writes until reopen: the current log may already be covered by a table.
  - Table `N` is flushed from log `N`, so on open logs numbered `N` or lower are deleted.
  - The limit counts every byte written, overwrites included, which bounds replay time.
  - The old `wal.log` is treated as log 0.
  - `scan` returns an iterator that borrows the database; `len` and `is_empty` return `Result` and merge everything.
  - Injected errors test each flush step. They don't simulate power loss.
- **Learned:**
- **Next:** Task 4: manifest, compaction, bloom filters.

### 2026-12-19
- **Did:** Task 4.1. A `MANIFEST` file records which tables are live. Flush writes to it, open replays it, and tables it doesn't list are deleted. Written unattended; the decisions below are waiting for review in the PR.
- **Decisions:**
  - One edit is one checksummed record holding a list of changes (add table, remove table, log flushed), so a compaction's adds and removes will take effect together.
  - The manifest stores the last flushed log explicitly. "Table `N` covers log `N`" stops being true once compaction makes tables that come from no log.
  - Table IDs come from the manifest (highest ever added, plus one) and are never reused once recorded.
  - Flush order: table, new log, manifest edit, delete old log. The edit is the moment the flush counts.
  - Manifest edits are always fsynced, even with `SyncMode::OsDecides`, because files are deleted on the strength of them.
  - A bad last edit is treated as torn and cut off. A bad edit with a valid one after it is corruption.
  - A damaged last edit can look torn even though its flush finished. Then the next log to replay is missing, so open refuses instead of deleting the unlisted table.
  - No `MANIFEST` means the database is older than this task, so every table is adopted once.
- **Learned:**
- **Next:** 4.2, compaction (L0 to L1). Decide how the manifest records a table's level, and whether a missing `MANIFEST` should become an error.

### 2026-12-20
- **Did:** Task 4.2. Compaction: when level 0 reaches 4 tables, they are merged with the level 1 tables they overlap. Written unattended; the decisions below are waiting for review in the PR.
- **Decisions:**
  - Every compaction takes all of level 0. Leaving an older table behind would put its old values above newer ones that moved to level 1.
  - All tombstones are dropped, because everything older than them is part of the same merge. This is only true with two levels.
  - Level 1 tables are split at `memtable_limit`, so a compaction rewrites only the part of level 1 it overlaps.
  - The manifest gets two new change types, "move table to level 1" and "last sequence number". Older manifests stay valid, with every table in level 0.
  - The sequence number is in the manifest because deleting every key leaves no table to store it in.
  - A missing `MANIFEST` is now an error once a compaction has run. Table numbers no longer match log numbers then, so adopting the tables could delete a log that's still needed.
  - Compaction runs inside the write that triggers it, and a failure refuses further writes until reopen, the same as a flush.
- **Learned:**
- **Next:** 4.3, compaction on a background thread.

### 2026-12-21
- **Did:** Task 4.3. Compaction runs on its own thread, and reads use a snapshot of the tables. Written unattended; the decisions below are waiting for review in the PR.
- **Decisions:**
  - The set of tables is an `Arc<Levels>` that is replaced, never changed in place. A read copies the `Arc` and needs no lock after that.
  - Two locks: one for the manifest, held during a flush or a swap, and one for what's in memory, held only for a moment. Reads take only the second, so they never wait for the disk.
  - Writes still take `&mut self`. Sharing a `Db` between threads means putting it in an `RwLock`.
  - Merged tables keep temporary names until the swap, and get their numbers then. A flush can finish during a merge, and the manifest needs numbers to go up.
  - Tables flushed during a merge stay in level 0. They are newer than everything in the merge, so dropping tombstones is still safe.
  - A flush waits when level 0 has 8 tables. Otherwise fast writers could pile up tables without limit.
  - A failed compaction stops writes, as before. The next write gets the reason, then `Poisoned`. A panic in the thread counts as a failure.
  - Closing abandons a running merge at its next output table. Opening starts a due compaction without waiting for a write.
- **Measured:** With a pause of 20 ms after every 1000 writes, the slowest write went from about 160 ms to 9–28 ms. Writing flat out, it went from 156–231 ms to 101–139 ms, because writes then wait for compaction to catch up.
- **Learned:**
- **Next:** 4.4, a bloom filter per table.

### 2026-12-19 (review fix)
- **Did:** Fixed a bug found when reviewing the Task 4.1 PR. A database whose first flush came from the old `wal.log` has a table numbered 0, and the manifest rejected it ("table 0 added after table 0"), leaving a manifest behind that failed every later open.
- **Decisions:**
  - The manifest tracks the highest table ID as an `Option`, so 0 is a valid first ID.
  - The list of tables is checked before a new manifest is written, so a bad list can't leave a broken file behind.
- Also shortened the random compaction test (32 cases of 200–500 actions became 8 cases of 150–400). It took about 110 s alone and now takes about 14 s, and it still compacts in every run (it asserts that).
- **Learned:** The 4.1 migration test only used table numbers from 1 up. Edge values (0, empty, maximum) need their own cases.
- **Next:** 4.4, a bloom filter per table.

### 2026-12-22
- **Did:** Task 4.4. Every new table has a bloom filter of its keys, stored between the data blocks and the index and loaded on open. `get` asks it before the index, so most lookups of absent keys read no block. Written unattended; the decisions below are waiting for review in the PR.
- **Decisions:**
  - **On-disk change:** SSTable version 2. The filter block sits between the data and the index, and the footer gets two fields (filter offset and length). Version 1 tables still open, with no filter. The version stays the 16th-to-last byte in both, so the reader finds it before it knows the footer's length.
  - 10 bits per key and 7 probes (`10 × ln 2`, rounded), which predicts 0.82% false positives. `k` is stored in the filter block, so the reader doesn't assume it.
  - The hash is FNV-1a with the splitmix64 finalizer, written by hand. `DefaultHasher` may change between Rust versions, and a changed hash would make old filters say "no" to keys they hold. A test pins three outputs, checked against a separate Python version.
  - Positions come from double hashing (`h1 + i × h2` from the two halves of one hash) instead of seven separate hashes.
  - One filter per table, not one per block. The whole filter stays in memory, about 1.25 bytes per key.
  - Tombstones go in the filter, so a lookup still finds a delete and stops there.
  - The writer keeps one 8-byte hash per key until the end, because the filter's size depends on the number of keys.
  - Filters are only used by `get`. A scan reads every table in its range anyway.
- **Measured:** False-positive rate 0.82–0.85% over 100,000 absent keys, for three key shapes (target 0.82%). In a database with 3 level 0 and 4 level 1 tables, absent keys skipped 23,780 of 23,996 table lookups (99.1%).
- **Learned:**
- **Next:** 5.1, criterion benchmarks.

### 2026-12-23
- **Did:** Task 5.1. Benchmarks: `benches/engine.rs` (criterion: sequential, random and fsynced writes, present and absent `get`, short and full scans) and `benches/latency.rs` (p50/p90/p99/p99.9/max of single puts and gets). Results and machine specs are in `docs/benchmarks.md`. Written unattended; the decisions below are waiting for review in the PR.
- **Decisions:**
  - Two benchmarks, because criterion reports the mean of batches and can't give p99. The latency one times each operation with `Instant` and sorts the samples (nearest-rank percentiles, so every number is a latency that happened).
  - 16-byte keys and 100-byte values, as in LevelDB's and RocksDB's `db_bench`, so 5.2 can run the same workload.
  - Writes are benchmarked with `SyncMode::OsDecides`; `EveryWrite` gets its own small benchmark. Otherwise every write number is just the disk's `fsync` time.
  - Only even key numbers are written. Absent keys are the odd ones, inside every table's range, so the bloom filter is what rejects them.
  - Reads run against 250,000 keys loaded in random order, after compaction settles: 2 level 0 tables, 4 level 1 tables, and a memtable.
  - A small seeded generator (splitmix64) instead of the `rand` crate: all it needs is a repeatable shuffle.
  - The helpers are shared through `benches/common/mod.rs`, and `tests/m5_bench_support.rs` checks them (present keys present, absent keys absent and in range, percentile math), so `cargo test` catches a benchmark that measures the wrong thing.
  - Databases go in the system temp directory, or `MINIDB_BENCH_DIR`.
- **Measured:** ~900 K sequential and ~730 K random writes/s; 9.6 K writes/s with `fsync` on each. `get` 2.1 µs for a present key, 0.55 µs for an absent one. The slowest put (~23 ms) is the one that flushes; exactly 13 puts out of 500,000 took over 1 ms, one per flush. Absent-key p99 (3.5 µs) matches a present key: about 2.5% of absent lookups hit a bloom false positive.
- **Learned:**
- **Next:** 5.2, the same workload against RocksDB or sled.

### 2026-12-24
- **Did:** Task 5.2. A new crate, `crates/compare`, runs the 5.1 benchmarks against minidb and RocksDB side by side (`benches/compare.rs` with criterion, `benches/compare_latency.rs` for percentiles). Results and explanations are in `docs/benchmarks.md` under "minidb vs RocksDB". Written unattended; the decisions below are waiting for review in the PR.
- **Decisions:**
  - RocksDB rather than sled. RocksDB is the same design (LSM, leveled compaction, WAL, bloom filters), so the differences point at specific parts of minidb. sled is a different design, so a difference would be harder to explain.
  - RocksDB is set to minidb's values wherever minidb has an equivalent: 4 MB memtable, no compression, 10-bit bloom filters, 4 KB blocks, compaction at 4 level 0 tables, 4 MB output tables. Everything else is RocksDB's default. Left at defaults, the comparison would mostly measure a 64 MB memtable and compression.
  - The block cache stays on (RocksDB's default), and a second RocksDB, `rocksdb-nocache`, runs the read benchmarks without it, to show how much of the read difference is the cache.
  - The benchmarks are written once against an `Engine` trait and reuse the 5.1 helpers, so both engines run exactly the same keys in the same order.
  - `scan` in the trait takes a callback that gets slices, so RocksDB isn't made to copy entries it doesn't need to. minidb's scan already returns owned `Vec`s, and that cost is part of what's measured.
  - RocksDB is behind a `rocksdb` feature, because it takes ~8 minutes to compile. `cargo test --all` builds the crate without it; a separate CI job builds it and runs clippy and the tests with it.
  - Compression libraries are left out of the RocksDB build (`default-features = false`), since compression is off.
  - `tests/same_workload.rs` checks fairness: both engines give the same answers, both keep an unflushed write across a reopen (RocksDB's log is on), and RocksDB's `OPTIONS` file shows the settings we asked for.
  - Each number is the range over three runs, because this VM changed some results by 2× between runs. Only differences that held in every run are called real.
- **Measured:** minidb took writes 1.35–1.6× faster, but its slowest put was 15–24 ms against RocksDB's 1.3–4.1 ms, because RocksDB flushes in the background. With `fsync` on every write both did ~9.5 K writes/s. Point reads were close (minidb as fast or faster). RocksDB scanned 1.5–2.6× faster.
- **Learned:**
- **Next:** 5.3, the README write-up. Two concrete follow-ups came out of this: a background flush (second memtable) to remove the slow puts, and a scan that lends out slices instead of allocating two `Vec`s per entry.


### 2026-12-25
- **Did:** Task 5.3. Rewrote the README as the project's front page: what minidb is and its status, how to run everything, a Rust usage example, the architecture (write path, read path, files on disk, SSTable layout), durability and recovery, the design decisions, a benchmark summary against RocksDB, what each test covers, and known limitations. M4 is done. Written unattended; the decisions below are waiting for review in the PR.
- **Decisions:**
  - One README, with the detail kept elsewhere. It summarises and links: full benchmark tables stay in `docs/benchmarks.md`, the reasoning behind each decision stays in this devlog, the byte-level formats stay in the source doc comments. Copying them would mean two versions to keep in step.
  - The order is the one a reader asks in: what is it, how do I run it, how does it work, why is it built this way, how fast is it, how do I know it's right, what doesn't it do. The winter break plan moved below all of that.
  - The benchmark summary uses the minidb-vs-RocksDB run only, not the 5.1 run, because the two ran on different VMs and mixing them would compare numbers that can't be compared.
  - A "Known limitations" section, with the fix for each. An honest list of what's missing (flush in the `put`, allocating scans, a file open per table, two levels) is more useful to a reader, and in an interview, than leaving it out.
  - The README's Rust example is compiled as a doctest (`ReadmeDoctests` in `src/lib.rs`, behind `cfg(doctest)`), marked `no_run` so it doesn't create a `data` directory when tests run. Every other code block is tagged (`bash`, `text`), because rustdoc compiles untagged blocks as Rust.
  - `tests/m5_readme.rs` checks that every `crates/...` and `docs/...` path the README names exists, and that every `-p <crate>` it runs is a workspace member. It asserts it found at least 10 paths and 3 crates, so it can't pass by checking nothing.
- **Learned:**
- **Next:** The engine roadmap (Tasks 1–5) is done. Task 6, the HNSW vector index, waits for design sign-off. Follow-ups from the benchmarks: a background flush (second memtable), and a scan that lends out slices.
