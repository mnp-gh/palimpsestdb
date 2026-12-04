# psdb-storage-fjall

`FjallEngine`: a persistent `StorageEngine` on [`fjall`](https://crates.io/crates/fjall), an LSM-tree, with every key in one keyspace and LZ4 block compression (fjall's default). `write_batch` hands each batch to the OS, so it survives a process crash but not a power loss; `flush` syncs. The Database Layer's WAL stays the authority (ADR 0015).

**Depends on:** `psdb-storage`. **Depended on by:** `psdb-cli`, and `psdb-core`'s tests.
