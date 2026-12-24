//! minidb behind the [`Engine`] trait. Almost nothing to adapt: the trait was
//! shaped after minidb's own API.

use std::path::Path;

use minidb_storage::{Db, Options, SyncMode};

use crate::{Durability, Engine, Result};

/// minidb with default options, except for the sync mode.
pub struct MiniDb {
    db: Db,
}

impl MiniDb {
    /// Opens (or creates) a minidb database in `dir`.
    pub fn open(dir: &Path, durability: Durability) -> Result<Self> {
        let sync = match durability {
            Durability::Os => SyncMode::OsDecides,
            Durability::Disk => SyncMode::EveryWrite,
        };
        let options = Options {
            sync,
            ..Options::default()
        };
        Ok(Self {
            db: Db::open_with(dir, options)?,
        })
    }

    /// [`MiniDb::open`], boxed, for use as an [`Opener`](crate::Opener).
    pub fn open_boxed(dir: &Path, durability: Durability) -> Result<Box<dyn Engine>> {
        Ok(Box::new(Self::open(dir, durability)?))
    }
}

impl Engine for MiniDb {
    fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        Ok(self.db.put(key, value)?)
    }

    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(self.db.get(key)?)
    }

    fn scan(&self, start: &[u8], end: &[u8], visit: &mut dyn FnMut(&[u8], &[u8])) -> Result<()> {
        for entry in self.db.scan(start, end)? {
            let (key, value) = entry?;
            visit(&key, &value);
        }
        Ok(())
    }

    fn tables(&self) -> Result<String> {
        // minidb doesn't expose its levels, so count the table files.
        let mut files = 0;
        for entry in std::fs::read_dir(self.db.path())? {
            if entry?.path().extension().is_some_and(|x| x == "sst") {
                files += 1;
            }
        }
        Ok(format!("{files} tables"))
    }

    fn wait_for_compaction(&self) -> Result<()> {
        Ok(self.db.wait_for_compaction()?)
    }
}
