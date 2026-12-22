use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use super::*;
use crate::error::Result;
use crate::value::Value;

fn write_table(dir: &Path, entries: &BTreeMap<Vec<u8>, Value>) -> Result<PathBuf> {
    let path = dir.join("000001.sst");
    let mut writer = Writer::create(&path)?;
    for (key, value) in entries {
        writer.add(key, value.as_deref())?;
    }
    writer.finish(42)?;
    Ok(path)
}

fn key(i: u32) -> Vec<u8> {
    format!("key{i:08}").into_bytes()
}

#[test]
fn values_tombstones_and_missing_keys_are_distinct() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let entries = BTreeMap::from([
        (b"".to_vec(), Some(b"empty key".to_vec())),
        (b"a".to_vec(), Some(Vec::new())),
        (b"b".to_vec(), None),
        (vec![0xff, 0x00], Some(vec![1, 2, 3])),
    ]);
    let table = Reader::open(&write_table(dir.path(), &entries)?)?;

    for (k, v) in &entries {
        assert_eq!(table.get(k)?, Some(v.clone()), "key {k:?}");
    }
    assert_eq!(table.get(b"aa")?, None);
    assert_eq!(table.max_seq(), 42);
    assert_eq!(table.entries(), 4);
    Ok(())
}

#[test]
fn one_block_read_per_lookup_across_100k_keys() -> Result<()> {
    let dir = tempfile::tempdir()?;
    // Even numbers only, so odd ones are missing keys between real ones.
    // Every tenth entry is a tombstone.
    let entries: BTreeMap<Vec<u8>, Value> = (0..100_000u32)
        .map(|i| {
            let value = (i % 10 != 0).then(|| format!("value-{i}").into_bytes());
            (key(i * 2), value)
        })
        .collect();
    let table = Reader::open(&write_table(dir.path(), &entries)?)?;

    for (k, v) in &entries {
        let before = table.block_reads();
        assert_eq!(table.get(k)?, Some(v.clone()));
        assert_eq!(table.block_reads(), before + 1);
    }
    for i in 0..100_000u32 {
        let before = table.block_reads();
        assert_eq!(table.get(&key(i * 2 + 1))?, None);
        assert!(table.block_reads() <= before + 1);
    }
    Ok(())
}

#[test]
fn blocks_stay_near_4kb_and_large_entries_are_not_split() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut entries: BTreeMap<Vec<u8>, Value> = (0..500u32)
        .map(|i| (key(i), Some(vec![b'x'; 100])))
        .collect();
    let big = vec![b'y'; 3 * BLOCK_TARGET];
    entries.insert(key(250), Some(big.clone()));
    let path = write_table(dir.path(), &entries)?;

    let table = Reader::open(&path)?;
    assert_eq!(table.get(&key(250))?, Some(Some(big)));
    assert_eq!(table.get(&key(499))?, Some(Some(vec![b'x'; 100])));

    // About 66 KB of data in roughly 4 KB blocks, plus a small index.
    let len = fs::metadata(&path)?.len();
    assert!((60_000..75_000).contains(&len), "file is {len} bytes");
    Ok(())
}

#[test]
fn empty_table_is_valid() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let table = Reader::open(&write_table(dir.path(), &BTreeMap::new())?)?;
    assert_eq!(table.get(b"k")?, None);
    assert_eq!(table.entries(), 0);
    Ok(())
}

#[test]
fn unfinished_table_never_gets_the_real_name() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("000001.sst");
    let mut writer = Writer::create(&path)?;
    writer.add(b"k", Some(b"v"))?;
    drop(writer); // stands in for a crash before `finish`
    assert!(!path.exists());
    assert!(dir.path().join("000001.sst.tmp").exists());
    Ok(())
}

#[test]
fn keys_out_of_order_are_rejected() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut writer = Writer::create(&dir.path().join("000001.sst"))?;
    writer.add(b"b", Some(b"1"))?;
    assert!(writer.add(b"a", Some(b"2")).is_err());
    assert!(writer.add(b"b", Some(b"3")).is_err());
    Ok(())
}

#[test]
fn every_single_bit_flip_is_detected() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let entries: BTreeMap<Vec<u8>, Value> = (0..3u32)
        .map(|i| (key(i), Some(vec![b'v'; 3000])))
        .collect();
    let path = write_table(dir.path(), &entries)?;
    let original = fs::read(&path)?;

    for byte in 0..original.len() {
        for bit in 0..8 {
            let mut damaged = original.clone();
            damaged[byte] ^= 1 << bit;
            fs::write(&path, &damaged)?;

            // Damage must surface as an error from open or from a lookup.
            let detected = match Reader::open(&path) {
                Err(_) => true,
                Ok(table) => entries.keys().any(|k| table.get(k).is_err()),
            };
            assert!(detected, "flip at byte {byte} bit {bit} went unnoticed");
        }
    }
    Ok(())
}

#[test]
fn truncated_file_is_refused() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let entries = BTreeMap::from([(b"k".to_vec(), Some(b"v".to_vec()))]);
    let path = write_table(dir.path(), &entries)?;
    let original = fs::read(&path)?;
    for cut in 0..original.len() {
        fs::write(&path, &original[..cut])?;
        assert!(Reader::open(&path).is_err(), "cut at {cut}");
    }
    Ok(())
}

/// Acceptance (4.4): the filter is stored in the file and checked before the
/// index, so most lookups of absent keys read no block at all.
#[test]
fn absent_keys_are_answered_by_the_filter() -> Result<()> {
    let dir = tempfile::tempdir()?;
    // Even numbers only. Odd keys fall between real ones, so the index alone
    // would send every lookup to a block.
    let entries: BTreeMap<Vec<u8>, Value> = (0..20_000u32)
        .map(|i| (key(i * 2), (i % 10 != 0).then(|| b"v".to_vec())))
        .collect();
    let table = Reader::open(&write_table(dir.path(), &entries)?)?;
    assert!(table.has_filter());

    for i in 0..20_000u32 {
        assert_eq!(table.get(&key(i * 2 + 1))?, None);
    }
    assert_eq!(table.lookups(), 20_000);
    let reads = table.block_reads();
    assert_eq!(table.filter_skips() + reads, 20_000);
    assert!(reads <= 400, "{reads} of 20000 absent lookups read a block");

    // Tombstones are in the filter too, so a delete is still found.
    assert_eq!(table.get(&key(0))?, Some(None));
    assert_eq!(table.filter_skips() + table.block_reads(), 20_001);
    Ok(())
}

/// Tables written before Task 4.4 have no filter. They must still open and
/// answer every lookup correctly.
#[test]
fn version_1_tables_without_a_filter_still_work() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("000001.sst");
    let mut writer = Writer::create_v1(&path)?;
    writer.add(b"a", Some(b"1"))?;
    writer.add(b"b", None)?;
    writer.add(b"d", Some(b"4"))?;
    writer.finish(7)?;

    let bytes = fs::read(&path)?;
    let version_at = bytes.len() - FOOTER_TAIL_LEN;
    assert_eq!(
        bytes[version_at..version_at + 4],
        VERSION_NO_FILTER.to_le_bytes()
    );

    let table = Reader::open(&path)?;
    assert!(!table.has_filter());
    assert_eq!(table.get(b"a")?, Some(Some(b"1".to_vec())));
    assert_eq!(table.get(b"b")?, Some(None));
    assert_eq!(table.get(b"c")?, None);
    assert_eq!(table.filter_skips(), 0);
    assert_eq!(table.max_seq(), 7);
    assert_eq!(table.entries(), 3);
    Ok(())
}

/// A version this code doesn't know is refused, not guessed at, even with a
/// checksum that matches.
#[test]
fn unknown_version_is_refused() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let entries = BTreeMap::from([(b"k".to_vec(), Some(b"v".to_vec()))]);
    let path = write_table(dir.path(), &entries)?;
    let mut bytes = fs::read(&path)?;
    let version_at = bytes.len() - FOOTER_TAIL_LEN;
    bytes[version_at..version_at + 4].copy_from_slice(&3u32.to_le_bytes());
    let footer_at = bytes.len() - FOOTER_V2_LEN;
    let crc = crc32c::crc32c(&bytes[footer_at..version_at + 4]);
    bytes[version_at + 4..version_at + 8].copy_from_slice(&crc.to_le_bytes());
    fs::write(&path, &bytes)?;

    let err = Reader::open(&path).map(|_| ()).unwrap_err();
    assert!(err.to_string().contains("unknown version 3"), "{err}");
    Ok(())
}
