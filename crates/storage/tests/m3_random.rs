//! Task 3.5: random operations checked against a `BTreeMap`, which is the
//! model of what the database should contain.
//!
//! The memtable limit is tiny, so each run goes through many flushes and
//! reads are merged from many tables. When a run fails, proptest shrinks it
//! to a short sequence of operations and prints it.

use std::collections::BTreeMap;

use minidb_storage::{Db, Options, Result, SyncMode};
use proptest::prelude::*;

#[derive(Debug, Clone)]
enum Action {
    Put(Vec<u8>, Vec<u8>),
    Delete(Vec<u8>),
    Get(Vec<u8>),
    Scan(Vec<u8>, Vec<u8>),
    Reopen,
}

/// Few possible keys, so overwrites and deletes of flushed keys are common.
fn key() -> impl Strategy<Value = Vec<u8>> {
    prop::collection::vec(0u8..4, 0..4)
}

fn action() -> impl Strategy<Value = Action> {
    prop_oneof![
        5 => (key(), prop::collection::vec(any::<u8>(), 0..40))
            .prop_map(|(k, v)| Action::Put(k, v)),
        2 => key().prop_map(Action::Delete),
        2 => key().prop_map(Action::Get),
        1 => (key(), key()).prop_map(|(a, b)| Action::Scan(a, b)),
        1 => Just(Action::Reopen),
    ]
}

fn check(actions: Vec<Action>) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let options = Options {
        sync: SyncMode::OsDecides,
        memtable_limit: 100,
    };
    let mut db = Db::open_with(dir.path(), options)?;
    let mut model = BTreeMap::new();

    for action in actions {
        match action {
            Action::Put(k, v) => {
                db.put(&k, &v)?;
                model.insert(k, v);
            }
            Action::Delete(k) => {
                db.delete(&k)?;
                model.remove(&k);
            }
            Action::Get(k) => assert_eq!(db.get(&k)?, model.get(&k).cloned()),
            Action::Scan(start, end) => {
                let got = db.scan(&start, &end)?.collect::<Result<Vec<_>>>()?;
                let want: Vec<_> = model
                    .iter()
                    .filter(|(k, _)| **k >= start && **k < end)
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                assert_eq!(got, want);
            }
            Action::Reopen => {
                drop(db); // releases the lock
                db = Db::open_with(dir.path(), options)?;
            }
        }
    }

    assert_eq!(db.len()?, model.len());
    let all = db.scan(b"", &[0xff])?.collect::<Result<BTreeMap<_, _>>>()?;
    assert_eq!(all, model);
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn always_matches_a_btreemap(actions in prop::collection::vec(action(), 1..120)) {
        check(actions).map_err(|e| TestCaseError::fail(e.to_string()))?;
    }
}
