//! A persistent [`StorageEngine`] on [`fjall`], an LSM-tree.
//!
//! [`write_batch`](StorageEngine::write_batch) hands each batch to the OS
//! before returning, so it survives a process crash but not a power loss;
//! [`flush`](StorageEngine::flush) syncs. The WAL stays the authority
//! (ADR 0015).

use std::io;
use std::ops::Bound;
use std::path::Path;

use fjall::{Database, Keyspace, KeyspaceCreateOptions, PersistMode};
use psdb_storage::{
    KeyRange, MAX_KEY_BYTES, Result, StorageEngine, StorageError, WriteBatch, WriteOp,
};

/// A Storage Engine kept in a directory by `fjall`.
///
/// Every key lives in one keyspace: the key encoding already separates
/// Namespaces, Collections and Indexes (ADR 0008). Blocks are compressed
/// with `fjall`'s default policy (LZ4).
pub struct FjallEngine {
    db: Database,
    keyspace: Keyspace,
}

impl FjallEngine {
    /// Open the engine in `path`, creating it if needed.
    ///
    /// # Errors
    ///
    /// - [`StorageError::Io`] with [`io::ErrorKind::WouldBlock`] if another
    ///   process or engine has `path` open.
    /// - Those of [the trait](StorageEngine#errors).
    pub fn open(path: &Path) -> Result<Self> {
        let db = Database::builder(path).open().map_err(storage_error)?;
        let keyspace = db
            .keyspace("psdb", KeyspaceCreateOptions::default)
            .map_err(storage_error)?;
        Ok(Self { db, keyspace })
    }
}

/// The [`StorageError`] a `fjall` error is reported as.
fn storage_error(e: fjall::Error) -> StorageError {
    match e {
        fjall::Error::Io(e) | fjall::Error::Storage(fjall::LsmError::Io(e)) => StorageError::Io(e),
        fjall::Error::Locked => StorageError::Io(io::Error::new(
            io::ErrorKind::WouldBlock,
            "the storage engine is already open",
        )),
        // Poisoned: an earlier write failed, so no later one is accepted.
        fjall::Error::Poisoned | fjall::Error::KeyspaceDeleted => {
            StorageError::Io(io::Error::other(e))
        }
        // The rest mean unreadable data; the enum is non-exhaustive, so a
        // variant a later fjall adds lands here too.
        _ => StorageError::Corruption(e.to_string()),
    }
}

impl StorageEngine for FjallEngine {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let value = self.keyspace.get(key).map_err(storage_error)?;
        Ok(value.map(|v| v.to_vec()))
    }

    type Scan<'a> = FjallScan;

    fn scan(&self, range: &KeyRange) -> FjallScan {
        let end = range.end.clone().map_or(Bound::Unbounded, Bound::Excluded);
        // No fjall snapshot: the loose view is enough (ADR 0018), since the
        // Node filters every read by its Snapshot.
        let iter = self
            .keyspace
            .range((Bound::Included(range.start.clone()), end));
        FjallScan { iter: Some(iter) }
    }

    fn write_batch(&self, batch: WriteBatch) -> Result<()> {
        // Nothing reaches fjall until `commit`, so an early return writes
        // nothing.
        let mut fjall_batch = self.db.batch();
        for op in batch.into_ops() {
            match op {
                WriteOp::Put { key, value } => {
                    check_key_length(&key)?;
                    fjall_batch.insert(&self.keyspace, key, value);
                }
                WriteOp::Delete { key } => {
                    check_key_length(&key)?;
                    fjall_batch.remove(&self.keyspace, key);
                }
            }
        }
        fjall_batch.commit().map_err(storage_error)
    }

    fn flush(&self) -> Result<()> {
        self.db.persist(PersistMode::SyncAll).map_err(storage_error)
    }

    fn is_persistent(&self) -> bool {
        true
    }
}

/// An error for a key outside the contract's 1 to [`MAX_KEY_BYTES`] bytes,
/// which `fjall` would panic on. The Database Layer never writes one.
fn check_key_length(key: &[u8]) -> Result<()> {
    if key.is_empty() || key.len() > MAX_KEY_BYTES {
        return Err(StorageError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "a key of {} bytes is outside 1..={MAX_KEY_BYTES}",
                key.len()
            ),
        )));
    }
    Ok(())
}

/// The iterator [`FjallEngine::scan`] returns. It ends after its first
/// error.
pub struct FjallScan {
    /// `None` once an error has been returned.
    iter: Option<fjall::Iter>,
}

impl Iterator for FjallScan {
    type Item = Result<(Vec<u8>, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        let iter = self.iter.as_mut()?;
        let entry = iter.next()?;
        match entry.into_inner() {
            Ok((key, value)) => Some(Ok((key.to_vec(), value.to_vec()))),
            Err(e) => {
                self.iter = None;
                Some(Err(storage_error(e)))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use psdb_storage::StorageError;

    use super::storage_error;

    fn kind(e: fjall::Error) -> Option<io::ErrorKind> {
        match storage_error(e) {
            StorageError::Io(e) => Some(e.kind()),
            StorageError::Corruption(_) => None,
        }
    }

    #[test]
    fn errors_map_to_io_or_corruption() {
        let denied = || io::Error::from(io::ErrorKind::PermissionDenied);
        assert_eq!(
            kind(fjall::Error::Io(denied())),
            Some(io::ErrorKind::PermissionDenied)
        );
        assert_eq!(
            kind(fjall::Error::Storage(fjall::LsmError::Io(denied()))),
            Some(io::ErrorKind::PermissionDenied)
        );
        assert_eq!(kind(fjall::Error::Locked), Some(io::ErrorKind::WouldBlock));
        assert_eq!(kind(fjall::Error::Poisoned), Some(io::ErrorKind::Other));
        assert_eq!(
            kind(fjall::Error::KeyspaceDeleted),
            Some(io::ErrorKind::Other)
        );
        assert_eq!(kind(fjall::Error::InvalidTrailer), None);
        assert_eq!(kind(fjall::Error::Unrecoverable), None);
        assert_eq!(
            kind(fjall::Error::Storage(fjall::LsmError::Unrecoverable)),
            None
        );
    }
}
