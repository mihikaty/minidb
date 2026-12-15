//! Milestone 1 tests. Run with: cargo test -p minidb-storage

use minidb_storage::Db;

#[test]
fn get_missing_key_returns_none() {
    let db = Db::new();
    assert_eq!(db.get(b"nope"), None);
}

#[test]
fn put_then_get() {
    let mut db = Db::new();
    db.put(b"name", b"mihika");
    assert_eq!(db.get(b"name"), Some(b"mihika".to_vec()));
}

#[test]
fn put_overwrites_existing_value() {
    let mut db = Db::new();
    db.put(b"k", b"v1");
    db.put(b"k", b"v2");
    assert_eq!(db.get(b"k"), Some(b"v2".to_vec()));
    assert_eq!(db.len(), 1);
}

#[test]
fn delete_removes_key() {
    let mut db = Db::new();
    db.put(b"k", b"v");
    db.delete(b"k");
    assert_eq!(db.get(b"k"), None);
    assert!(db.is_empty());
}

#[test]
fn delete_missing_key_is_ok() {
    let mut db = Db::new();
    db.delete(b"ghost");
    assert!(db.is_empty());
}

#[test]
fn empty_value_is_allowed() {
    let mut db = Db::new();
    db.put(b"k", b"");
    assert_eq!(db.get(b"k"), Some(Vec::new()));
}

#[test]
fn keys_are_raw_bytes_not_strings() {
    let mut db = Db::new();
    let key = [0xff, 0x00, 0x7f];
    db.put(&key, &[1, 2, 3]);
    assert_eq!(db.get(&key), Some(vec![1, 2, 3]));
}

#[test]
fn scan_returns_sorted_half_open_range() {
    let mut db = Db::new();
    // Insert out of order on purpose.
    for k in ["d", "a", "c", "e", "b"] {
        db.put(k.as_bytes(), k.to_uppercase().as_bytes());
    }

    let got = db.scan(b"b", b"e");
    let want: Vec<(Vec<u8>, Vec<u8>)> = vec![
        (b"b".to_vec(), b"B".to_vec()),
        (b"c".to_vec(), b"C".to_vec()),
        (b"d".to_vec(), b"D".to_vec()),
    ];
    assert_eq!(got, want, "start is inclusive, end is exclusive");
}

#[test]
fn scan_with_start_after_end_is_empty() {
    let mut db = Db::new();
    db.put(b"a", b"1");
    db.put(b"z", b"2");
    assert!(db.scan(b"z", b"a").is_empty());
}

#[test]
fn scan_with_equal_bounds_is_empty() {
    let mut db = Db::new();
    db.put(b"m", b"1");
    assert!(db.scan(b"m", b"m").is_empty());
}

#[test]
fn scan_does_not_return_deleted_keys() {
    let mut db = Db::new();
    db.put(b"a", b"1");
    db.put(b"b", b"2");
    db.put(b"c", b"3");
    db.delete(b"b");
    let keys: Vec<Vec<u8>> = db.scan(b"a", b"z").into_iter().map(|(k, _)| k).collect();
    assert_eq!(keys, vec![b"a".to_vec(), b"c".to_vec()]);
}
