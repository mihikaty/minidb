//! Task 1 tests, updated for the Task 2 API (`open(path)` and `Result`).
//! Run with: cargo test -p minidb-storage

use minidb_storage::{Db, Result};
use tempfile::TempDir;

/// Opens a database in a fresh temporary directory. The `TempDir` is
/// returned too because the directory is deleted when it's dropped, so the
/// test has to keep it alive.
fn open_temp() -> (TempDir, Db) {
    let dir = tempfile::tempdir().expect("create temp dir");
    let db = Db::open(dir.path()).expect("open db");
    (dir, db)
}

#[test]
fn get_missing_key_returns_none() -> Result<()> {
    let (_dir, db) = open_temp();
    assert_eq!(db.get(b"nope")?, None);
    Ok(())
}

#[test]
fn put_then_get() -> Result<()> {
    let (_dir, mut db) = open_temp();
    db.put(b"name", b"mihika")?;
    assert_eq!(db.get(b"name")?, Some(b"mihika".to_vec()));
    Ok(())
}

#[test]
fn put_overwrites_existing_value() -> Result<()> {
    let (_dir, mut db) = open_temp();
    db.put(b"k", b"v1")?;
    db.put(b"k", b"v2")?;
    assert_eq!(db.get(b"k")?, Some(b"v2".to_vec()));
    assert_eq!(db.len()?, 1);
    Ok(())
}

#[test]
fn delete_removes_key() -> Result<()> {
    let (_dir, mut db) = open_temp();
    db.put(b"k", b"v")?;
    db.delete(b"k")?;
    assert_eq!(db.get(b"k")?, None);
    assert!(db.is_empty()?);
    Ok(())
}

#[test]
fn delete_missing_key_is_ok() -> Result<()> {
    let (_dir, mut db) = open_temp();
    db.delete(b"ghost")?;
    assert!(db.is_empty()?);
    Ok(())
}

#[test]
fn empty_value_is_allowed() -> Result<()> {
    let (_dir, mut db) = open_temp();
    db.put(b"k", b"")?;
    assert_eq!(db.get(b"k")?, Some(Vec::new()));
    Ok(())
}

#[test]
fn keys_are_raw_bytes_not_strings() -> Result<()> {
    let (_dir, mut db) = open_temp();
    let key = [0xff, 0x00, 0x7f];
    db.put(&key, &[1, 2, 3])?;
    assert_eq!(db.get(&key)?, Some(vec![1, 2, 3]));
    Ok(())
}

#[test]
fn scan_returns_sorted_half_open_range() -> Result<()> {
    let (_dir, mut db) = open_temp();
    // Insert out of order on purpose.
    for k in ["d", "a", "c", "e", "b"] {
        db.put(k.as_bytes(), k.to_uppercase().as_bytes())?;
    }

    let got = db.scan(b"b", b"e")?.collect::<Result<Vec<_>>>()?;
    let want: Vec<(Vec<u8>, Vec<u8>)> = vec![
        (b"b".to_vec(), b"B".to_vec()),
        (b"c".to_vec(), b"C".to_vec()),
        (b"d".to_vec(), b"D".to_vec()),
    ];
    assert_eq!(got, want, "start is inclusive, end is exclusive");
    Ok(())
}

#[test]
fn scan_with_start_after_end_is_empty() -> Result<()> {
    let (_dir, mut db) = open_temp();
    db.put(b"a", b"1")?;
    db.put(b"z", b"2")?;
    assert!(db.scan(b"z", b"a")?.next().is_none());
    Ok(())
}

#[test]
fn scan_with_equal_bounds_is_empty() -> Result<()> {
    let (_dir, mut db) = open_temp();
    db.put(b"m", b"1")?;
    assert!(db.scan(b"m", b"m")?.next().is_none());
    Ok(())
}

#[test]
fn scan_does_not_return_deleted_keys() -> Result<()> {
    let (_dir, mut db) = open_temp();
    db.put(b"a", b"1")?;
    db.put(b"b", b"2")?;
    db.put(b"c", b"3")?;
    db.delete(b"b")?;
    let keys = db
        .scan(b"a", b"z")?
        .map(|entry| entry.map(|(k, _)| k))
        .collect::<Result<Vec<_>>>()?;
    assert_eq!(keys, vec![b"a".to_vec(), b"c".to_vec()]);
    Ok(())
}
