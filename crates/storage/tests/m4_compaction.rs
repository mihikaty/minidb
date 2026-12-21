//! Task 4.2: compaction seen from outside. The steps inside it are tested in
//! `src/db/compaction/tests.rs`.

use std::fs;
use std::path::Path;

use minidb_storage::{Db, Error, Options, Result, SyncMode};

const KEYS: u64 = 200;
const VALUE_LEN: usize = 100;
/// Key and value bytes of one round, which overwrites every key once.
const ROUND: usize = KEYS as usize * (6 + VALUE_LEN);

fn open(dir: &Path) -> Result<Db> {
    let options = Options {
        sync: SyncMode::OsDecides,
        memtable_limit: ROUND,
    };
    Db::open_with(dir, options)
}

fn key(i: u64) -> Vec<u8> {
    format!("key{i:03}").into_bytes()
}

fn write_round(db: &mut Db, round: u8) -> Result<()> {
    for i in 0..KEYS {
        db.put(&key(i), &[round; VALUE_LEN])?;
    }
    Ok(())
}

/// Sizes of the table files.
fn table_sizes(dir: &Path) -> Result<Vec<u64>> {
    let mut sizes = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|x| x == "sst") {
            sizes.push(fs::metadata(path)?.len());
        }
    }
    Ok(sizes)
}

#[test]
fn disk_usage_drops_after_overwriting() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = open(dir.path())?;
    let live = ROUND as u64;

    // Each round fills the memtable, and the next round's first write flushes
    // it. So after four rounds there are three tables, all with the same keys.
    for round in 0..4 {
        write_round(&mut db, round)?;
    }
    let before: u64 = table_sizes(dir.path())?.iter().sum();
    assert!(before > 3 * live, "{before} bytes for {live} live");

    // The next write flushes a fourth table, which triggers a compaction.
    db.put(&key(0), &[4; VALUE_LEN])?;
    db.wait_for_compaction()?;
    let after: u64 = table_sizes(dir.path())?.iter().sum();
    assert!(after < live * 3 / 2, "{after} bytes for {live} live");
    Ok(())
}

#[test]
fn disk_usage_stays_bounded_however_much_is_overwritten() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = open(dir.path())?;
    for round in 0..60 {
        write_round(&mut db, round)?;
        db.wait_for_compaction()?;
        let sizes = table_sizes(dir.path())?;
        // At most three tables in level 0, and one copy of the data in level 1.
        assert!(sizes.len() <= 5, "{} tables", sizes.len());
        assert!(sizes.iter().sum::<u64>() < 5 * ROUND as u64);
    }
    drop(db);
    let db = open(dir.path())?;
    assert_eq!(db.len()?, KEYS as usize);
    for i in 0..KEYS {
        assert_eq!(db.get(&key(i))?, Some(vec![59; VALUE_LEN]));
    }
    Ok(())
}

/// Without its manifest, a compacted database looks a bit like one from before
/// manifests existed. Adopting it as one would delete the log holding `key000`,
/// because its tables no longer have the same numbers as the logs they cover.
#[test]
fn a_lost_manifest_refuses_to_open_once_compacted() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = open(dir.path())?;
    for round in 0..4 {
        write_round(&mut db, round)?;
    }
    db.put(&key(0), b"only in the log")?;
    db.wait_for_compaction()?;
    drop(db);

    let manifest = dir.path().join("MANIFEST");
    let saved = fs::read(&manifest)?;
    fs::remove_file(&manifest)?;
    for _ in 0..2 {
        assert!(matches!(open(dir.path()), Err(Error::Corruption(_))));
    }
    assert!(!manifest.exists());

    // Nothing was touched: with the manifest back, everything is there.
    fs::write(&manifest, saved)?;
    let db = open(dir.path())?;
    assert_eq!(db.get(&key(0))?, Some(b"only in the log".to_vec()));
    assert_eq!(db.len()?, KEYS as usize);
    Ok(())
}
