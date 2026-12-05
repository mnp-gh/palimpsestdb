//! The Storage Engine contract for PalimpsestDB.
//!
//! A Storage Engine is an ordered store of byte keys to byte values with
//! atomic batched writes. It knows nothing about Documents, Versions or
//! Transactions: those live in the Database Layer (see ADR 0001).
//!
//! Every implementation must pass [`conformance::run_all`] and
//! [`conformance::run_reopen`].

use std::fmt;

pub mod conformance;

/// The longest key a Storage Engine must accept, in bytes (see
/// [`StorageEngine`] rule 6).
pub const MAX_KEY_BYTES: usize = 65_535;

/// A half-open range of keys, `[start, end)`, compared byte by byte.
///
/// `end: None` means "to the end of the keyspace".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyRange {
    /// First key included in the range.
    pub start: Vec<u8>,
    /// First key excluded from the range, or `None` for unbounded.
    pub end: Option<Vec<u8>>,
}

impl KeyRange {
    /// The range `[start, end)`.
    pub fn new(start: impl Into<Vec<u8>>, end: impl Into<Vec<u8>>) -> Self {
        Self {
            start: start.into(),
            end: Some(end.into()),
        }
    }

    /// Every key.
    pub fn all() -> Self {
        Self {
            start: Vec::new(),
            end: None,
        }
    }

    /// Every key that starts with `prefix`.
    ///
    /// ```
    /// use psdb_storage::KeyRange;
    /// let r = KeyRange::prefix(b"ab");
    /// assert!(r.contains(b"ab") && r.contains(b"ab\xff\xff"));
    /// assert!(!r.contains(b"ac") && !r.contains(b"a"));
    /// ```
    pub fn prefix(prefix: &[u8]) -> Self {
        Self {
            start: prefix.to_vec(),
            end: prefix_successor(prefix),
        }
    }

    /// Whether `key` falls inside this range.
    pub fn contains(&self, key: &[u8]) -> bool {
        key >= self.start.as_slice() && self.end.as_deref().is_none_or(|end| key < end)
    }

    /// The keys in both `self` and `other`. An unbounded end counts as
    /// above every key. The result may be empty (`end <= start`).
    ///
    /// ```
    /// use psdb_storage::KeyRange;
    /// let r = KeyRange::new(b"b", b"d").intersect(&KeyRange::prefix(b"c"));
    /// assert_eq!(r, KeyRange::new(b"c", b"d"));
    /// assert_eq!(KeyRange::all().intersect(&r), r);
    /// ```
    #[must_use]
    pub fn intersect(&self, other: &KeyRange) -> KeyRange {
        let end = match (&self.end, &other.end) {
            (Some(a), Some(b)) => Some(a.min(b).clone()),
            (Some(e), None) | (None, Some(e)) => Some(e.clone()),
            (None, None) => None,
        };
        KeyRange {
            start: self.start.clone().max(other.start.clone()),
            end,
        }
    }
}

/// The smallest key greater than every key starting with `prefix`, or `None`
/// if no such key exists (the prefix is empty or all `0xFF`).
fn prefix_successor(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut end = prefix.to_vec();
    while let Some(last) = end.pop() {
        if last < 0xFF {
            end.push(last + 1);
            return Some(end);
        }
    }
    None
}

/// One write inside a [`WriteBatch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteOp {
    /// Set `key` to `value`, replacing any existing value.
    Put {
        /// The key to write.
        key: Vec<u8>,
        /// The value to store.
        value: Vec<u8>,
    },
    /// Remove `key`. Deleting a missing key is not an error.
    Delete {
        /// The key to remove.
        key: Vec<u8>,
    },
}

/// An ordered list of writes applied atomically by
/// [`StorageEngine::write_batch`]. When two ops touch the same key, the later
/// one wins.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WriteBatch {
    ops: Vec<WriteOp>,
}

impl WriteBatch {
    /// An empty batch.
    pub fn new() -> Self {
        Self::default()
    }

    /// Append a put.
    pub fn put(&mut self, key: impl Into<Vec<u8>>, value: impl Into<Vec<u8>>) -> &mut Self {
        self.ops.push(WriteOp::Put {
            key: key.into(),
            value: value.into(),
        });
        self
    }

    /// Append a delete.
    pub fn delete(&mut self, key: impl Into<Vec<u8>>) -> &mut Self {
        self.ops.push(WriteOp::Delete { key: key.into() });
        self
    }

    /// The ops in the order they were added.
    pub fn ops(&self) -> &[WriteOp] {
        &self.ops
    }

    /// Consume the batch, yielding its ops in order.
    pub fn into_ops(self) -> Vec<WriteOp> {
        self.ops
    }
}

/// A failure inside a Storage Engine.
#[derive(Debug)]
pub enum StorageError {
    /// The underlying I/O failed.
    Io(std::io::Error),
    /// The engine found data it cannot interpret.
    Corruption(String),
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StorageError::Io(e) => write!(f, "storage I/O error: {e}"),
            StorageError::Corruption(msg) => write!(f, "storage corruption: {msg}"),
        }
    }
}

impl std::error::Error for StorageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            StorageError::Io(e) => Some(e),
            StorageError::Corruption(_) => None,
        }
    }
}

impl From<std::io::Error> for StorageError {
    fn from(e: std::io::Error) -> Self {
        StorageError::Io(e)
    }
}

/// Result type for Storage Engine operations.
pub type Result<T> = std::result::Result<T, StorageError>;

/// The contract every Storage Engine must honour.
///
/// The Database Layer relies on each rule below; [`conformance::run_all`]
/// checks them.
///
/// 1. **Byte order.** Keys compare lexicographically as unsigned bytes
///    (like `memcmp`, shorter key first on a tie). [`scan`](Self::scan)
///    yields keys in ascending order.
/// 2. **Atomic batches.** After [`write_batch`](Self::write_batch) returns,
///    every op in the batch is visible to later reads. After a crash, either
///    the whole batch is present or none of it is.
/// 3. **Ordered batches.** Batches take effect in the order their
///    `write_batch` calls returned. After a crash, if a batch survived then
///    every earlier batch survived too.
/// 4. **Read your writes.** Reads reflect every batch whose `write_batch`
///    call has returned.
/// 5. **Durability is optional.** `write_batch` need not reach disk;
///    durability comes from the Database Layer's WAL (ADR 0004).
///    [`flush`](Self::flush) makes everything written so far durable, if the
///    engine is Persistent at all ([`is_persistent`](Self::is_persistent)).
/// 6. **Key length.** Callers write only keys of 1 to [`MAX_KEY_BYTES`]
///    bytes; an engine may fail or panic on others.
///
/// Engines are `Send + Sync`: every method takes `&self`, so implementations
/// use interior mutability.
///
/// # Errors
///
/// Every method fails with [`StorageError::Io`] if the medium fails, and a
/// read with [`StorageError::Corruption`] if stored data cannot be
/// interpreted.
pub trait StorageEngine: Send + Sync {
    /// The value stored at `key`, if any.
    ///
    /// # Errors
    ///
    /// See [the trait's](StorageEngine#errors).
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>>;

    /// The iterator [`scan`](Self::scan) returns.
    type Scan<'a>: Iterator<Item = Result<(Vec<u8>, Vec<u8>)>>
    where
        Self: 'a;

    /// Every key in `range` with its value, in ascending key order, pulled
    /// one at a time. An empty range (`end <= start`), such as one from
    /// [`KeyRange::intersect`], yields nothing.
    ///
    /// The caller may write to the engine between `next` calls; the
    /// iterator promises only a loose view (ADR 0018). A key not written
    /// while the iterator is alive comes exactly once, with its value. A
    /// key written meanwhile may come with its new value, its old value, or
    /// not at all. After an `Err` the iterator yields `None`. An engine that
    /// freezes its view when the scan starts satisfies this.
    ///
    /// # Errors
    ///
    /// The iterator yields [the trait's](StorageEngine#errors).
    fn scan(&self, range: &KeyRange) -> Self::Scan<'_>;

    /// Apply every op in `batch` atomically, in order.
    ///
    /// # Errors
    ///
    /// See [the trait's](StorageEngine#errors).
    fn write_batch(&self, batch: WriteBatch) -> Result<()>;

    /// Make every batch written so far durable. A no-op for engines that
    /// keep nothing on disk.
    ///
    /// # Errors
    ///
    /// See [the trait's](StorageEngine#errors).
    fn flush(&self) -> Result<()>;

    /// Whether what [`flush`](Self::flush) made durable survives a
    /// restart. Only a Persistent engine may be Checkpointed: trimming the
    /// WAL behind one that forgets would lose every trimmed commit
    /// (ADR 0015).
    fn is_persistent(&self) -> bool {
        false
    }
}

/// A shared engine, so a test can reopen a Node over the engine a dropped
/// one used. Test-only: two live Nodes over one engine would hand out the
/// same Commit Timestamps and overwrite each other's Versions.
#[cfg(feature = "testing")]
impl<E: StorageEngine + ?Sized> StorageEngine for std::sync::Arc<E> {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        (**self).get(key)
    }

    type Scan<'a>
        = E::Scan<'a>
    where
        Self: 'a;

    fn scan(&self, range: &KeyRange) -> Self::Scan<'_> {
        (**self).scan(range)
    }

    fn write_batch(&self, batch: WriteBatch) -> Result<()> {
        (**self).write_batch(batch)
    }

    fn flush(&self) -> Result<()> {
        (**self).flush()
    }

    fn is_persistent(&self) -> bool {
        (**self).is_persistent()
    }
}
