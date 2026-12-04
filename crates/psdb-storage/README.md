# psdb-storage

The `StorageEngine` trait: an ordered byte-key/byte-value store with atomic batched writes, and the contract every engine must honour (written on the trait itself). Also the conformance suites every engine crate runs in its tests: `conformance::run_all`, and `conformance::run_reopen` for data surviving a reopen.

**Depends on:** nothing. **Depended on by:** every engine crate and `psdb-core`.
