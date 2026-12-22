use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use super::*;
use crate::error::Result;
use crate::wal::record::{MAX_KEY_LEN, MAX_VALUE_LEN};
use crate::wal::sync_dir;

/// Builds one SSTable from entries given in strictly increasing key order.
///
/// Bytes go to `<path>.tmp`; the file only gets its real name
/// once it is complete. So a
/// crash at any point leaves either a complete table or a `.tmp` leftover,
/// never a half-written file that looks real.
pub(crate) struct Writer {
    path: PathBuf,
    tmp_path: PathBuf,
    file: BufWriter<File>,
    /// The data block being filled.
    block: Vec<u8>,
    /// The encoded index, one item per finished block.
    index: Vec<u8>,
    last_key: Option<Vec<u8>>,
    /// Hashes of every key so far. `None` writes a version 1 table, which
    /// only tests do, to check old tables still open.
    filter: Option<bloom::Builder>,
    /// Bytes written to the file so far.
    offset: u64,
    entries: u64,
}

impl Writer {
    pub(crate) fn create(path: &Path) -> Result<Self> {
        Self::create_with(path, Some(bloom::Builder::default()))
    }

    /// A writer for the old format without a filter, as written before
    /// Task 4.4.
    #[cfg(test)]
    pub(crate) fn create_v1(path: &Path) -> Result<Self> {
        Self::create_with(path, None)
    }

    fn create_with(path: &Path, filter: Option<bloom::Builder>) -> Result<Self> {
        let tmp_path = path.with_extension("sst.tmp");
        let file = BufWriter::new(File::create(&tmp_path)?);
        Ok(Self {
            path: path.to_path_buf(),
            tmp_path,
            file,
            block: Vec::new(),
            index: Vec::new(),
            last_key: None,
            filter,
            offset: 0,
            entries: 0,
        })
    }

    /// Append one entry. `None` writes a tombstone.
    pub(crate) fn add(&mut self, key: &[u8], value: Option<&[u8]>) -> Result<()> {
        // The reader's binary search is only right if keys are sorted.
        if self.last_key.as_deref().is_some_and(|last| key <= last) {
            return Err(invalid("SSTable keys must be strictly increasing"));
        }
        let (kind, value) = match value {
            Some(v) => (KIND_VALUE, v),
            None => (KIND_TOMBSTONE, &[][..]),
        };
        if key.len() > MAX_KEY_LEN || value.len() > MAX_VALUE_LEN {
            return Err(invalid("SSTable key or value is over the size limit"));
        }

        let entry_len = ENTRY_HEADER_LEN + key.len() + value.len();
        if !self.block.is_empty() && self.block.len() + entry_len > BLOCK_TARGET {
            self.finish_block()?;
        }

        self.block.push(kind);
        self.block
            .extend_from_slice(&(key.len() as u32).to_le_bytes());
        self.block
            .extend_from_slice(&(value.len() as u32).to_le_bytes());
        self.block.extend_from_slice(key);
        self.block.extend_from_slice(value);

        // Tombstones go in the filter too: a lookup must find them to know the
        // key was deleted, instead of going on to an older table.
        if let Some(filter) = &mut self.filter {
            filter.add(key);
        }
        self.last_key = Some(key.to_vec());
        self.entries += 1;
        Ok(())
    }

    /// Write the index and footer, fsync, and rename into place. When this
    /// returns `Ok`, the table is durable.
    pub(crate) fn finish(self, max_seq: u64) -> Result<()> {
        let path = self.path.clone();
        let tmp_path = self.seal(max_seq)?;
        // Order matters: contents on disk first, then the name, then the
        // directory entry that holds the name.
        fs::rename(tmp_path, &path)?;
        if let Some(dir) = path.parent() {
            sync_dir(dir)?;
        }
        Ok(())
    }

    /// The first half of `finish`: the contents are complete and on disk, but
    /// the file keeps its temporary name, which is returned.
    pub(crate) fn seal(mut self, max_seq: u64) -> Result<PathBuf> {
        if !self.block.is_empty() {
            self.finish_block()?;
        }

        // The filter goes between the data and the index, so the index still
        // ends right where the footer starts, as in version 1.
        let filter = match &self.filter {
            Some(builder) => {
                let block = builder.finish();
                let at = (self.offset, block.len() as u64);
                self.write_checked(&block)?;
                Some(at)
            }
            None => None,
        };

        let index_offset = self.offset;
        let index = std::mem::take(&mut self.index);
        self.write_checked(&index)?;

        let mut footer = Vec::with_capacity(FOOTER_V2_LEN);
        footer.extend_from_slice(&index_offset.to_le_bytes());
        footer.extend_from_slice(&(index.len() as u64).to_le_bytes());
        if let Some((filter_offset, filter_len)) = filter {
            footer.extend_from_slice(&filter_offset.to_le_bytes());
            footer.extend_from_slice(&filter_len.to_le_bytes());
        }
        footer.extend_from_slice(&max_seq.to_le_bytes());
        footer.extend_from_slice(&self.entries.to_le_bytes());
        let version = if filter.is_some() {
            VERSION
        } else {
            VERSION_NO_FILTER
        };
        footer.extend_from_slice(&version.to_le_bytes());
        let crc = crc32c::crc32c(&footer);
        footer.extend_from_slice(&crc.to_le_bytes());
        footer.extend_from_slice(MAGIC);
        self.file.write_all(&footer)?;

        self.file.flush()?;
        self.file.get_ref().sync_all()?;
        Ok(self.tmp_path)
    }

    fn finish_block(&mut self) -> Result<()> {
        // A block is only non-empty after `add`, which sets `last_key`.
        let last_key = self.last_key.as_deref().unwrap_or_default();
        self.index
            .extend_from_slice(&(last_key.len() as u32).to_le_bytes());
        self.index.extend_from_slice(last_key);
        self.index.extend_from_slice(&self.offset.to_le_bytes());
        self.index
            .extend_from_slice(&(self.block.len() as u32).to_le_bytes());

        let block = std::mem::take(&mut self.block);
        self.write_checked(&block)?;
        // Hand the buffer back, so the next block reuses its memory.
        self.block = block;
        self.block.clear();
        Ok(())
    }

    /// Write `bytes` followed by their checksum, and advance `offset`.
    fn write_checked(&mut self, bytes: &[u8]) -> Result<()> {
        self.file.write_all(bytes)?;
        self.file.write_all(&crc32c::crc32c(bytes).to_le_bytes())?;
        self.offset += (bytes.len() + CRC_LEN) as u64;
        Ok(())
    }
}

fn invalid(msg: &str) -> Error {
    Error::Io(io::Error::new(io::ErrorKind::InvalidInput, msg))
}
