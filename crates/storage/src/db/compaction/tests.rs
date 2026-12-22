use std::collections::BTreeMap;
use std::path::Path;

use proptest::prelude::*;

use super::*;
use crate::db::tests::{assert_only_live_files, pairs, small};
use crate::db::Db;
use crate::manifest::Manifest;

type Model = BTreeMap<Vec<u8>, Vec<u8>>;

/// Flush the memtable now, and wait for the compaction if that fills level 0.
fn flush(db: &mut Db) -> Result<()> {
    db.flush()?;
    db.wait_for_compaction()
}

fn ids(tables: &[Table]) -> Vec<u64> {
    tables.iter().map(|t| t.id).collect()
}

/// What reads rely on: level 1 is in key order without overlaps, and it holds
/// no tombstones.
fn check_level1(db: &Db) -> Result<()> {
    let mut previous: Option<Vec<u8>> = None;
    for table in &db.shared.levels().l1 {
        assert!(table.reader.entries() > 0, "empty table {}", table.id);
        for entry in table.reader.range(&[], None) {
            let (key, value) = entry?;
            assert!(previous.is_none_or(|p| p < key), "level 1 out of order");
            assert!(value.is_some(), "level 1 holds a tombstone");
            previous = Some(key);
        }
    }
    Ok(())
}

#[test]
fn the_fourth_flush_moves_everything_to_level_1() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = Db::open_with(dir.path(), small(1000))?;
    for i in 0..4u8 {
        assert_eq!(ids(&db.shared.levels().l0).len(), usize::from(i));
        db.put(b"same", &[i])?;
        db.put(&[b'k', i], b"v")?;
        flush(&mut db)?;
    }
    assert_eq!(ids(&db.shared.levels().l0), []);
    assert_eq!(ids(&db.shared.levels().l1), [5]);
    // One version of "same" is left, and it's the newest.
    assert_eq!(db.shared.levels().l1[0].reader.entries(), 5);
    assert_eq!(db.get(b"same")?, Some(vec![3]));
    assert_only_live_files(&db)?;

    // The levels are remembered across a reopen.
    drop(db);
    let db = Db::open(dir.path())?;
    assert_eq!(ids(&db.shared.levels().l0), []);
    assert_eq!(ids(&db.shared.levels().l1), [5]);
    assert_eq!(db.len()?, 5);
    Ok(())
}

/// Level 1 ends up as [a, b] [c, d] ... with one table per two keys.
fn six_level1_tables(dir: &Path) -> Result<Db> {
    let mut db = Db::open_with(dir, small(4))?;
    for pair in [b"ab", b"cd", b"ef", b"gh", b"ij", b"kl"] {
        for key in pair {
            db.memtable.insert(vec![*key], Some(b"1".to_vec()));
        }
    }
    for _ in 0..3 {
        flush(&mut db)?;
        db.memtable.insert(b"a".to_vec(), Some(b"1".to_vec()));
    }
    flush(&mut db)?;
    assert_eq!(db.shared.levels().l1.len(), 6);
    check_level1(&db)?;
    Ok(db)
}

#[test]
fn only_overlapping_level_1_tables_are_rewritten() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = six_level1_tables(dir.path())?;
    let before = ids(&db.shared.levels().l1);

    // Level 0 covers d..=f: the second and third tables, and no others.
    for key in [b"d", b"e", b"f", b"e"] {
        db.memtable.insert(key.to_vec(), Some(b"2".to_vec()));
        flush(&mut db)?;
    }
    let after = ids(&db.shared.levels().l1);
    assert_eq!(after.len(), 6);
    for i in 0..6 {
        let rewritten = i == 1 || i == 2;
        assert_eq!(after[i] != before[i], rewritten, "table {i}");
    }
    check_level1(&db)?;
    assert_eq!(db.get(b"c")?, Some(b"1".to_vec()));
    assert_eq!(db.get(b"d")?, Some(b"2".to_vec()));
    Ok(())
}

#[test]
fn a_lookup_reads_at_most_one_level_1_table() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = six_level1_tables(dir.path())?;
    let reads = |db: &Db| -> u64 {
        db.shared
            .levels()
            .l1
            .iter()
            .map(|t| t.reader.block_reads())
            .sum()
    };
    for key in [&b"a"[..], b"d", b"l"] {
        let before = reads(&db);
        db.get(key)?;
        assert_eq!(reads(&db), before + 1, "{key:?}");
    }
    // Absent keys inside a table's range: the index points at a block, but the
    // bloom filter usually answers first, so at most one block is read.
    for key in [&b"aa"[..], b"dd"] {
        let before = reads(&db);
        assert_eq!(db.get(key)?, None);
        assert!(reads(&db) <= before + 1, "{key:?}");
    }
    let before = reads(&db);
    assert_eq!(db.get(b"z")?, None); // past every table
    assert_eq!(reads(&db), before);

    // A short scan doesn't touch the tables after its end.
    assert_eq!(db.scan(b"c", b"d")?.count(), 1);
    assert_eq!(reads(&db), before + 1);
    Ok(())
}

/// Acceptance (4.4): lookups for absent keys skip at least 95% of the tables
/// they ask, because the bloom filter answers before any block is read.
#[test]
fn absent_keys_skip_almost_every_table() -> Result<()> {
    const KEYS: u32 = 6000;
    let key = |i: u32| format!("key{i:06}").into_bytes();
    // Visits 0..KEYS in a scrambled order (7919 is prime, so no repeats).
    // Every table then spans the whole key range, so without a filter the
    // index would send every lookup to a block.
    let scrambled = |i: u32| (i * 7919) % KEYS;

    let dir = tempfile::tempdir()?;
    let mut db = Db::open_with(dir.path(), small(20_000))?;
    for i in 0..KEYS {
        db.put(&key(2 * scrambled(i)), b"value")?;
    }
    flush(&mut db)?;
    // Two more flushes of every tenth key, so level 0 has more tables to ask.
    for round in 0..2 {
        for i in (round..KEYS).step_by(10) {
            db.put(&key(2 * scrambled(i)), b"newer")?;
        }
        flush(&mut db)?;
    }
    let levels = db.shared.levels();
    let l0 = levels.l0.len() as u64;
    assert!((2..4).contains(&l0), "{l0} level 0 tables");
    assert!(levels.l1.len() >= 3, "{} level 1 tables", levels.l1.len());

    let tables = || levels.l0.iter().chain(&levels.l1);
    let lookups = || -> u64 { tables().map(|t| t.reader.lookups()).sum() };
    let skips = || -> u64 { tables().map(|t| t.reader.filter_skips()).sum() };
    let (lookups_before, skips_before) = (lookups(), skips());

    // Odd keys sit between real ones, so every key range covers them.
    for i in 0..KEYS - 1 {
        assert_eq!(db.get(&key(2 * i + 1))?, None);
    }
    let asked = lookups() - lookups_before;
    let skipped = skips() - skips_before;
    // Each lookup asks every level 0 table and one level 1 table.
    assert_eq!(asked, (l0 + 1) * u64::from(KEYS - 1));
    assert!(
        skipped * 100 >= asked * 95,
        "skipped {skipped} of {asked} tables"
    );

    // Present keys are still found, whichever level holds them.
    assert_eq!(db.get(&key(2 * scrambled(0)))?, Some(b"newer".to_vec()));
    assert_eq!(db.get(&key(2 * scrambled(5)))?, Some(b"value".to_vec()));
    Ok(())
}

/// A database from before Task 4.4 has tables without filters. They are read
/// as they are, and compaction replaces them with tables that have one.
#[test]
fn old_tables_without_filters_are_read_and_then_compacted_away() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut writer = sst::Writer::create_v1(&dir.path().join("000001.sst"))?;
    writer.add(b"a", Some(b"old"))?;
    writer.add(b"b", None)?;
    writer.add(b"c", Some(b"old"))?;
    writer.finish(3)?;

    let mut db = Db::open_with(dir.path(), small(1000))?;
    assert!(!db.shared.levels().l0[0].reader.has_filter());
    assert_eq!(db.get(b"a")?, Some(b"old".to_vec()));
    assert_eq!(db.get(b"b")?, None);

    for i in 0..3u8 {
        db.put(&[b'd', i], b"new")?;
        flush(&mut db)?;
    }
    let levels = db.shared.levels();
    assert!(levels.l0.is_empty());
    assert!(levels.l1.iter().all(|t| t.reader.has_filter()));
    assert_eq!(db.get(b"a")?, Some(b"old".to_vec()));
    assert_eq!(db.get(b"c")?, Some(b"old".to_vec()));
    assert_eq!(db.len()?, 5);
    assert!(!dir.path().join("000001.sst").exists());
    assert_only_live_files(&db)?;
    Ok(())
}

/// A tombstone must reach the old value in level 1 before it is dropped.
#[test]
fn a_deleted_key_does_not_come_back() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = six_level1_tables(dir.path())?;
    db.delete(b"c")?;
    flush(&mut db)?;
    for _ in 0..2 {
        db.put(b"d", b"2")?;
        flush(&mut db)?;
        assert_eq!(db.get(b"c")?, None);
    }
    db.put(b"d", b"3")?;
    flush(&mut db)?;
    assert!(db.shared.levels().l0.is_empty());
    check_level1(&db)?;
    assert_eq!(db.get(b"c")?, None);
    drop(db);
    assert_eq!(Db::open(dir.path())?.get(b"c")?, None);
    Ok(())
}

/// With every key deleted there is no table left to carry the newest sequence
/// number, so the manifest has to.
#[test]
fn deleting_everything_leaves_no_tables_but_keeps_the_numbering() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = Db::open_with(dir.path(), small(1000))?;
    for _ in 0..2 {
        db.put(b"k", b"v")?;
        flush(&mut db)?;
        db.delete(b"k")?;
        flush(&mut db)?;
    }
    let next_seq = db.next_seq;
    assert_eq!(files::list(dir.path())?.tables.len(), 0);
    drop(db);

    let db = Db::open(dir.path())?;
    assert!(db.is_empty()?);
    assert_eq!(db.next_seq, next_seq);
    Ok(())
}

#[test]
fn a_crash_at_any_compaction_step_loses_nothing() -> Result<()> {
    for step in [
        Step::OutputUnfinished,
        Step::OutputsWritten,
        Step::OutputRenamed,
        Step::OutputsRenamed,
        Step::SwapRecorded,
        Step::InputDeleted,
    ] {
        let dir = tempfile::tempdir()?;
        let mut db = Db::open_with(dir.path(), small(40))?;
        let mut model = Model::new();
        let mut write = |db: &mut Db, i: u32| -> Result<()> {
            let key = format!("k{:02}", i * 7 % 30).into_bytes();
            if i % 5 == 4 {
                db.delete(&key)?;
                model.remove(&key);
            } else {
                let value = format!("value {i}").into_bytes();
                db.put(&key, &value)?;
                model.insert(key, value);
            }
            Ok(())
        };

        // Compact a few times first, so level 1 takes part too.
        let mut i = 0;
        while db.shared.levels().l1.len() < 3 {
            write(&mut db, i)?;
            i += 1;
        }
        db.shared.crash_at(step);
        while write(&mut db, i).is_ok() {
            i += 1;
        }
        assert!(matches!(db.put(b"x", b"y"), Err(Error::Poisoned)));
        assert_eq!(pairs(&db)?, model, "{step:?}: before reopening");
        drop(db);

        let mut db = Db::open_with(dir.path(), small(40))?;
        assert_eq!(pairs(&db)?, model, "{step:?}: after reopening");
        assert_only_live_files(&db)?;
        check_level1(&db)?;

        // The recovered database keeps working through more compactions.
        for i in 0..100u32 {
            let key = format!("k{:02}", i % 30).into_bytes();
            db.put(&key, b"after")?;
            model.insert(key, b"after".to_vec());
        }
        assert_eq!(pairs(&db)?, model, "{step:?}: later");
        assert_only_live_files(&db)?;
        check_level1(&db)?;
    }
    Ok(())
}

/// Cut the manifest at every byte of the edit that swaps the tables. Both sets
/// of files are still there, and each cut must pick one of them whole.
#[test]
fn a_torn_swap_loses_nothing() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let manifest = dir.path().join("MANIFEST");
    let mut db = six_level1_tables(dir.path())?;
    for key in [b"a", b"f"] {
        db.put(key, b"2")?;
        flush(&mut db)?;
    }
    db.delete(b"c")?;
    flush(&mut db)?;
    db.put(b"l", b"2")?;
    db.shared.pause_at(Some(Step::OutputsWritten));
    db.flush()?; // level 0 is full, but the swap can't happen yet
    let model = pairs(&db)?;
    let before = fs::read(&manifest)?.len();
    db.shared.crash_at(Step::SwapRecorded);
    db.shared.pause_at(None);
    assert!(db.wait_for_compaction().is_err());
    drop(db);
    let after = fs::read(&manifest)?.len();
    assert!(after > before);

    for cut in before..=after {
        let copy = tempfile::tempdir()?;
        for entry in fs::read_dir(dir.path())? {
            let entry = entry?;
            fs::copy(entry.path(), copy.path().join(entry.file_name()))?;
        }
        let bytes = fs::read(&manifest)?;
        fs::write(copy.path().join("MANIFEST"), &bytes[..cut])?;

        // Look at the manifest directly, because opening the database starts the
        // compaction again and `db` might already show its result.
        let manifest = Manifest::open(copy.path(), std::iter::empty())?;
        let waiting = manifest.tables().len() - manifest.level1().len();
        assert_eq!(waiting, if cut == after { 0 } else { 4 }, "cut at {cut}");
        drop(manifest);

        let mut db = Db::open_with(copy.path(), small(4))?;
        assert_eq!(pairs(&db)?, model, "cut at {cut}");
        assert_only_live_files(&db)?;
        db.put(b"later", b"x")?;
        flush(&mut db)?;
        assert_eq!(pairs(&db)?.len(), model.len() + 1, "cut at {cut}");
    }
    Ok(())
}

/// Merging a damaged table would turn lost keys into a clean-looking result, so
/// compaction has to stop and leave every file alone.
#[test]
fn a_damaged_input_stops_compaction() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = Db::open_with(dir.path(), small(1000))?;
    for key in [b"a", b"b", b"c"] {
        db.put(key, b"1")?;
        flush(&mut db)?;
    }
    let path = table_path(dir.path(), 2);
    let mut bytes = fs::read(&path)?;
    bytes[0] ^= 0xff;
    fs::write(&path, &bytes)?;

    db.put(b"d", b"1")?;
    db.flush()?; // the flush itself is fine
    while !db.shared.has_failed() {
        std::thread::yield_now();
    }
    // The next write is told why, and it doesn't happen.
    assert!(matches!(db.put(b"e", b"1"), Err(Error::Corruption(_))));
    assert!(matches!(db.put(b"e", b"1"), Err(Error::Poisoned)));
    assert!(matches!(db.wait_for_compaction(), Err(Error::Poisoned)));
    assert_eq!(db.get(b"e")?, None);
    drop(db);
    let db = Db::open(dir.path())?;
    assert_eq!(ids(&db.shared.levels().l0), [1, 2, 3, 4]);
    // Table 4 is asked first, so only lookups that reach table 2 fail.
    assert_eq!(db.get(b"d")?, Some(b"1".to_vec()));
    assert!(matches!(db.get(b"b"), Err(Error::Corruption(_))));
    Ok(())
}

/// Level 0 is full of a, b, c, d (and an old value of "same"), and the merge has
/// been stopped right before it would swap the tables.
fn paused_before_the_swap(dir: &Path) -> Result<Db> {
    let mut db = Db::open_with(dir, small(1000))?;
    db.shared.pause_at(Some(Step::OutputsWritten));
    for key in [b"a", b"b", b"c", b"d"] {
        db.put(key, b"old")?;
        db.put(b"same", key)?;
        db.flush()?;
    }
    while !db.shared.is_paused() {
        std::thread::yield_now();
    }
    Ok(db)
}

/// The case the whole design is about: writes, deletes and flushes land while a
/// merge of older tables is running. None of them may be undone by its result.
#[test]
fn flushes_during_a_compaction_stay_on_top_of_its_result() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = paused_before_the_swap(dir.path())?;
    db.put(b"a", b"new")?;
    db.delete(b"b")?;
    db.flush()?;
    db.put(b"same", b"new")?;
    db.flush()?;
    db.put(b"e", b"new")?; // still in the memtable
    let model = pairs(&db)?;
    assert_eq!(model.len(), 5);
    assert_eq!(model.get(&b"a"[..]), Some(&b"new".to_vec()));
    assert_eq!(ids(&db.shared.levels().l0), [1, 2, 3, 4, 5, 6]);

    db.shared.pause_at(None);
    db.wait_for_compaction()?;
    // The merged table is numbered after the flushes that overtook it.
    assert_eq!(ids(&db.shared.levels().l0), [5, 6]);
    assert_eq!(ids(&db.shared.levels().l1), [7]);
    assert_eq!(pairs(&db)?, model);
    assert_eq!(db.get(b"b")?, None);
    assert_only_live_files(&db)?;

    drop(db);
    let db = Db::open(dir.path())?;
    assert_eq!(ids(&db.shared.levels().l0), [5, 6]);
    assert_eq!(pairs(&db)?, model);
    Ok(())
}

/// A scan that has started keeps its tables, even after a compaction has
/// replaced them and deleted the files.
#[test]
fn a_scan_survives_a_compaction_finishing_under_it() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = paused_before_the_swap(dir.path())?;
    let expected = pairs(&db)?;
    let snapshot = db.shared.levels();
    let mut scan = db.scan(b"", &[0xff])?;
    let first = scan.next().transpose()?;
    assert_eq!(first, Some((b"a".to_vec(), b"old".to_vec())));

    db.shared.pause_at(None);
    db.wait_for_compaction()?;
    for id in 1..=4 {
        assert!(!table_path(dir.path(), id).exists());
    }

    let rest: Model = scan.collect::<Result<_>>()?;
    assert_eq!(rest.len(), expected.len() - 1);
    assert!(rest.iter().all(|(k, v)| expected.get(k) == Some(v)));
    // The old set as a whole still answers, and so does the new one.
    assert_eq!(ids(&snapshot.l0), [1, 2, 3, 4]);
    assert_eq!(snapshot.get(b"same")?, Some(Some(b"d".to_vec())));
    assert_eq!(pairs(&db)?, expected);
    Ok(())
}

/// When compaction can't keep up, writes wait instead of piling up tables.
#[test]
fn a_flush_waits_when_level_0_is_full() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = paused_before_the_swap(dir.path())?;
    while db.shared.levels().l0.len() < L0_STOP {
        db.put(b"x", b"1")?;
        db.flush()?;
    }
    db.put(b"y", b"1")?;

    let shared = Arc::clone(&db.shared);
    let writer = std::thread::spawn(move || db.flush().map(|()| db));
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(!writer.is_finished(), "the flush didn't wait");
    assert_eq!(shared.levels().l0.len(), L0_STOP);

    shared.pause_at(None);
    let db = writer.join().unwrap()?;
    db.wait_for_compaction()?;
    assert_eq!(pairs(&db)?.len(), 7);
    assert_only_live_files(&db)
}

/// A writer waiting for room must hear about it if the compaction it is waiting
/// for fails, or it would wait forever.
#[test]
fn a_waiting_flush_fails_if_the_compaction_does() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = paused_before_the_swap(dir.path())?;
    while db.shared.levels().l0.len() < L0_STOP {
        db.put(b"x", b"1")?;
        db.flush()?;
    }
    db.put(b"y", b"1")?;
    let model = pairs(&db)?;
    let shared = Arc::clone(&db.shared);
    let writer = std::thread::spawn(move || (db.flush(), db));
    std::thread::sleep(std::time::Duration::from_millis(50));

    shared.crash_at(Step::OutputsWritten);
    shared.pause_at(None);
    let (result, db) = writer.join().unwrap();
    assert!(matches!(result, Err(Error::Io(_))));
    assert_eq!(pairs(&db)?, model); // reads still work
    drop(shared);
    drop(db);
    let db = Db::open(dir.path())?;
    assert_eq!(pairs(&db)?, model);
    assert_only_live_files(&db)
}

/// Dropping the database in the middle of a compaction neither hangs nor loses
/// anything, and leaves no half-written files. Before the merge is complete it
/// is given up; after that, the swap still goes through.
#[test]
fn closing_during_a_compaction_is_clean() -> Result<()> {
    for (step, finishes) in [
        (Step::OutputUnfinished, false),
        (Step::OutputsWritten, true),
        (Step::SwapRecorded, true),
        (Step::InputDeleted, true),
    ] {
        let dir = tempfile::tempdir()?;
        // The limit makes the merge produce several tables, so there is always a
        // next one at which to notice that the database is closing.
        let mut db = Db::open_with(dir.path(), small(4))?;
        db.shared.pause_at(Some(step));
        for i in 0..4u8 {
            for key in b'a'..=b'j' {
                db.memtable.insert(vec![key], Some(vec![i; 3]));
            }
            db.flush()?;
        }
        while !db.shared.is_paused() {
            std::thread::yield_now();
        }
        let model = pairs(&db)?;
        assert_eq!(model.len(), 10);
        drop(db);

        let found = files::list(dir.path())?;
        assert!(found.unfinished.is_empty(), "{step:?}");
        let old_tables_left = found.tables.contains_key(&1);
        assert_eq!(old_tables_left, !finishes, "{step:?}");

        // Opening picks up a compaction that was given up, without any writes.
        let db = Db::open_with(dir.path(), small(4))?;
        assert_eq!(pairs(&db)?, model, "{step:?}");
        assert_only_live_files(&db)?;
        assert!(db.shared.levels().l0.is_empty());
        assert_eq!(pairs(&db)?, model, "{step:?}");
    }
    Ok(())
}

/// A panic in the thread must reach the next write as an error.
#[test]
fn a_panicking_compaction_is_reported() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = Db::open_with(dir.path(), small(1000))?;
    db.shared.panic_at(Step::OutputsRenamed);
    for key in [b"a", b"b", b"c", b"d"] {
        db.put(key, b"1")?;
        db.flush()?;
    }
    let error = db.wait_for_compaction().unwrap_err();
    assert!(error.to_string().contains("panicked"), "{error}");
    assert!(matches!(db.put(b"e", b"1"), Err(Error::Poisoned)));
    assert_eq!(pairs(&db)?.len(), 4);
    drop(db);
    let db = Db::open(dir.path())?;
    assert_only_live_files(&db)?;
    assert_eq!(pairs(&db)?.len(), 4);
    Ok(())
}

#[derive(Debug, Clone)]
enum Action {
    Put(Vec<u8>, Vec<u8>),
    Delete(Vec<u8>),
    Reopen,
}

fn action() -> impl Strategy<Value = Action> {
    let key = || prop::collection::vec(0u8..4, 0..4);
    prop_oneof![
        12 => (key(), prop::collection::vec(any::<u8>(), 0..40))
            .prop_map(|(k, v)| Action::Put(k, v)),
        6 => key().prop_map(Action::Delete),
        1 => Just(Action::Reopen),
    ]
}

/// Like `tests/m3_random.rs`, but longer, and looking at the files as well as
/// the answers.
///
/// With `settle`, every compaction finishes before the next action, so the files
/// can be checked each time. Without it, compactions overlap with whatever comes
/// next, which is what happens in real use.
fn check(actions: Vec<Action>, settle: bool) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let options = crate::Options {
        sync: crate::SyncMode::OsDecides,
        memtable_limit: 60,
    };
    let mut db = Db::open_with(dir.path(), options)?;
    let mut model = Model::new();
    let mut compactions = 0;
    for action in actions {
        let level1 = ids(&db.shared.levels().l1);
        match action {
            Action::Put(k, v) => {
                db.put(&k, &v)?;
                model.insert(k, v);
            }
            Action::Delete(k) => {
                db.delete(&k)?;
                model.remove(&k);
            }
            Action::Reopen => {
                drop(db);
                db = Db::open_with(dir.path(), options)?;
            }
        }
        if settle {
            db.wait_for_compaction()?;
            assert!(db.shared.levels().l0.len() < L0_LIMIT);
        }
        assert!(db.shared.levels().l0.len() <= L0_STOP);
        if ids(&db.shared.levels().l1) != level1 {
            compactions += 1;
            check_level1(&db)?;
            if settle {
                assert_only_live_files(&db)?;
            }
            assert_eq!(pairs(&db)?, model);
            for key in model.keys() {
                assert_eq!(db.get(key)?.as_ref(), model.get(key));
            }
        }
    }
    assert_eq!(pairs(&db)?, model);
    assert_only_live_files(&db)?;
    check_level1(&db)?;
    assert_eq!(pairs(&db)?, model);
    assert!(!settle || compactions > 0, "the run never compacted");
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(8))]

    #[test]
    fn random_operations_match_a_btreemap(
        actions in prop::collection::vec(action(), 150..400),
        settle in any::<bool>(),
    ) {
        check(actions, settle).map_err(|e| TestCaseError::fail(e.to_string()))?;
    }
}
