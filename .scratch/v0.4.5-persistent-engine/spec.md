# v0.4.5: Persistent engine

Status: ready-for-agent

A `fjall` Storage Engine, so data outlives the process. Needs v0.4.2 (otherwise a reopened engine cannot be opened) and v0.4.4 (its `scan` is a pull iterator). Design: [ADR 0015](../../docs/adr/0015-wal-is-the-authority-engine-may-lag.md).

## Out of scope

- WAL trimming (v0.4.6); zstd.
- Testing power loss (data the OS had not yet written to disk); v1.0 Hardening.

## Engine

- New crate `crates/psdb-storage-fjall`, mirroring `psdb-storage-memory`. It depends on `psdb-storage` only, never on `psdb-core`.
- `fjall = "3.1"` in `[workspace.dependencies]`, default features (they include `lz4`). `fjall` needs Rust 1.90: raise the workspace `rust-version` from 1.89.
- `fjall` v3 API: `Database::builder(path).open()`, and one keyspace (`db.keyspace(..)`) holds every key; the key encoding already separates Namespaces, Collections and Indexes (ADR 0008).
- Compression: `fjall`'s default policy, which already uses LZ4 from level 2 down. No compression config.
- `write_batch` is one `db.batch()` committed with its default durability, which hands the batch to the OS before returning (it survives a process crash, not a power loss). `flush` is `db.persist(PersistMode::SyncAll)`. Satisfies the crash clauses: whole batches, surviving batches a prefix.
- `scan`'s `Scan` type wraps a plain `ks.range(..)`, mapping errors to `StorageError` and ending after the first one. No `fjall` snapshot: `range` does not freeze its view, but the loose-view contract (ADR 0018) is enough, because the Node filters every read by its Snapshot. A half-seen commit batch has a Commit Timestamp no Snapshot includes yet; a half-seen Garbage Collection batch only touches Versions below the Horizon.
- Errors (`fjall::Error`):
  - `Io`, and `Storage` errors wrapping an I/O error: `StorageError::Io`.
  - `Locked`: `Io` with `ErrorKind::WouldBlock`, as the WAL reports another Node.
  - `JournalRecovery`, `InvalidVersion`, `Decompress`, `InvalidTrailer`, `InvalidTag`, `Unrecoverable`, other `Storage` errors: `Corruption(e.to_string())`.
  - `Poisoned`, `KeyspaceDeleted`: `Io(io::Error::other(e))`; poisoned means an earlier write failed.

## Keys fjall refuses

`fjall` panics on an empty key and on keys over 65,535 bytes. Decided after the spec was written:

- The Storage Engine contract gains rule 6: keys are 1 to `MAX_KEY_BYTES` (65,535) bytes; an engine may fail or panic on others. The conformance suite drops the empty key and writes a key of exactly `MAX_KEY_BYTES`.
- `CommitState::apply_commit` refuses a Write Set whose physical keys would exceed `MAX_KEY_BYTES` with `Error::KeyTooLarge`, before the WAL append: a logged Record the engine cannot Apply would fail every Recovery. Index entry keys carry the indexed value and Catalog keys the name, neither otherwise capped.
- `FjallEngine::write_batch` also returns an error instead of panicking, as a backstop.

## Opening a Node

- `Node::open(dir, open_engine)` replaces `Node::open(engine, dir)`, with `open_engine: impl FnOnce(&Path) -> psdb_storage::Result<E>`. The Database Layer owns the Data Directory's layout: the WAL in `dir/wal` (as today), the engine in `dir/engine`. It opens (and locks) the WAL first, then calls `open_engine(&dir/engine)`, so a second Node never touches the engine. The opener creates `dir/engine` if it needs it; `MemoryEngine` ignores the path. `psdb-core` never names a concrete engine. An engine can then only be paired with its own WAL, except through `open_with`, which stays as it is for the simulator.
  - `Node::open(dir, |path| FjallEngine::open(path))` in the CLI; `Node::open(dir, |_| Ok(MemoryEngine::new()))` in tests and doc examples.
- Dropping a Node calls `engine.flush()`, best effort, ignoring the error: the WAL covers whatever it missed.
- `Node::new` doc: use it only with an engine that keeps nothing on disk. A persistent engine written without a WAL would later be ahead of any WAL, and `Node::open` refuses it.

## CLI

- The REPL becomes generic: `run<E: StorageEngine>(node: Node<E>)`; the `MemoryEngine` type aliases go.
- `main` is the only place that picks a concrete engine: `fjall` with `--data-dir`, `MemoryEngine` without.

## Conformance

- `run_reopen(make)` beside `run_all` in `psdb-storage/src/conformance.rs`, shaped like the WAL suite's `run_all`: `make` creates a fresh store and returns an opener that reopens that same store on each call. The suite drops each engine before reopening (`fjall` locks its directory). Checks data written and flushed survives a reopen. No crash check: the simulator's batch log covers the crash clauses.
- `fjall` runs both suites, its opener capturing a fresh directory; `MemoryEngine` runs `run_reopen` with an opener cloning an `Arc`.
- Test directories: `std::env::temp_dir()` + pid + a counter, as in `wal/file.rs`. No `tempfile` dependency.

## Tests

- A Node on `fjall` commits, closes, reopens on the same directory, and reads its data back. (Replaying only newer WAL Records is already tested in `tests/durability.rs`.)
- Process crash, in the `fjall` crate: the test starts a child process (itself, selected by an environment variable) that writes numbered batches without `flush`, several keys each, printing each number once `write_batch` returns. The parent kills it with `SIGKILL` after reading 500, reopens the engine and checks: every batch from 1 to at least 500 survived, every batch is whole, and the survivors are a prefix.
