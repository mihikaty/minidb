//! Task 2.5: the crash test.
//!
//! The test starts a separate *process* that writes keys as fast as it can
//! and prints `ACK <n>` after each `put` returns. The test kills that process
//! with SIGKILL at a varying moment (no cleanup, no destructors, exactly like
//! a crash), reopens the database, and checks that:
//!
//! 1. every write the child reported as done is present, with the right
//!    value, and
//! 2. nothing appears that was never written (at most the one write that
//!    was in progress when the kill landed).
//!
//! It repeats this many times on the same directory, so each round also
//! replays whatever the previous crash left behind.
//!
//! How the child process works: the test binary runs *itself* again, asking
//! for only the `crash_child_writer` test, which is `#[ignore]`d so a normal
//! `cargo test` never runs it directly.
//!
//! What this does NOT test: power loss. A killed process leaves its written
//! data in the OS's cache, which the OS still saves to disk. Surviving a
//! power cut is what `SyncMode::EveryWrite` (fsync) is for, and testing that
//! needs a virtual machine or a fault-injecting filesystem.
//!
//! Rounds: 20 by default; set `CRASH_ROUNDS=100` for a longer run.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use minidb_storage::{Db, Options, SyncMode};

const CHILD_DIR_VAR: &str = "MINIDB_CRASH_DIR";
const CHILD_ROUND_VAR: &str = "MINIDB_CRASH_ROUND";
const CHILD_SYNC_VAR: &str = "MINIDB_CRASH_SYNC";

fn key(round: u32, i: u64) -> Vec<u8> {
    format!("r{round:03}-k{i:08}").into_bytes()
}

/// Values vary in size (6 bytes up to about 2 KB) so kills land at many
/// different points inside a record, not always at the same offset.
fn value(round: u32, i: u64) -> Vec<u8> {
    let tag = format!("v{round}-{i}|");
    let repeats = 1 + (i * 7 + round as u64 * 13) % 150;
    tag.repeat(repeats as usize).into_bytes()
}

/// Runs only inside the child process (the env var is set by the test).
#[test]
#[ignore = "run by crash_recovery_keeps_every_acknowledged_write"]
fn crash_child_writer() {
    let Ok(dir) = std::env::var(CHILD_DIR_VAR) else {
        return;
    };
    let round: u32 = std::env::var(CHILD_ROUND_VAR).unwrap().parse().unwrap();
    let sync = match std::env::var(CHILD_SYNC_VAR).unwrap().as_str() {
        "every" => SyncMode::EveryWrite,
        _ => SyncMode::OsDecides,
    };

    // A small limit, so kills also land around and during flushes and
    // compactions.
    let options = Options {
        sync,
        memtable_limit: 8 * 1024,
    };
    let mut db = Db::open_with(&dir, options).unwrap();
    let mut out = std::io::stdout().lock();
    for i in 0..=u64::MAX {
        db.put(&key(round, i), &value(round, i)).unwrap();
        // Only printed after `put` returned, so every ACK the parent reads
        // is a write the database promised to keep.
        writeln!(out, "ACK {i}").unwrap();
        out.flush().unwrap();
    }
}

#[test]
fn crash_recovery_keeps_every_acknowledged_write() {
    let rounds: u32 = std::env::var("CRASH_ROUNDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(20);

    let dir = tempfile::tempdir().unwrap();
    // Every write acknowledged in any round so far: key -> value.
    let mut acked: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    let mut torn_tails = 0;
    let mut in_flight_kept = 0;

    for round in 0..rounds {
        // Alternate sync modes: a killed process must lose nothing in
        // either mode, since only power loss separates them.
        let sync = if round % 2 == 0 { "every" } else { "os" };
        // Kill after a different number of acks each round.
        let kill_after = 1 + (round as u64 * 37) % 200;

        let last_acked = run_child_and_kill(dir.path(), round, sync, kill_after);
        for i in 0..=last_acked {
            acked.insert(key(round, i), value(round, i));
        }

        let db = Db::open(dir.path()).unwrap_or_else(|e| {
            panic!("round {round}: reopen after crash failed: {e}");
        });
        if db.recovery().truncated_bytes > 0 {
            torn_tails += 1;
        }
        verify(&db, &acked, round, last_acked);

        // If the in-flight write made it into the log, it's durable now:
        // this reopen saw it, so every later reopen must see it too.
        let in_flight = key(round, last_acked + 1);
        if db.get(&in_flight).unwrap().is_some() {
            acked.insert(in_flight, value(round, last_acked + 1));
            in_flight_kept += 1;
        }
    }

    let tables = std::fs::read_dir(dir.path())
        .unwrap()
        .filter(|e| {
            let path = e.as_ref().unwrap().path();
            path.extension().is_some_and(|x| x == "sst")
        })
        .count();
    assert!(tables > 0, "no round got as far as a flush");

    eprintln!(
        "{tables} tables flushed; {rounds} crash rounds passed; {torn_tails} left a torn record that replay cut off; \
         {in_flight_kept} kept the write that was in flight"
    );
}

/// Starts the child writer, waits for `kill_after` acks, kills it with
/// SIGKILL, and returns the index of the last acknowledged write.
fn run_child_and_kill(dir: &Path, round: u32, sync: &str, kill_after: u64) -> u64 {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["crash_child_writer", "--exact", "--ignored", "--nocapture"])
        .env(CHILD_DIR_VAR, dir)
        .env(CHILD_ROUND_VAR, round.to_string())
        .env(CHILD_SYNC_VAR, sync)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut last_acked = None;

    // The test harness prints its own lines too ("running 1 test"), so only
    // lines starting with ACK count.
    let parse = |line: String, last: &mut Option<u64>| {
        if let Some(n) = line.strip_prefix("ACK ") {
            *last = Some(n.trim().parse().unwrap());
        }
    };

    for line in lines.by_ref() {
        parse(line.unwrap(), &mut last_acked);
        if last_acked.is_some_and(|n| n + 1 >= kill_after) {
            break;
        }
    }

    child.kill().unwrap(); // SIGKILL on Unix
    child.wait().unwrap();

    // ACKs already in the pipe were printed before the kill, so they count.
    for line in lines.map_while(Result::ok) {
        parse(line, &mut last_acked);
    }

    last_acked.unwrap_or_else(|| panic!("round {round}: child never acknowledged a write"))
}

fn verify(db: &Db, acked: &BTreeMap<Vec<u8>, Vec<u8>>, round: u32, last_acked: u64) {
    // 1. Every acknowledged write is there, with the right value.
    for (k, v) in acked {
        let got = db.get(k).unwrap();
        assert_eq!(
            got.as_deref(),
            Some(v.as_slice()),
            "round {round}: acknowledged key {} lost or wrong",
            String::from_utf8_lossy(k)
        );
    }

    // 2. Nothing extra, except possibly the single write in flight at the
    //    kill: written to the log, but killed before it could print ACK.
    let in_flight = key(round, last_acked + 1);
    let all = db.scan(b"", &[0xff]).unwrap();
    for (k, v) in all.map(Result::unwrap) {
        if acked.contains_key(&k) {
            continue;
        }
        assert_eq!(
            k,
            in_flight,
            "round {round}: unexpected key {}",
            String::from_utf8_lossy(&k)
        );
        assert_eq!(
            v,
            value(round, last_acked + 1),
            "round {round}: in-flight value is wrong"
        );
    }
}
