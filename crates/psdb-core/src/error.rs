//! Errors returned by the Database Layer.

use std::fmt;

use bson::Bson;
use psdb_storage::StorageError;

use crate::collection_path::CollectionPath;
use crate::field_path::FieldPath;

/// Result type for Database Layer operations.
pub type Result<T> = std::result::Result<T, Error>;

/// Everything that can go wrong in the Database Layer.
///
/// New kinds of failure arrive with new features, so a `match` on it needs
/// a `_` arm.
///
/// # Errors every operation can return
///
/// The `# Errors` section of each function lists only what is particular
/// to it. Beyond that:
///
/// - Every read can fail with [`Error::Storage`] if the Storage Engine
///   fails, or [`Error::Corruption`] if stored data cannot be decoded.
/// - Every write in a Transaction can fail with
///   [`Error::TransactionTooLarge`], and then nothing is written.
/// - Every operation on a Collection fails with [`Error::NoSuchNamespace`]
///   or [`Error::NoSuchCollection`] if it does not exist at the
///   Transaction's Snapshot.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// Abort: a concurrent Transaction committed a write to the same key
    /// first (first-committer-wins). Retryable.
    WriteConflict,
    /// Abort: a Collection or Namespace this Transaction used was dropped or
    /// changed after its Snapshot (ADR 0006). Retryable.
    CollectionChanged,
    /// No Namespace with this name exists at the Transaction's Snapshot.
    NoSuchNamespace(String),
    /// No Collection with this name exists in the Namespace at the
    /// Transaction's Snapshot.
    NoSuchCollection(CollectionPath),
    /// A Namespace with this name already exists.
    NamespaceExists(String),
    /// A Collection with this name already exists in the Namespace.
    CollectionExists(CollectionPath),
    /// A Document with this Document ID already exists in the Collection.
    DuplicateId(Bson),
    /// Duplicate Value: the write would give two Documents the same value
    /// in a unique Index. Not an Abort, and not retryable.
    DuplicateValue(String),
    /// Type Mismatch: the write gives a Strict Field a value of another
    /// type. Not an Abort, and not retryable.
    TypeMismatch(String),
    /// Index Build Cancelled: the Index or its Collection was dropped while
    /// the Index was being built (ADR 0013). Not an Abort, and not
    /// retryable: retrying would undo the drop.
    IndexBuildCancelled,
    /// A Collection Schema change or Index definition breaks a rule, such
    /// as indexing a field whose type is not declared.
    InvalidSchema(String),
    /// The Collection already has an Index on this field.
    IndexExists {
        /// The Collection.
        collection: CollectionPath,
        /// The Field path.
        path: FieldPath,
    },
    /// The Collection has no Index on this field.
    NoSuchIndex {
        /// The Collection.
        collection: CollectionPath,
        /// The Field path.
        path: FieldPath,
    },
    /// An Index can only be created inside a Transaction while its
    /// Collection is empty; otherwise use
    /// [`Node::create_index`](crate::Node::create_index), which
    /// builds it on its own (ADR 0010).
    CollectionNotEmpty(CollectionPath),
    /// A Namespace or Collection name breaks the naming rules.
    InvalidName(String),
    /// A value cannot be used as a Document ID.
    InvalidId(String),
    /// A Document breaks a rule or limit.
    InvalidDocument(String),
    /// A filter cannot be parsed.
    InvalidFilter(String),
    /// Stored data could not be decoded.
    Corruption(String),
    /// No unused Namespace or Collection ID turned up in a bounded number
    /// of random draws (ADR 0006): almost every ID has been used.
    IdsExhausted,
    /// The Storage Engine failed.
    Storage(StorageError),
    /// Reading or writing the WAL failed. While opening a Node this is
    /// returned as is; during a commit it is the cause inside
    /// [`Error::CommitOutcomeUnknown`].
    Io(std::io::Error),
    /// The WAL file has the wrong magic number or an unknown format
    /// version. It was left untouched.
    UnrecognisedWal(String),
    /// Transaction Too Large: the write would grow the Write Set past
    /// [`Limits::max_write_set_bytes`](crate::Limits::max_write_set_bytes)
    /// (the write is not made), or the WAL Record would exceed 4 GiB
    /// (nothing is committed). Not an Abort, and not retryable.
    TransactionTooLarge,
    /// A key the commit would write exceeds
    /// [`MAX_KEY_BYTES`](psdb_storage::MAX_KEY_BYTES): an indexed value or
    /// a name is too long. Nothing is committed. Not retryable.
    KeyTooLarge,
    /// The commit could not be confirmed Durable, or was Durable but could
    /// not be Applied: the Transaction may or may not be present after the
    /// Node is reopened. Not an Abort, and not retryable. The Node
    /// is now poisoned.
    CommitOutcomeUnknown(Box<Error>),
    /// An earlier commit ended in [`Error::CommitOutcomeUnknown`], or a
    /// Checkpoint failed, so nothing more can commit or Checkpoint until
    /// the Node is reopened.
    Poisoned,
    /// Only a Node with a WAL over a Persistent engine can Checkpoint:
    /// trimming the WAL behind an engine that forgets would lose every
    /// trimmed commit on restart.
    CheckpointUnsupported,
}

impl Error {
    /// Whether retrying the whole Transaction may succeed. True for Aborts
    /// caused by concurrency.
    pub fn is_retryable(&self) -> bool {
        matches!(self, Error::WriteConflict | Error::CollectionChanged)
    }

    /// Whether the Node can no longer commit until it is reopened.
    pub fn requires_reopen(&self) -> bool {
        matches!(self, Error::CommitOutcomeUnknown(_) | Error::Poisoned)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::WriteConflict => {
                f.write_str("write conflict: a concurrent transaction committed first; retry")
            }
            Error::CollectionChanged => {
                f.write_str("collection changed: a collection used by this transaction was dropped or altered; retry")
            }
            Error::NoSuchNamespace(namespace) => write!(f, "namespace {namespace:?} does not exist"),
            Error::NoSuchCollection(collection) => {
                write!(f, "collection {collection} does not exist")
            }
            Error::NamespaceExists(namespace) => write!(f, "namespace {namespace:?} already exists"),
            Error::CollectionExists(collection) => {
                write!(f, "collection {collection} already exists")
            }
            Error::DuplicateId(id) => write!(f, "a document with _id {id} already exists"),
            Error::DuplicateValue(msg) => write!(f, "duplicate value: {msg}"),
            Error::TypeMismatch(msg) => write!(f, "type mismatch: {msg}"),
            Error::IndexBuildCancelled => f.write_str(
                "index build cancelled: the index or its collection was dropped while it was being built",
            ),
            Error::InvalidSchema(msg) => write!(f, "invalid schema: {msg}"),
            Error::IndexExists { collection, path } => {
                write!(f, "collection {collection} already has an index on {path}")
            }
            Error::NoSuchIndex { collection, path } => {
                write!(f, "collection {collection} has no index on {path}")
            }
            Error::CollectionNotEmpty(collection) => write!(
                f,
                "collection {collection} holds documents, so its index must be built outside a transaction"
            ),
            Error::InvalidName(msg) => write!(f, "invalid name: {msg}"),
            Error::InvalidId(msg) => write!(f, "invalid _id: {msg}"),
            Error::InvalidDocument(msg) => write!(f, "invalid document: {msg}"),
            Error::InvalidFilter(msg) => write!(f, "invalid filter: {msg}"),
            Error::Corruption(msg) => write!(f, "corrupted data: {msg}"),
            Error::IdsExhausted => f.write_str(
                "no unused namespace or collection ID found; almost every ID has been used",
            ),
            Error::Storage(e) => write!(f, "{e}"),
            Error::Io(e) => write!(f, "WAL I/O error: {e}"),
            Error::UnrecognisedWal(msg) => write!(f, "unrecognised WAL: {msg}"),
            Error::TransactionTooLarge => f.write_str(
                "transaction too large: its write set would exceed the configured limit or its WAL record 4 GiB",
            ),
            Error::KeyTooLarge => write!(
                f,
                "key too large: an indexed value or a name makes a key longer than {} bytes",
                psdb_storage::MAX_KEY_BYTES
            ),
            Error::CommitOutcomeUnknown(cause) => write!(
                f,
                "commit outcome unknown ({cause}); the transaction may or may not survive a reopen, and the node must be reopened"
            ),
            Error::Poisoned => f.write_str(
                "an earlier commit's outcome is unknown or a checkpoint failed, so nothing more can commit; reopen the node",
            ),
            Error::CheckpointUnsupported => f.write_str(
                "checkpoint unsupported: only a node with a WAL over a persistent storage engine can checkpoint",
            ),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Storage(e) => Some(e),
            Error::Io(e) => Some(e),
            Error::CommitOutcomeUnknown(cause) => Some(cause.as_ref()),
            _ => None,
        }
    }
}

impl From<StorageError> for Error {
    fn from(e: StorageError) -> Self {
        Error::Storage(e)
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}
