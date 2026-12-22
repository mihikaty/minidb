//! SSTables: sorted, immutable tables on disk.
//!
//! ```text
//! ┌──────────────┬─────┬──────────────┬──────────────┬─────────────┬────────┐
//! │ data block 0 │ ... │ data block n │ filter block │ index block │ footer │
//! └──────────────┴─────┴──────────────┴──────────────┴─────────────┴────────┘
//!
//! data block:   entry entry ... | crc32c u32
//! entry:        kind u8 | key len u32 | value len u32 | key | value
//! filter block: bloom filter bits | k u8 | crc32c u32       (see bloom.rs)
//! index block:  (key len u32 | last key | offset u64 | len u32) ... | crc32c u32
//! footer:       index offset u64 | index len u64 | filter offset u64
//!               | filter len u64 | max seq u64 | entries u64
//!               | version u32 | crc32c u32 | magic (8 bytes)
//! ```
//!
//! - All integers are little-endian. `kind` is 1 for a value, 2 for a
//!   tombstone (which has value length 0).
//! - Block and index lengths do not include their trailing checksum.
//! - Every part has its own checksum, so a read can verify just the bytes it
//!   loaded instead of the whole file.
//! - `max seq` is the newest WAL sequence number in the table. Without it,
//!   numbering would restart once a flush deletes the log.
//! - The filter block holds a bloom filter of every key in the table,
//!   tombstones included, so a lookup can skip the table without reading a
//!   data block. It is loaded into memory on open, like the index.
//!
//! **Version 1** tables (written before Task 4.4) have no filter block, and
//! their footer lacks the two filter fields. They are still read; lookups in
//! them just never skip. Compaction rewrites them as version 2 over time. The
//! version is always the 16th-to-last byte of the file, so the reader can find
//! it before it knows how long the footer is.

mod bloom;
mod reader;
mod writer;

#[cfg(test)]
mod tests;

pub(crate) use reader::Reader;
pub(crate) use writer::Writer;

use crate::error::Error;

/// A block is closed before it would grow past this. A single entry bigger
/// than this gets a block to itself; entries are never split.
const BLOCK_TARGET: usize = 4 * 1024;

const KIND_VALUE: u8 = 1;
const KIND_TOMBSTONE: u8 = 2;
/// kind + key length + value length.
const ENTRY_HEADER_LEN: usize = 1 + 4 + 4;

const CRC_LEN: usize = 4;
/// version + crc + magic: the end of every footer, whatever its version.
const FOOTER_TAIL_LEN: usize = 4 + 4 + 8;
/// Version 1: index offset, index len, max seq, entries, then the tail.
const FOOTER_V1_LEN: usize = 8 + 8 + 8 + 8 + FOOTER_TAIL_LEN;
/// Version 2 adds filter offset and filter len.
const FOOTER_V2_LEN: usize = FOOTER_V1_LEN + 8 + 8;
/// Tables written before bloom filters (Task 4.4).
const VERSION_NO_FILTER: u32 = 1;
/// The version every new table is written with.
const VERSION: u32 = 2;
const MAGIC: &[u8; 8] = b"minisst\0";

fn corrupt(msg: impl std::fmt::Display) -> Error {
    Error::Corruption(format!("SSTable: {msg}"))
}
