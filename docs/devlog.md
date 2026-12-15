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
