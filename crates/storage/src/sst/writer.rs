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
    /// Bytes written to the file so far.
    offset: u64,
    entries: u64,
}

impl Writer {
    pub(crate) fn create(path: &Path) -> Result<Self> {
        let tmp_path = path.with_extension("sst.tmp");
        let file = BufWriter::new(File::create(&tmp_path)?);
        Ok(Self {
            path: path.to_path_buf(),
            tmp_path,
            file,
            block: Vec::new(),
            index: Vec::new(),
            last_key: None,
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

        let index_offset = self.offset;
        self.file.write_all(&self.index)?;
        self.file
            .write_all(&crc32c::crc32c(&self.index).to_le_bytes())?;

        let mut footer = Vec::with_capacity(FOOTER_LEN);
        footer.extend_from_slice(&index_offset.to_le_bytes());
        footer.extend_from_slice(&(self.index.len() as u64).to_le_bytes());
        footer.extend_from_slice(&max_seq.to_le_bytes());
        footer.extend_from_slice(&self.entries.to_le_bytes());
        footer.extend_from_slice(&VERSION.to_le_bytes());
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

        self.file.write_all(&self.block)?;
        self.file
            .write_all(&crc32c::crc32c(&self.block).to_le_bytes())?;
        self.offset += (self.block.len() + CRC_LEN) as u64;
        self.block.clear();
        Ok(())
    }
}

fn invalid(msg: &str) -> Error {
    Error::Io(io::Error::new(io::ErrorKind::InvalidInput, msg))
}
