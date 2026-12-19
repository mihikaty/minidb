//! Task 4.1: the manifest, not the directory listing, decides which tables are
//! part of the database.

use std::fs;
use std::path::{Path, PathBuf};

use minidb_storage::{Db, Error, Options, Result};

/// A limit of 1 flushes the previous write before every new one.
fn open(dir: &Path) -> Result<Db> {
    let options = Options {
        memtable_limit: 1,
        ..Options::default()
    };
    Db::open_with(dir, options)
}

fn table(dir: &Path, id: u64) -> PathBuf {
    dir.join(format!("{id:06}.sst"))
}

/// Two flushed tables (a, b) and one write still in the log (c).
fn three_writes(dir: &Path) -> Result<()> {
    let mut db = open(dir)?;
    db.put(b"a", b"1")?;
    db.put(b"b", b"2")?;
    db.put(b"c", b"3")
}

/// File names and contents, to check that nothing was touched.
fn snapshot(dir: &Path) -> Result<Vec<(PathBuf, Vec<u8>)>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let bytes = fs::read(&path)?;
        files.push((path, bytes));
    }
    files.sort();
    Ok(files)
}

#[test]
fn a_table_missing_from_the_manifest_is_ignored_and_deleted() -> Result<()> {
    let other = tempfile::tempdir()?;
    let mut db = open(other.path())?;
    db.put(b"a", b"stray")?;
    db.put(b"zzz", b"stray")?;
    drop(db);

    let dir = tempfile::tempdir()?;
    three_writes(dir.path())?;
    // A perfectly valid table, with the newest number, that was never recorded.
    fs::copy(table(other.path(), 1), table(dir.path(), 99))?;

    let db = open(dir.path())?;
    assert_eq!(db.get(b"a")?, Some(b"1".to_vec()));
    assert_eq!(db.len()?, 3);
    assert!(!table(dir.path(), 99).exists());
    assert!(table(dir.path(), 1).exists());
    Ok(())
}

#[test]
fn an_unlisted_table_is_deleted_without_being_read() -> Result<()> {
    let dir = tempfile::tempdir()?;
    three_writes(dir.path())?;
    fs::write(table(dir.path(), 99), b"not a table")?;
    assert_eq!(open(dir.path())?.len()?, 3);
    assert!(!table(dir.path(), 99).exists());
    Ok(())
}

#[test]
fn a_missing_live_table_refuses_to_open() -> Result<()> {
    let dir = tempfile::tempdir()?;
    three_writes(dir.path())?;
    fs::remove_file(table(dir.path(), 1))?;
    assert!(matches!(open(dir.path()), Err(Error::Corruption(_))));
    Ok(())
}

/// Damage to the last edit looks like a torn write, but here the flush had
/// finished and the log is gone. Treating table 2 as a leftover would delete
/// the only copy of `b`.
#[test]
fn a_damaged_last_edit_refuses_to_open_and_deletes_nothing() -> Result<()> {
    let dir = tempfile::tempdir()?;
    three_writes(dir.path())?;
    let path = dir.path().join("MANIFEST");
    let good = fs::read(&path)?;
    let mut bad = good.clone();
    if let Some(last) = bad.last_mut() {
        *last ^= 0xff;
    }
    fs::write(&path, &bad)?;

    let before = snapshot(dir.path())?;
    assert!(matches!(open(dir.path()), Err(Error::Corruption(_))));
    assert_eq!(snapshot(dir.path())?, before);

    fs::write(&path, &good)?;
    assert_eq!(open(dir.path())?.len()?, 3);
    Ok(())
}

#[test]
fn a_database_from_before_the_manifest_still_opens() -> Result<()> {
    let dir = tempfile::tempdir()?;
    three_writes(dir.path())?;
    fs::remove_file(dir.path().join("MANIFEST"))?;

    let mut db = open(dir.path())?;
    assert_eq!(db.len()?, 3);
    db.put(b"d", b"4")?;
    drop(db);

    assert!(dir.path().join("MANIFEST").exists());
    assert_eq!(open(dir.path())?.len()?, 4);
    Ok(())
}

/// Before numbered logs, the first flush came from `wal.log` (log 0) and made
/// table 0. Build that layout and check it still opens, twice.
#[test]
fn a_database_whose_first_table_is_numbered_zero_still_opens() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = open(dir.path())?;
    db.put(b"a", b"1")?; // flushed into table 1 by the next write
    db.put(b"b", b"2")?; // stays in log 2
    drop(db);
    fs::remove_file(dir.path().join("MANIFEST"))?;
    fs::rename(table(dir.path(), 1), table(dir.path(), 0))?;
    fs::rename(dir.path().join("000002.log"), dir.path().join("000001.log"))?;

    let mut db = open(dir.path())?;
    assert_eq!(db.get(b"a")?, Some(b"1".to_vec()));
    assert_eq!(db.get(b"b")?, Some(b"2".to_vec()));
    db.put(b"c", b"3")?;
    drop(db);

    // The manifest written on the first open has to be readable too.
    assert_eq!(open(dir.path())?.len()?, 3);
    Ok(())
}
