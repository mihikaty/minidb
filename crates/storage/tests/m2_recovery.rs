//! Task 2.3 and 2.4 tests: writes reach the log, and reopening the database
//! replays it, including after the kinds of damage a crash can leave.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use minidb_storage::{Db, Error, Options, Recovery, SyncMode};

fn wal_path(dir: &Path) -> PathBuf {
    dir.join("000001.log")
}

/// Writes `n` keys (key00..), closes the database, and returns the size of
/// the log after each write, so tests can cut it at record boundaries.
fn write_keys(dir: &Path, n: usize) -> Vec<u64> {
    let mut db = Db::open(dir).unwrap();
    let mut sizes = Vec::new();
    for i in 0..n {
        db.put(
            format!("key{i:02}").as_bytes(),
            format!("value{i}").as_bytes(),
        )
        .unwrap();
        sizes.push(fs::metadata(wal_path(dir)).unwrap().len());
    }
    sizes
}

fn keys_present(db: &Db) -> Vec<String> {
    db.scan(b"", &[0xff])
        .unwrap()
        .map(|entry| String::from_utf8(entry.unwrap().0).unwrap())
        .collect()
}

fn expected_keys(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("key{i:02}")).collect()
}

// ---------- 2.3: every write reaches the log ----------

#[test]
fn data_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut db = Db::open(dir.path()).unwrap();
        db.put(b"a", b"1").unwrap();
        db.put(b"b", b"2").unwrap();
        db.put(b"a", b"3").unwrap(); // overwrite
        db.delete(b"b").unwrap();
        db.put(b"c", b"4").unwrap();
    } // dropped: file and lock closed

    let db = Db::open(dir.path()).unwrap();
    assert_eq!(db.get(b"a").unwrap(), Some(b"3".to_vec()));
    assert_eq!(db.get(b"b").unwrap(), None);
    assert_eq!(db.get(b"c").unwrap(), Some(b"4".to_vec()));
    assert_eq!(
        db.recovery(),
        Recovery {
            records: 5,
            truncated_bytes: 0
        }
    );
}

#[test]
fn reopen_many_times_keeps_everything() {
    let dir = tempfile::tempdir().unwrap();
    for round in 0..5 {
        let mut db = Db::open(dir.path()).unwrap();
        assert_eq!(db.len().unwrap(), round * 10);
        for i in 0..10 {
            db.put(format!("r{round}-{i}").as_bytes(), b"v").unwrap();
        }
    }
    assert_eq!(Db::open(dir.path()).unwrap().len().unwrap(), 50);
}

#[test]
fn os_decides_mode_also_survives_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let options = Options {
        sync: SyncMode::OsDecides,
        ..Options::default()
    };
    {
        let mut db = Db::open_with(dir.path(), options).unwrap();
        db.put(b"k", b"v").unwrap();
    }
    let db = Db::open_with(dir.path(), options).unwrap();
    assert_eq!(db.get(b"k").unwrap(), Some(b"v".to_vec()));
}

#[test]
fn rejected_write_is_not_logged() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut db = Db::open(dir.path()).unwrap();
        db.put(&vec![0; 70_000], b"too big").unwrap_err();
    }
    assert_eq!(fs::metadata(wal_path(dir.path())).unwrap().len(), 0);
}

#[test]
fn second_open_of_same_directory_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let _first = Db::open(dir.path()).unwrap();
    assert!(matches!(Db::open(dir.path()), Err(Error::Locked(_))));
}

#[test]
fn lock_is_released_when_db_is_dropped() {
    let dir = tempfile::tempdir().unwrap();
    drop(Db::open(dir.path()).unwrap());
    Db::open(dir.path()).unwrap();
}

// ---------- 2.4: replay after crash damage ----------

#[test]
fn cut_at_every_byte_keeps_every_complete_record() {
    // Simulates a crash at every possible point while writing the last
    // records: the file is cut to each length in turn.
    let base = tempfile::tempdir().unwrap();
    let source = base.path().join("source");
    let sizes = write_keys(&source, 5);
    let full = fs::read(wal_path(&source)).unwrap();

    for cut in 0..=full.len() {
        let dir = base.path().join(format!("cut{cut}"));
        fs::create_dir(&dir).unwrap();
        fs::write(wal_path(&dir), &full[..cut]).unwrap();

        let complete = sizes.iter().filter(|&&end| end as usize <= cut).count();
        let db = Db::open(&dir).unwrap();
        assert_eq!(keys_present(&db), expected_keys(complete), "cut at {cut}");

        let kept = sizes.get(complete.wrapping_sub(1)).copied().unwrap_or(0);
        assert_eq!(db.recovery().truncated_bytes, cut as u64 - kept);
        drop(db);
        // The torn bytes were cut off for good.
        assert_eq!(fs::metadata(wal_path(&dir)).unwrap().len(), kept);
    }
}

#[test]
fn writes_after_a_torn_tail_are_readable() {
    // Without truncating the torn tail on open, the next write would land
    // after the garbage, and the log would be unreadable from then on.
    let dir = tempfile::tempdir().unwrap();
    write_keys(dir.path(), 3);
    let len = fs::metadata(wal_path(dir.path())).unwrap().len();
    OpenOptions::new()
        .write(true)
        .open(wal_path(dir.path()))
        .unwrap()
        .set_len(len - 3)
        .unwrap();

    {
        let mut db = Db::open(dir.path()).unwrap();
        db.put(b"after", b"crash").unwrap();
    }
    let db = Db::open(dir.path()).unwrap();
    assert_eq!(db.len().unwrap(), 3); // key00, key01, after
    assert_eq!(db.get(b"after").unwrap(), Some(b"crash".to_vec()));
}

#[test]
fn garbled_last_record_is_cut_off() {
    // The last record is the right length but its bytes are wrong: a crash
    // saved only some of them.
    let dir = tempfile::tempdir().unwrap();
    let sizes = write_keys(dir.path(), 3);
    let mut data = fs::read(wal_path(dir.path())).unwrap();
    let last = data.len() - 1;
    data[last] ^= 0xff;
    fs::write(wal_path(dir.path()), &data).unwrap();

    let db = Db::open(dir.path()).unwrap();
    assert_eq!(keys_present(&db), expected_keys(2));
    assert_eq!(db.recovery().truncated_bytes, sizes[2] - sizes[1]);
}

#[test]
fn zero_bytes_at_the_end_are_cut_off() {
    let dir = tempfile::tempdir().unwrap();
    write_keys(dir.path(), 3);
    OpenOptions::new()
        .append(true)
        .open(wal_path(dir.path()))
        .unwrap()
        .write_all(&[0u8; 4096])
        .unwrap();

    let db = Db::open(dir.path()).unwrap();
    assert_eq!(keys_present(&db), expected_keys(3));
    assert_eq!(db.recovery().truncated_bytes, 4096);
}

#[test]
fn corruption_in_the_middle_refuses_to_open() {
    let dir = tempfile::tempdir().unwrap();
    let sizes = write_keys(dir.path(), 5);
    let mut data = fs::read(wal_path(dir.path())).unwrap();
    // Damage the value inside the second record.
    data[sizes[1] as usize - 1] ^= 0xff;
    fs::write(wal_path(dir.path()), &data).unwrap();

    let err = Db::open(dir.path()).unwrap_err();
    assert!(matches!(err, Error::Corruption(_)), "{err}");
    // The log was left alone so it can be inspected or repaired.
    assert_eq!(fs::read(wal_path(dir.path())).unwrap(), data);
}

#[test]
fn bad_length_in_the_middle_refuses_to_open() {
    // A damaged length field that claims more bytes than are left looks like
    // a torn write, but valid records follow it, so it isn't one.
    let dir = tempfile::tempdir().unwrap();
    let sizes = write_keys(dir.path(), 5);
    let mut data = fs::read(wal_path(dir.path())).unwrap();
    let second = sizes[0] as usize;
    let huge = (data.len() as u32) * 2;
    data[second + 4..second + 8].copy_from_slice(&huge.to_le_bytes());
    fs::write(wal_path(dir.path()), &data).unwrap();

    let err = Db::open(dir.path()).unwrap_err();
    assert!(matches!(err, Error::Corruption(_)), "{err}");
}

#[test]
fn sequence_numbers_continue_across_restarts() {
    // If numbering restarted at 1, replay would see the sequence go
    // backwards and report corruption.
    let dir = tempfile::tempdir().unwrap();
    for _ in 0..3 {
        let mut db = Db::open(dir.path()).unwrap();
        db.put(b"k", b"v").unwrap();
    }
    assert_eq!(Db::open(dir.path()).unwrap().recovery().records, 3);
}
