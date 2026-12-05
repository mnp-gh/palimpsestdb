//! `FjallEngine` against the conformance suites, and a process crash.
#![expect(
    clippy::disallowed_methods,
    reason = "a persistent engine is tested on the real filesystem"
)]

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

use psdb_storage::{KeyRange, MAX_KEY_BYTES, StorageEngine, StorageError, WriteBatch, conformance};
use psdb_storage_fjall::FjallEngine;

/// A fresh, missing directory under the system's temporary directory.
fn fresh_dir() -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "psdb-fjall-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

#[test]
fn passes_conformance_suite() {
    conformance::run_all(|| FjallEngine::open(&fresh_dir()).unwrap());
}

#[test]
fn is_persistent() {
    assert!(FjallEngine::open(&fresh_dir()).unwrap().is_persistent());
}

#[test]
fn passes_reopen_suite() {
    conformance::run_reopen(|| {
        let dir = fresh_dir();
        move || FjallEngine::open(&dir).unwrap()
    });
}

#[test]
fn a_second_engine_on_one_directory_is_refused() {
    let dir = fresh_dir();
    let _engine = FjallEngine::open(&dir).unwrap();
    assert!(matches!(
        FjallEngine::open(&dir),
        Err(StorageError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock
    ));
}

/// Set in the child process, to the engine directory it writes to.
const CHILD_DIR: &str = "PSDB_FJALL_CRASH_CHILD_DIR";
const KEYS_PER_BATCH: u32 = 4;
const KILL_AFTER: u32 = 500;

/// The child side of [`kill_keeps_whole_batches_and_a_prefix`]: write
/// batches 1, 2, 3, … without `flush` until killed, printing each number
/// once `write_batch` returns. Does nothing when run as an ordinary test.
#[test]
fn kill_child() {
    let Some(dir) = std::env::var_os(CHILD_DIR) else {
        return;
    };
    let engine = FjallEngine::open(dir.as_ref()).unwrap();
    let mut out = std::io::stdout().lock();
    for n in 1..u32::MAX {
        let mut batch = WriteBatch::new();
        // Every key's value is its batch number, so the parent can count
        // how many keys of each batch survived.
        for k in 0..KEYS_PER_BATCH {
            batch.put(format!("{n:010}-{k}"), n.to_be_bytes());
        }
        engine.write_batch(batch).unwrap();
        writeln!(out, "{n}").unwrap();
        out.flush().unwrap();
    }
}

#[test]
fn kill_keeps_whole_batches_and_a_prefix() {
    let dir = fresh_dir();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["kill_child", "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD_DIR, &dir)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let acknowledged = BufReader::new(child.stdout.take().unwrap())
        .lines()
        // Skips the test harness's own lines.
        .filter_map(|line| line.unwrap().parse::<u32>().ok())
        .find(|&n| n == KILL_AFTER);
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(acknowledged, Some(KILL_AFTER), "the child stopped early");

    let mut keys_per_batch = BTreeMap::<u32, u32>::new();
    for entry in FjallEngine::open(&dir).unwrap().scan(&KeyRange::all()) {
        let (_, value) = entry.unwrap();
        let batch_number = u32::from_be_bytes(value.try_into().unwrap());
        *keys_per_batch.entry(batch_number).or_default() += 1;
    }
    let survivors = u32::try_from(keys_per_batch.len()).unwrap();
    assert!(survivors >= KILL_AFTER, "{survivors} batches survived");
    assert!(
        keys_per_batch.keys().copied().eq(1..=survivors),
        "the surviving batches are not a prefix"
    );
    assert!(
        keys_per_batch.values().all(|&keys| keys == KEYS_PER_BATCH),
        "a batch survived in part"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn keys_outside_the_contract_fail_without_writing() {
    let engine = FjallEngine::open(&fresh_dir()).unwrap();
    for bad in [Vec::new(), vec![b'k'; MAX_KEY_BYTES + 1]] {
        let mut batch = WriteBatch::new();
        batch.put("good", "v").put(bad, "v");
        assert!(matches!(
            engine.write_batch(batch),
            Err(StorageError::Io(e)) if e.kind() == std::io::ErrorKind::InvalidInput
        ));
    }
    assert_eq!(engine.get(b"good").unwrap(), None);
}
