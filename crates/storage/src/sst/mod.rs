//! SSTables: sorted, immutable tables on disk.
//!
//! ```text
//! ┌──────────────┬─────┬──────────────┬─────────────┬────────┐
//! │ data block 0 │ ... │ data block n │ index block │ footer │
//! └──────────────┴─────┴──────────────┴─────────────┴────────┘
//!
//! data block:  entry entry ... | crc32c u32
//! entry:       kind u8 | key len u32 | value len u32 | key | value
//! index block: (key len u32 | last key | offset u64 | len u32) ... | crc32c u32
//! footer:      index offset u64 | index len u64 | max seq u64 | entries u64
//!              | version u32 | crc32c u32 | magic (8 bytes)
//! ```
//!
//! - All integers are little-endian. `kind` is 1 for a value, 2 for a
//!   tombstone (which has value length 0).
//! - Block and index lengths do not include their trailing checksum.
//! - Every part has its own checksum, so a read can verify just the bytes it
//!   loaded instead of the whole file.
//! - `max seq` is the newest WAL sequence number in the table. Without it,
//!   numbering would restart once a flush deletes the log.

mod reader;
mod writer;

#[cfg(test)]
mod tests;

// Unused until flush (Task 3.4); remove the `allow` then.
#[allow(unused_imports)]
pub(crate) use {reader::Reader, writer::Writer};

use crate::error::Error;

/// A block is closed before it would grow past this. A single entry bigger
/// than this gets a block to itself; entries are never split.
const BLOCK_TARGET: usize = 4 * 1024;

const KIND_VALUE: u8 = 1;
const KIND_TOMBSTONE: u8 = 2;
/// kind + key length + value length.
const ENTRY_HEADER_LEN: usize = 1 + 4 + 4;

const CRC_LEN: usize = 4;
const FOOTER_LEN: usize = 8 + 8 + 8 + 8 + 4 + 4 + 8;
/// The part of the footer its checksum covers.
const FOOTER_CHECKED_LEN: usize = 8 + 8 + 8 + 8 + 4;
const VERSION: u32 = 1;
const MAGIC: &[u8; 8] = b"minisst\0";

fn corrupt(msg: impl std::fmt::Display) -> Error {
    Error::Corruption(format!("SSTable: {msg}"))
}
