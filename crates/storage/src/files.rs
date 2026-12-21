//! Names of the files in a database directory.
//!
//! - `000007.log` is a write-ahead log.
//! - `000007.sst` is table 7. It only counts if the manifest lists it. Table
//!   and log numbers are separate: table 7 needn't come from log 7.
//! - `MANIFEST` lists the live tables and says which logs they cover.
//! - `000007.sst.tmp` is a table that was never finished.
//! - `merge-000000.sst.tmp` is a table a compaction is writing. It gets a number
//!   once the compaction is done.
//! - `wal.log` is the single log used before flushing existed. It counts as
//!   log 0, so databases written by that version still open.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::error::Result;

const LEGACY_LOG: &str = "wal.log";

pub(crate) fn log_path(dir: &Path, number: u64) -> PathBuf {
    match number {
        0 => dir.join(LEGACY_LOG),
        n => dir.join(format!("{n:06}.log")),
    }
}

pub(crate) fn table_path(dir: &Path, number: u64) -> PathBuf {
    dir.join(format!("{number:06}.sst"))
}

/// Where compaction writes its `n`th table. `sst::Writer` adds the `.tmp`, and a
/// file never has this name without it.
pub(crate) fn merge_path(dir: &Path, n: usize) -> PathBuf {
    dir.join(format!("merge-{n:06}.sst"))
}

/// The logs and tables in a directory, each ordered by number (oldest first).
#[derive(Debug, Default)]
pub(crate) struct Listing {
    pub logs: BTreeMap<u64, PathBuf>,
    pub tables: BTreeMap<u64, PathBuf>,
    pub unfinished: Vec<PathBuf>,
}

pub(crate) fn list(dir: &Path) -> Result<Listing> {
    let mut listing = Listing::default();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name == LEGACY_LOG {
            listing.logs.insert(0, path);
        } else if name.ends_with(".sst.tmp") {
            listing.unfinished.push(path);
        } else if let Some(n) = number(name, ".log") {
            listing.logs.insert(n, path);
        } else if let Some(n) = number(name, ".sst") {
            listing.tables.insert(n, path);
        }
    }
    Ok(listing)
}

fn number(name: &str, suffix: &str) -> Option<u64> {
    name.strip_suffix(suffix)?.parse().ok()
}
