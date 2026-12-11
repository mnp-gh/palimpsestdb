# PalimpsestDB

A document database in Rust, built as a learning and research project: correctness and clarity first, performance second. New Versions are written over old ones, which stay readable to older Snapshots, like the scraped-and-rewritten pages of a palimpsest.

**Status:** v0.4.8, a thread-safe embedded library with Snapshot Isolation, single-field secondary Indexes built in the background, streaming `find` and Garbage Collection of old Versions, durable through a WAL and Checkpoints over the in-memory or fjall Storage Engine. See [docs/ROADMAP.md](docs/ROADMAP.md).

## Try it

```
cargo run -p psdb-cli
scripts/seed.sh && cargo run -p psdb-cli -- --data-dir data   # with mock shop data
cargo test --workspace
```

## Layout

| Crate | What it is |
|---|---|
| [`psdb-storage`](crates/psdb-storage) | The Storage Engine contract and its conformance suite |
| [`psdb-storage-memory`](crates/psdb-storage-memory) | In-memory Storage Engine |
| [`psdb-core`](crates/psdb-core) | The Database Layer: Catalog, Documents, MVCC, Transactions |
| [`psdb-cli`](crates/psdb-cli) | Interactive shell |

## Design docs

- [GLOSSARY.md](GLOSSARY.md): the project's vocabulary
- [ARCHITECTURE.md](ARCHITECTURE.md): a map of the code, its main flows and invariants
- [docs/adr/](docs/adr/): architecture decisions
- [docs/CONVENTIONS.md](docs/CONVENTIONS.md): how the code is shaped
- [docs/ROADMAP.md](docs/ROADMAP.md): what each version adds
