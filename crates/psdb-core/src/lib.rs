//! The PalimpsestDB Database Layer.
//!
//! Everything above the Storage Engine that gives bytes meaning: Documents,
//! the Catalog of Namespaces and Collections, Versions, and Transactions
//! under Snapshot Isolation. See `GLOSSARY.md` for the vocabulary and
//! `docs/adr/` for the decisions behind the design.
//!
//! v0.4 is thread-safe for embedded use with plain threads. A Node opened
//! with [`Node::open`] is durable through a WAL; each open replays the WAL
//! Records the engine does not hold yet, and [`Node::checkpoint`] trims them
//! once a Persistent engine has flushed them. Old Versions are removed only
//! when [`Node::collect_garbage`] is called. `find` reads candidates from a
//! single-field Index when one fits the filter (see [`Node::create_index`])
//! and scans the whole Collection otherwise.
//!
//! Start with [`Node`].

mod catalog;
mod collection_path;
mod commit_lock;
mod document;
mod error;
mod field_path;
mod filter;
mod gc;
mod index;
mod keys;
mod mvcc;
mod node;
mod schema;
mod transaction;
pub mod wal;

pub use collection_path::CollectionPath;
pub use document::{Limits, MAX_NAME_BYTES};
pub use error::{Error, Result};
pub use field_path::FieldPath;
pub use filter::{CompareOp, Filter};
#[cfg(any(test, feature = "testing"))]
pub use gc::GcPass;
pub use gc::GcStats;
#[cfg(any(test, feature = "testing"))]
pub use index::IndexBuild;
pub use index::{IndexInfo, IndexState};
pub use keys::MAX_ID_BYTES;
pub use node::{IdGenerator, Node};
pub use schema::{FieldSchema, FieldType};
pub use transaction::Transaction;
