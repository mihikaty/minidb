# minidb

Learning project: LSM storage engine in Rust, built over winter break for my portfolio.
Read README.md (design) and docs/devlog.md (decisions so far) before starting work.

## How to work with me
- I'm learning Rust and database internals. Explain each design decision and why.
- Before writing code for a new task, list the decisions it involves and confirm them with me.
- After finishing a task: run the checks below, add a devlog entry (Did / Decisions / Next),
  update the README plan, then report what changed and why.

## Rules
- `cargo fmt --all`, `cargo clippy --all-targets -- -D warnings` and `cargo test --all` must pass.
- No `unwrap()`/`expect()` in library code (tests are fine).
- Every acceptance criterion needs a test.
- Public API returns `Result`. Don't break the on-disk WAL format in `wal/record.rs`.

## Status
Done: Task 1 (in-memory KV), Task 2 (WAL, replay, torn tails, LOCK file, crash test),
Task 3 (tombstones, SSTable writer/reader, flush at ~4 MB, merged reads, random test vs BTreeMap).

## Next: Task 4, manifest, compaction, bloom filters
Acceptance criteria to be added by me. Known gaps to fix here: no compaction yet, so reads slow
down as tables pile up, and every table keeps a file open.

Later: Task 5 (benchmarks + write-up), Task 6 (HNSW vector index persisted through the engine).
