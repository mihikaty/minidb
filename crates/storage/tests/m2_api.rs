//! Task 2.1 tests: opening a database and the size limits.

use minidb_storage::{Db, Error};

#[test]
fn open_creates_a_missing_directory() {
    let parent = tempfile::tempdir().unwrap();
    let path = parent.path().join("nested").join("db");
    assert!(!path.exists());

    let db = Db::open(&path).unwrap();
    assert!(path.is_dir());
    assert_eq!(db.path(), path);
}

#[test]
fn open_an_existing_directory_works() {
    let dir = tempfile::tempdir().unwrap();
    Db::open(dir.path()).unwrap();
    Db::open(dir.path()).unwrap();
}

#[test]
fn open_fails_cleanly_when_path_is_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("not-a-dir");
    std::fs::write(&file, b"hello").unwrap();

    assert!(matches!(Db::open(&file), Err(Error::Io(_))));
}

#[test]
fn oversized_key_is_rejected_and_nothing_is_written() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Db::open(dir.path()).unwrap();
    let key = vec![b'k'; 64 * 1024 + 1];

    let err = db.put(&key, b"v").unwrap_err();
    assert!(matches!(err, Error::TooLarge { what: "key", .. }), "{err}");
    assert!(db.is_empty().unwrap());
    assert!(matches!(db.delete(&key), Err(Error::TooLarge { .. })));
}

#[test]
fn oversized_value_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Db::open(dir.path()).unwrap();
    let value = vec![0u8; 16 * 1024 * 1024 + 1];

    let err = db.put(b"k", &value).unwrap_err();
    assert!(
        matches!(err, Error::TooLarge { what: "value", .. }),
        "{err}"
    );
    assert!(db.is_empty().unwrap());
}

#[test]
fn keys_and_values_at_exactly_the_limit_are_accepted() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Db::open(dir.path()).unwrap();
    let key = vec![b'k'; 64 * 1024];
    let value = vec![0u8; 16 * 1024 * 1024];

    db.put(&key, &value).unwrap();
    assert_eq!(db.get(&key).unwrap().map(|v| v.len()), Some(value.len()));
}

#[test]
fn errors_have_readable_messages() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Db::open(dir.path()).unwrap();
    let err = db.put(&vec![0; 70_000], b"v").unwrap_err();
    assert_eq!(
        err.to_string(),
        "key is 70000 bytes, over the 65536-byte limit"
    );
}
