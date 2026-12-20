use std::collections::BTreeMap;
use std::path::Path;

use proptest::prelude::*;

use super::*;
use crate::db::tests::{assert_only_live_files, pairs, small};
use crate::error::Error;
use crate::files;

type Model = BTreeMap<Vec<u8>, Vec<u8>>;

/// Flush the memtable now, compacting if that fills level 0.
fn flush(db: &mut Db) -> Result<()> {
    db.flush_and_compact()
}

fn ids(tables: &[Table]) -> Vec<u64> {
    tables.iter().map(|t| t.id).collect()
}

/// What reads rely on: level 1 is in key order without overlaps, and it holds
/// no tombstones.
fn check_level1(db: &Db) -> Result<()> {
    let mut previous: Option<Vec<u8>> = None;
    for table in &db.levels.l1 {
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
        assert_eq!(ids(&db.levels.l0).len(), usize::from(i));
        db.put(b"same", &[i])?;
        db.put(&[b'k', i], b"v")?;
        flush(&mut db)?;
    }
    assert_eq!(ids(&db.levels.l0), []);
    assert_eq!(ids(&db.levels.l1), [5]);
    // One version of "same" is left, and it's the newest.
    assert_eq!(db.levels.l1[0].reader.entries(), 5);
    assert_eq!(db.get(b"same")?, Some(vec![3]));
    assert_only_live_files(&db)?;

    // The levels are remembered across a reopen.
    drop(db);
    let db = Db::open(dir.path())?;
    assert_eq!(ids(&db.levels.l0), []);
    assert_eq!(ids(&db.levels.l1), [5]);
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
    assert_eq!(db.levels.l1.len(), 6);
    check_level1(&db)?;
    Ok(db)
}

#[test]
fn only_overlapping_level_1_tables_are_rewritten() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut db = six_level1_tables(dir.path())?;
    let before = ids(&db.levels.l1);

    // Level 0 covers d..=f: the second and third tables, and no others.
    for key in [b"d", b"e", b"f", b"e"] {
        db.memtable.insert(key.to_vec(), Some(b"2".to_vec()));
        flush(&mut db)?;
    }
    let after = ids(&db.levels.l1);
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
    let reads = |db: &Db| -> u64 { db.levels.l1.iter().map(|t| t.reader.block_reads()).sum() };
    for key in [&b"a"[..], b"aa", b"d", b"dd", b"l"] {
        let before = reads(&db);
        db.get(key)?;
        assert_eq!(reads(&db), before + 1, "{key:?}");
    }
    let before = reads(&db);
    assert_eq!(db.get(b"z")?, None); // past every table
    assert_eq!(reads(&db), before);

    // A short scan doesn't touch the tables after its end.
    assert_eq!(db.scan(b"c", b"d")?.count(), 1);
    assert_eq!(reads(&db), before + 1);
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
    assert!(db.levels.l0.is_empty());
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
        Step::OutputRenamed,
        Step::OutputsWritten,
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
        while db.levels.l1.len() < 3 {
            write(&mut db, i)?;
            i += 1;
        }
        db.crash_at = Some(step);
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
    db.flush()?; // level 0 is full, but not compacted yet
    let model = pairs(&db)?;
    let before = fs::read(&manifest)?.len();
    db.crash_at = Some(Step::SwapRecorded);
    assert!(db.compact().is_err());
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

        let mut db = Db::open_with(copy.path(), small(4))?;
        assert_eq!(db.levels.l0.len(), if cut == after { 0 } else { 4 });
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
    assert!(matches!(flush(&mut db), Err(Error::Corruption(_))));
    drop(db);
    let db = Db::open(dir.path())?;
    assert_eq!(ids(&db.levels.l0), [1, 2, 3, 4]);
    // Table 4 is asked first, so only lookups that reach table 2 fail.
    assert_eq!(db.get(b"d")?, Some(b"1".to_vec()));
    assert!(matches!(db.get(b"b"), Err(Error::Corruption(_))));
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
fn check(actions: Vec<Action>) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let options = crate::Options {
        sync: crate::SyncMode::OsDecides,
        memtable_limit: 60,
    };
    let mut db = Db::open_with(dir.path(), options)?;
    let mut model = Model::new();
    let mut compactions = 0;
    for action in actions {
        let level1 = ids(&db.levels.l1);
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
        assert!(db.levels.l0.len() < L0_LIMIT);
        if ids(&db.levels.l1) != level1 {
            compactions += 1;
            check_level1(&db)?;
            assert_only_live_files(&db)?;
            assert_eq!(pairs(&db)?, model);
            for key in model.keys() {
                assert_eq!(db.get(key)?.as_ref(), model.get(key));
            }
        }
    }
    assert_eq!(pairs(&db)?, model);
    assert!(compactions > 0, "the run never compacted");
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    #[test]
    fn random_operations_match_a_btreemap(
        actions in prop::collection::vec(action(), 200..500),
    ) {
        check(actions).map_err(|e| TestCaseError::fail(e.to_string()))?;
    }
}
