# Roadmap

PalimpsestDB grows in small versions, each adding one hard idea on top of a working system. Terms follow [GLOSSARY.md](../GLOSSARY.md); architectural decisions live in [adr/](./adr/).

| Version | Theme | Status |
|---|---|---|
| v0.1 | Embedded, in-memory | Done |
| v0.2 | Durability | Done |
| v0.3 | Indexes | Done |
| v0.4 | Concurrency | Done |
| v0.4.1 | Catalog from engine | Done |
| v0.4.2 | Resume Recovery | Done |
| v0.4.3 | Streaming find | Done |
| v0.4.4 | Pull iterators | Done |
| v0.4.5 | Persistent engine | Done |
| v0.4.6 | Checkpoint | Done |
| v0.4.7 | Unordered find | Done |
| v0.4.8 | Fair commit lock | Planned |
| v0.5 | Serializable | Planned |
| v0.6 | Server | Planned |
| v0.7 | Access | Planned |
| v0.8 | Richer queries | Planned |
| v0.9 | Own Storage Engine | Planned |
| v1.0 | Hardening | Planned |
| v2.x | Distribution | Planned |

## v0.1: Embedded, in-memory

A single-threaded library with no network, no durability and no garbage collection. A crash loses everything.

- Cargo workspace: `psdb-storage`, `psdb-storage-memory`, `psdb-core`, `psdb-cli`
- `StorageEngine` trait with its contract documented on the trait, plus the conformance suite every engine must pass
- In-memory Storage Engine
- BSON Documents, Document IDs (client-supplied or generated)
- Namespaces and Collections in a transactional Catalog ([ADR 0006](./adr/0006-transactional-catalog.md)), with numeric IDs in the key layout ([ADR 0005](./adr/0005-shared-engine-numeric-ids.md))
- Order-preserving key encoding, newest Version first
- MVCC with Snapshot Isolation, first-committer-wins ([ADR 0001](./adr/0001-mvcc-lives-above-storage-engine.md))
- Get, insert, replace and delete by Document ID; full-Collection scan with filters (equality, comparison, `$and`, `$or`, dotted paths)
- Autocommit for single operations
- Size limits: Document 16 MB, Document ID 1 KB, nesting depth 100, Namespace and Collection names 64 bytes without `.`, NUL or whitespace. Configurable, except limits fixed by the on-disk format
- Property tests with `proptest`

## v0.2: Durability

- WAL owned by the Database Layer, one fsync per commit ([ADR 0004](./adr/0004-database-layer-owns-wal.md))
- Length and CRC32C per record; recovery replays above `applied_up_to`
- Crash test harness: kill at random points, and simulate power loss through a WAL file seam that drops unsynced bytes. After recovery, every acknowledged commit is present, every recovered commit was attempted, and recovered commits form an unbroken run in Commit Timestamp order
- The in-memory engine plus the WAL is a durable database; `psdb-cli --data-dir <path>` opens one

## v0.3: Indexes

- Single-field secondary Indexes, at most one per field path, versioned and maintained in the same Write Set; each has an ID, counted per Collection and never reused, in its key prefix
- Collection Schema declaring a field's Field Type (`int`, `double`, `string`, `date`, `bool`, `objectId`, `binary`) and whether it is a Strict Field ([ADR 0011](./adr/0011-field-types-live-in-collection-schema.md)). Values of other types are left out of the Index; an Index on an `int` or `double` field converts the other kind of number when building its key (the Document is unchanged)
- Unique Indexes, on Strict Fields only, keyed by value alone so concurrent duplicates become Write Conflicts; missing and null never collide
- Index builds in the foreground, committing their entries in chunks outside the Write Set and its cap, made visible by one final commit ([ADR 0010](./adr/0010-index-builds-commit-in-chunks.md))
- Index-backed filters: an equality or range comparison at the top level or in `$and`, whose value compares with the indexed field's Field Type, or an `$or` whose every branch can use an Index (the union of their ranges); equality first, then `$or`, then range; the full filter is always rechecked
- `_id` filters read a range of the Collection itself, which is sorted by `_id`, instead of scanning it: an `_id` equality beats any other, and `_id` comparisons take part in `$or` unions like Index ones
- Exact comparison between integers and doubles in filters (today large integers lose precision when converted to double)
- Evaluate filters on raw BSON (`RawDocument`) instead of decoding whole Documents
- Configurable Write Set cap (default 96 MB: room to replace a Document of the largest default size, 16 MB, with old and new Index entries on its large fields)

## v0.4: Concurrency

- Thread-safe Database Layer; single in-order applier; visibility watermark
- Background Index builds, so a long build no longer stops every other commit: the Index is Building while writers maintain it, and the build takes the commit lock one chunk at a time ([ADR 0010](./adr/0010-index-builds-commit-in-chunks.md), [ADR 0013](./adr/0013-building-indexes-take-the-lock-per-chunk.md))
- In-RAM Catalog cache (v0.1 reads Catalog entries from the engine on every operation)
- Each Index gets its own Catalog entry, so a dropped Index leaves a Tombstone like a dropped Collection ([ADR 0014](./adr/0014-indexes-have-their-own-catalog-entries.md))
- Garbage Collection of old Versions below the oldest active Snapshot, run by an explicit `Node::collect_garbage()`, not logged in the WAL ([ADR 0012](./adr/0012-garbage-collection-is-not-logged.md)); running it automatically comes later
- Reclaim dropped Namespaces, Collections and Indexes (failed builds included): scan an ID's key range and delete its keys in batches (no range-delete operation in the Storage Engine until an engine benefits from one) once the Horizon is past its drop. Version-by-version collection never removes them, because their newest Versions are still live.
- The commit-time check for strict-field changes and Index creation on empty Collections compares a per-Collection timestamp of the last Document commit instead of scanning the Collection under the commit lock
- Document ID and Catalog ID seams (`IdGenerator`, passed to `Node::open_with`); deterministic simulator over the simulated WAL disk, interleaving Transactions, Index build chunks, GC steps and crashes

## v0.4.1: Catalog from engine

- Refactor, no behaviour change: after replay, `open` fills the Catalog cache by scanning the engine's Catalog entries, Tombstones included, instead of recording each replayed WAL Record. Prepares Recovery that replays only part of the WAL

## v0.4.2: Resume Recovery

- Recovery replays only WAL Records above the engine's `applied_up_to` and accepts an engine that already holds data ([ADR 0015](./adr/0015-wal-is-the-authority-engine-may-lag.md)). An engine ahead of the WAL, or a non-empty engine without `applied_up_to`, is Corruption; `EngineNotEmpty` goes
- Storage Engine contract: a `write_batch` survives a crash whole or not at all, and the batches that survive are a prefix of those written
- `Arc<E>` is a Storage Engine, so tests reopen the same `MemoryEngine`; the simulator rebuilds the engine from a random prefix of its batches on each crash

## v0.4.3: Streaming find

- `Transaction::find` and Document and Index range reads return iterators built from chunked rescans at the Snapshot (chunk limits in Documents and bytes in `Limits`); the Storage Engine trait is unchanged ([ADR 0016](./adr/0016-streaming-reads-rescan-in-chunks.md)). Results stay in Document ID order; Index plans buffer candidate keys, not Documents
- Only an explicit Transaction streams; `Node::find` (autocommit) still returns a `Vec`, as PostgreSQL's JDBC driver streams only outside autocommit. Catalog listings are not streamed

## v0.4.4: Pull iterators

- The Storage Engine's `scan` returns an iterator the caller pulls from, promising only a loose view (ascending keys; keys not written meanwhile exactly once; no promise for keys written meanwhile), so streaming reads stop rescanning in chunks and the chunk limits go ([ADR 0018](./adr/0018-storage-engine-scans-are-pull-iterators.md), superseding ADR 0016)
- `MemoryEngine` copies a few entries at a time under its read lock and re-seeks, holding no lock between pulls

## v0.4.5: Persistent engine

- `fjall` Storage Engine in its own crate, one keyspace, LZ4 block compression (fjall's default); `write_batch` writes the journal unsynced, `flush` syncs
- `Node::open(dir, open_engine)`: the Database Layer puts the WAL and the engine in fixed subdirectories and is handed a function that opens the engine, so an engine opens only beside its own WAL; the CLI's data directory runs on `fjall`
- Conformance suite gains reopen checks (`run_reopen`) next to `run_all`; a `kill -9` test checks `fjall` keeps whole batches and a prefix after a process crash

## v0.4.6: Checkpoint

- Explicit `Node::checkpoint()`: under the commit lock, flush the engine, then replace the WAL with a header recording `trimmed_up_to` (new file, sync, rename, directory sync); WAL format version bumps ([ADR 0015](./adr/0015-wal-is-the-authority-engine-may-lag.md))
- Only an engine whose `is_persistent()` is true may be checkpointed (the in-memory engine is not); a failed engine flush or WAL replace poisons the Node; in the simulator a flush raises the shortest prefix a crash may keep
- A poisoned Node refuses to Checkpoint; the CLI gains `checkpoint`
- Running Checkpoints automatically waits for v0.6

## v0.4.7: Unordered find

- `find` promises no order until sort exists, so an Index plan streams instead of buffering candidate keys; an `$or` drops a Document already found under an earlier branch by checking that branch's ranges ([ADR 0017](./adr/0017-find-results-are-unordered.md))
- Catalog listings stream from the engine at the Snapshot, not the Catalog cache, so a Namespace can hold ~1M Collections

## v0.4.8: Fair commit lock

- The commit lock serves its takers first come, first served, so an Index build no longer starves writers between chunks (about 11% of runs under CPU contention before), and writers cannot starve the build ([ADR 0019](./adr/0019-commit-lock-serves-first-come-first-served.md), [issue 10](../.scratch/v0.4-concurrency/issues/10-index-build-starves-writers.md))

## v0.5: Serializable

- Serializable Snapshot Isolation with Read Markers, escalating key → range → Collection past a configurable per-Transaction threshold; Read Markers outlive commit until every overlapping Transaction finishes ([ADR 0002](./adr/0002-ssi-not-2pl.md))
- Read Marker state keyed by Collection, and a Transaction validated only against markers of Collections it read or wrote, so v1.0's Collection commit locks can partition validation ([04](../.scratch/v1.0-hardening/issues/04-collection-commit-locks.md))
- Later: read-only safe-snapshot optimisation
- History checker (Elle-style) running in the simulator

## v0.6: Server

- `tokio` network front end ([ADR 0007](./adr/0007-runtime-model.md)) with its own wire protocol ([ADR 0003](./adr/0003-own-wire-protocol.md))
- Rust client with a retrying `with_transaction` helper; CLI over the network
- Remove `Node::find` and `Node::list_*`, which collect into a `Vec`: the client and the Transaction API, which stream, replace them
- Group-commit thread, automatic Checkpoints, CPU thread pool
- Group commit keeps conflict checks a step before the batched Apply and fsync, so v1.0's Collection commit locks can wrap the checks without redesigning it ([04](../.scratch/v1.0-hardening/issues/04-collection-commit-locks.md))

## v0.7: Access

- Users and built-in Roles per Namespace (`read`, `readWrite`, `nsAdmin`, Node-wide `root`)
- Roles are granted on a Namespace's ID, not its name: a Namespace must exist before access to it is granted, and dropping it removes its grants in the same Transaction, so a recreated Namespace with the same name starts with no access (unlike MongoDB). Record as an ADR when v0.7 starts
- SCRAM-SHA-256 authentication over TLS (`rustls`)

## v0.8: Richer queries

- Partial updates (`$set`, `$inc`), projections, sort
- Compound and multikey Indexes
- Rule-based query planner: equality Index, else range Index, else full scan
- Validation in the Collection Schema from v0.3, such as required fields (Collections stay schemaless by default); the planner uses their type, required and never-an-array facts as hints

## v0.9: Own Storage Engine

- LSM tree (memtable, sorted files, compaction) passing the same conformance suite

## v1.0: Hardening

- Documentation pass, benchmarks, fuzzing, stabilised on-disk format
- Power-loss testing of the persistent engine (data the OS had not written yet), e.g. on a fault-injecting filesystem such as LazyFS
- Making a field Strict on a busy Collection: writers enforce it while the existing Documents are checked in chunks, like a background Index build, so a steady stream of new Documents cannot make the change abort on every retry
- Measure the space field names cost after compression; decide on a per-Collection field-name dictionary from the numbers (Documents stay BSON until then)
- Collection commit locks, if benchmarks show the need: run commit conflict checks and Index build chunk scans under a per-Collection lock instead of the commit lock, so a large Write Set or a build in one Collection does not stall commits in others ([spec](../.scratch/v1.0-hardening/issues/04-collection-commit-locks.md)). To keep it cheap, v0.5 keys Read Marker state by Collection, and v0.6 keeps conflict checks separate from group commit's batched Apply and fsync (see those versions)

## Unscheduled

- Bulk writes larger than the Write Set cap. Until then a client splits them into many Transactions. Either a non-atomic `insert_many`-style API that commits in chunks like an Index build, or truly atomic huge Transactions (Write Set spilled to disk, or pending Versions written to the engine as PostgreSQL does)
- Query planner statistics (sampled per-path counts and histograms) and a cost model for choosing between Indexes
- Index hints: the client names the Index a query should use
- Sparse Indexes, as an opt-in: leave out Documents whose field is null or missing, so an Index on a rarely set field stays small; `{field: null}` then scans the whole Collection. Indexes keep null and missing by default
- A `decimal128` Field Type, with exact decimal comparison against integers and doubles in filters (today Decimal128 compares only for equality)
- Range comparisons on binary values: filters only test binary for equality, so a `binary` Index answers equality only. Decide an order first (MongoDB: length, subtype, bytes; our key encoding: subtype, bytes)
- Huge `$or`s: `find` drops a Document found again under a later branch by checking it against every earlier branch's ranges, so work per Document grows with the branch count ([ADR 0017](./adr/0017-find-results-are-unordered.md)). If huge `$or`s show up, put a Bloom filter over emitted IDs in front of the range check, or merge equality branches in the planner
- A Catalog that does not fit in RAM: the Catalog cache holds the newest Version of every Catalog entry, so 1M Collections means 1M entries in memory. Listings stream from the engine since v0.4.7; the cache itself still has to shrink (load on demand, or bounded with eviction). Estimated from the encoding, not measured: about 230 B per Collection and 165 B per Index, so about 1 GB at 1M Collections with a few Indexes each, all read when the Node opens

## v2.x: Distribution

- Define "strong consistency" precisely first (linearizable single-Document operations vs strictly serializable Transactions)
- Replication via Raft over the WAL
- Later: sharding and distributed transactions
