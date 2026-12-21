//! Task 4.3: reading and writing from several threads while compactions run in
//! the background. Exact interleavings are tested in
//! `src/db/compaction/tests.rs`; this is the unscripted version.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::RwLock;
use std::thread;
use std::time::Duration;

use minidb_storage::{Db, Options, Result, SyncMode};

const KEYS: u32 = 50;

fn open(dir: &Path) -> Result<Db> {
    let options = Options {
        sync: SyncMode::OsDecides,
        memtable_limit: 2000,
    };
    Db::open_with(dir, options)
}

fn key(i: u32) -> Vec<u8> {
    format!("key{i:03}").into_bytes()
}

fn value(round: u32) -> Vec<u8> {
    format!("{round:08}|").repeat(5).into_bytes()
}

fn round_of(value: &[u8]) -> u32 {
    let text = std::str::from_utf8(value).unwrap();
    let round = text[..8].parse().unwrap();
    assert_eq!(value, self::value(round), "garbled value");
    round
}

/// How many times the oldest table has been replaced is a rough count of the
/// compactions, seen from outside.
fn lowest_table(dir: &Path) -> Option<String> {
    let entries = std::fs::read_dir(dir).unwrap();
    entries
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|name| name.ends_with(".sst"))
        .min()
}

/// Fails to compile if `Db` can't be shared between threads.
#[test]
fn db_is_send_and_sync() {
    fn check<T: Send + Sync>() {}
    check::<Db>();
}

/// One writer overwrites every key round after round, and in odd rounds deletes
/// a third of them first. That gives readers something exact to check: a round
/// is written under one lock, so any scan must see one single round for every
/// key, and never an older round than the scan before it.
#[test]
fn readers_see_consistent_data_while_compactions_run() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = RwLock::new(open(dir.path())?);
    let done = AtomicBool::new(false);
    let write_round = |round: u32| -> Result<()> {
        let mut db = db.write().unwrap();
        for i in 0..KEYS {
            if round % 2 == 1 && i % 3 == 0 {
                db.delete(&key(i))?;
            } else {
                db.put(&key(i), &value(round))?;
            }
        }
        Ok(())
    };
    let present = |round: u32| (0..KEYS).filter(move |i| round.is_multiple_of(2) || i % 3 != 0);
    write_round(0)?;

    let mut compactions = 0;
    thread::scope(|scope| {
        for reader in 0..3u32 {
            let (db, done) = (&db, &done);
            scope.spawn(move || {
                let mut newest = 0;
                let mut n = reader;
                while !done.load(Ordering::Relaxed) {
                    let db = db.read().unwrap();
                    let all: Vec<_> = db
                        .scan(b"", &[0xff])
                        .unwrap()
                        .collect::<Result<_>>()
                        .unwrap();
                    let round = round_of(&all[0].1);
                    assert!(round >= newest, "went back from {newest} to {round}");
                    newest = round;
                    let expected: Vec<_> = present(round).map(|i| (key(i), value(round))).collect();
                    assert_eq!(all, expected, "round {round}");

                    // Lookups go through a different path than scans. The tables
                    // may be swapped between these, but the answer can't change.
                    for _ in 0..20 {
                        n = (n + 7) % KEYS;
                        let want = present(round).any(|i| i == n).then(|| value(round));
                        assert_eq!(db.get(&key(n)).unwrap(), want, "round {round}");
                    }
                    drop(db);
                    // An `RwLock` may prefer readers and starve the writer.
                    thread::sleep(Duration::from_micros(200));
                }
            });
        }

        let mut lowest = None;
        for round in 1..=400 {
            write_round(round).unwrap();
            let now = lowest_table(dir.path());
            if now != lowest {
                compactions += 1;
                lowest = now;
            }
        }
        done.store(true, Ordering::Relaxed);
    });
    assert!(compactions > 20, "only {compactions} compactions");

    drop(db);
    let db = open(dir.path())?;
    assert_eq!(db.len()?, KEYS as usize);
    for i in 0..KEYS {
        assert_eq!(db.get(&key(i))?, Some(value(400)));
    }
    Ok(())
}

/// Close at whatever moment the last write happens to be, over and over, on the
/// same directory.
#[test]
fn closing_at_any_moment_loses_nothing() -> Result<()> {
    let dir = tempfile::tempdir()?;
    for round in 0..100u32 {
        let mut db = open(dir.path())?;
        if round > 0 {
            for i in 0..KEYS {
                assert_eq!(db.get(&key(i))?, Some(value(round - 1)), "round {round}");
            }
        }
        for _ in 0..1 + round % 5 {
            for i in 0..KEYS {
                db.put(&key(i), &value(round))?;
            }
        }
    }
    let db = open(dir.path())?;
    db.wait_for_compaction()?;
    let leftovers = std::fs::read_dir(dir.path())?
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|name| name.ends_with(".tmp"));
    assert_eq!(leftovers.count(), 0);
    Ok(())
}
