use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use super::*;
use crate::error::Result;
use crate::value::Value;

/// Where one data block is, and the largest key in it.
#[derive(Debug)]
struct BlockHandle {
    last_key: Vec<u8>,
    offset: u64,
    len: usize,
}

/// An open SSTable. The index is held in memory; data blocks are read from
/// disk on demand.
#[derive(Debug)]
pub(crate) struct Reader {
    file: File,
    index: Vec<BlockHandle>,
    max_seq: u64,
    #[cfg_attr(not(test), allow(dead_code))] // only tests ask for it
    entries: u64,
    /// Data blocks read since open, so tests can check "one per lookup".
    block_reads: AtomicU64,
}

impl Reader {
    /// Open a table, verifying its footer and index.
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let file = File::open(path)?;
        let file_len = file.metadata()?.len();
        let footer_at = file_len
            .checked_sub(FOOTER_LEN as u64)
            .ok_or_else(|| corrupt("file is shorter than a footer"))?;

        let mut footer = [0u8; FOOTER_LEN];
        read_exact_at(&file, &mut footer, footer_at)?;
        if !footer.ends_with(MAGIC) {
            return Err(corrupt("bad magic number"));
        }
        let mut fields = &footer[..];
        let index_offset = take_u64(&mut fields)?;
        let index_len = take_u64(&mut fields)?;
        let max_seq = take_u64(&mut fields)?;
        let entries = take_u64(&mut fields)?;
        let version = take_u32(&mut fields)?;
        if take_u32(&mut fields)? != crc32c::crc32c(&footer[..FOOTER_CHECKED_LEN]) {
            return Err(corrupt("footer checksum mismatch"));
        }
        if version != VERSION {
            return Err(corrupt(format!("unknown version {version}")));
        }
        // Checked before allocating, so a bad length can't ask for huge memory.
        let index_end = index_offset
            .checked_add(index_len)
            .and_then(|end| end.checked_add(CRC_LEN as u64));
        if index_end != Some(footer_at) {
            return Err(corrupt("index does not end at the footer"));
        }

        let raw = read_checked(&file, index_offset, index_len as usize, "index")?;
        let index = parse_index(&raw, index_offset)?;

        Ok(Self {
            file,
            index,
            max_seq,
            entries,
            block_reads: AtomicU64::new(0),
        })
    }

    /// Look up `key`, reading at most one data block.
    ///
    /// The outer `Option` says whether this table knows the key at all. The
    /// inner one is the value or a tombstone. The difference matters: `None`
    /// means "ask an older table", `Some(None)` means "deleted, stop here".
    pub(crate) fn get(&self, key: &[u8]) -> Result<Option<Value>> {
        // The first block whose last key is >= `key` is the only one that
        // can hold it.
        let i = self.index.partition_point(|b| b.last_key.as_slice() < key);
        let Some(handle) = self.index.get(i) else {
            return Ok(None); // past the largest key: no read needed
        };

        self.block_reads.fetch_add(1, Ordering::Relaxed);
        let block = read_checked(&self.file, handle.offset, handle.len, "data block")?;

        let mut rest = &block[..];
        while !rest.is_empty() {
            let (entry_key, value) = next_entry(&mut rest)?;
            if entry_key == key {
                return Ok(Some(value.map(<[u8]>::to_vec)));
            }
            if entry_key > key {
                break; // sorted, so it isn't here
            }
        }
        Ok(None)
    }

    /// Entries with `start <= key < end` in key order, tombstones included.
    /// `None` means no upper bound. Blocks are read as the iterator advances,
    /// so a scan holds only one block per table in memory.
    ///
    /// The iterator has its own reference to the table, so it keeps working if a
    /// compaction replaces the table halfway through.
    pub(crate) fn range(self: &Arc<Self>, start: &[u8], end: Option<&[u8]>) -> Range {
        Range {
            table: Arc::clone(self),
            next_block: self
                .index
                .partition_point(|b| b.last_key.as_slice() < start),
            buffered: VecDeque::new(),
            start: start.to_vec(),
            end: end.map(<[u8]>::to_vec),
        }
    }

    /// The smallest key, or `None` if the table is empty. The index only holds
    /// last keys, so this reads the first block.
    pub(crate) fn first_key(self: &Arc<Self>) -> Result<Option<Vec<u8>>> {
        let first = self.range(&[], None).next().transpose()?;
        Ok(first.map(|(key, _)| key))
    }

    /// The largest key, or `None` if the table is empty. No read needed.
    pub(crate) fn last_key(&self) -> Option<&[u8]> {
        self.index.last().map(|block| block.last_key.as_slice())
    }

    /// The newest WAL sequence number stored in this table.
    pub(crate) fn max_seq(&self) -> u64 {
        self.max_seq
    }

    /// Number of entries, tombstones included.
    #[cfg(test)]
    pub(crate) fn entries(&self) -> u64 {
        self.entries
    }

    /// Data blocks read since the table was opened.
    #[cfg(test)]
    pub(crate) fn block_reads(&self) -> u64 {
        self.block_reads.load(Ordering::Relaxed)
    }
}

/// Iterator over part of one table. See [`Reader::range`].
pub(crate) struct Range {
    table: Arc<Reader>,
    next_block: usize,
    buffered: VecDeque<(Vec<u8>, Value)>,
    start: Vec<u8>,
    end: Option<Vec<u8>>,
}

impl Range {
    fn load_block(&mut self, i: usize) -> Result<()> {
        let handle = &self.table.index[i];
        self.table.block_reads.fetch_add(1, Ordering::Relaxed);
        let block = read_checked(&self.table.file, handle.offset, handle.len, "data block")?;
        let mut rest = &block[..];
        while !rest.is_empty() {
            let (key, value) = next_entry(&mut rest)?;
            if key >= self.start.as_slice() {
                self.buffered
                    .push_back((key.to_vec(), value.map(<[u8]>::to_vec)));
            }
        }
        Ok(())
    }
}

impl Iterator for Range {
    type Item = Result<(Vec<u8>, Value)>;

    fn next(&mut self) -> Option<Self::Item> {
        while self.buffered.is_empty() {
            let i = self.next_block;
            if i >= self.table.index.len() {
                return None;
            }
            self.next_block += 1;
            if let Err(e) = self.load_block(i) {
                self.next_block = self.table.index.len();
                return Some(Err(e));
            }
        }
        let (key, value) = self.buffered.pop_front()?;
        if self.end.as_ref().is_some_and(|end| key >= *end) {
            // Sorted, so nothing later is in range either.
            self.buffered.clear();
            self.next_block = self.table.index.len();
            return None;
        }
        Some(Ok((key, value)))
    }
}

/// Decode one entry from the front of a block.
fn next_entry<'a>(rest: &mut &'a [u8]) -> Result<(&'a [u8], Option<&'a [u8]>)> {
    let kind = take(rest, 1)?[0];
    let key_len = take_u32(rest)? as usize;
    let value_len = take_u32(rest)? as usize;
    let key = take(rest, key_len)?;
    let value = take(rest, value_len)?;
    match kind {
        KIND_VALUE => Ok((key, Some(value))),
        KIND_TOMBSTONE => Ok((key, None)),
        other => Err(corrupt(format!("unknown entry kind {other}"))),
    }
}

/// Decode the index, checking that the blocks exactly fill the data section
/// and their last keys increase.
fn parse_index(mut rest: &[u8], data_len: u64) -> Result<Vec<BlockHandle>> {
    let mut index: Vec<BlockHandle> = Vec::new();
    let mut expected_offset = 0u64;
    while !rest.is_empty() {
        let key_len = take_u32(&mut rest)? as usize;
        let last_key = take(&mut rest, key_len)?.to_vec();
        let offset = take_u64(&mut rest)?;
        let len = take_u32(&mut rest)? as usize;

        let end = offset.checked_add((len + CRC_LEN) as u64);
        let sorted = index.last().is_none_or(|prev| prev.last_key < last_key);
        match end {
            Some(end) if offset == expected_offset && end <= data_len && sorted => {
                expected_offset = end;
            }
            _ => return Err(corrupt("index entry is inconsistent")),
        }
        index.push(BlockHandle {
            last_key,
            offset,
            len,
        });
    }
    if expected_offset != data_len {
        return Err(corrupt("index does not cover all the data"));
    }
    Ok(index)
}

/// Read `len` bytes followed by their checksum, and verify them.
fn read_checked(file: &File, offset: u64, len: usize, what: &str) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; len + CRC_LEN];
    read_exact_at(file, &mut buf, offset)?;
    let mut stored = &buf[len..];
    if take_u32(&mut stored)? != crc32c::crc32c(&buf[..len]) {
        return Err(corrupt(format!(
            "{what} checksum mismatch at byte {offset}"
        )));
    }
    buf.truncate(len);
    Ok(buf)
}

fn take<'a>(rest: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    let (head, tail) = rest
        .split_at_checked(n)
        .ok_or_else(|| corrupt("field runs past the end"))?;
    *rest = tail;
    Ok(head)
}

fn take_array<const N: usize>(rest: &mut &[u8]) -> Result<[u8; N]> {
    let (head, tail) = rest
        .split_first_chunk::<N>()
        .ok_or_else(|| corrupt("field runs past the end"))?;
    *rest = tail;
    Ok(*head)
}

fn take_u32(rest: &mut &[u8]) -> Result<u32> {
    Ok(u32::from_le_bytes(take_array(rest)?))
}

fn take_u64(rest: &mut &[u8]) -> Result<u64> {
    Ok(u64::from_le_bytes(take_array(rest)?))
}

// Positional reads don't move a shared file cursor, so two threads calling
// `get(&self)` can't disturb each other.
#[cfg(unix)]
fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
}

#[cfg(windows)]
fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_read(buf, offset)? {
            0 => return Err(io::ErrorKind::UnexpectedEof.into()),
            n => {
                buf = &mut buf[n..];
                offset += n as u64;
            }
        }
    }
    Ok(())
}
