//! Shared setup for integration tests.
#![expect(clippy::unwrap_used, reason = "test code: a failure should panic")]
#![allow(dead_code, reason = "each test file uses only some of these")]

use std::sync::atomic::{AtomicBool, Ordering};

use psdb_core::wal::SimDisk;
use psdb_core::{CollectionPath, FieldPath, IdGenerator, Limits, Node, Result};
use psdb_storage::{KeyRange, StorageEngine, StorageError, WriteBatch};
use psdb_storage_memory::MemoryEngine;

/// A Node with `shop.orders` already created.
pub(crate) fn shop() -> Node<MemoryEngine> {
    let node = Node::new(MemoryEngine::new()).unwrap();
    node.create_namespace("shop").unwrap();
    node.create_collection(&collection("shop.orders")).unwrap();
    node
}

/// A durable Node over `disk`, replaying the WAL already on it.
pub(crate) fn open(disk: &SimDisk) -> Result<Node<MemoryEngine>> {
    Node::open_with(
        MemoryEngine::new(),
        disk.file(),
        Limits::default(),
        IdGenerator::default(),
    )
}

/// A durable Node over a fresh `disk`, with `shop.orders` already created.
pub(crate) fn durable_shop(disk: &SimDisk) -> Node<MemoryEngine> {
    let node = open(disk).unwrap();
    node.create_namespace("shop").unwrap();
    node.create_collection(&collection("shop.orders")).unwrap();
    node
}

/// The Collection path `path`, such as `shop.orders`.
pub(crate) fn collection(path: &str) -> CollectionPath {
    path.parse().unwrap()
}

/// The Field path `path`, such as `address.city`.
pub(crate) fn field_path(path: &str) -> FieldPath {
    path.parse().unwrap()
}

/// A `MemoryEngine` that says it is Persistent, so a Node over it can
/// Checkpoint. Its contents outlive a Node only while a test holds it, in
/// an `Arc`.
#[derive(Default)]
pub(crate) struct PersistentMemory {
    engine: MemoryEngine,
    fail_next_flush: AtomicBool,
}

impl PersistentMemory {
    /// Make the next flush fail.
    pub(crate) fn fail_next_flush(&self) {
        self.fail_next_flush.store(true, Ordering::Relaxed);
    }
}

impl StorageEngine for PersistentMemory {
    fn get(&self, key: &[u8]) -> psdb_storage::Result<Option<Vec<u8>>> {
        self.engine.get(key)
    }

    type Scan<'a> = <MemoryEngine as StorageEngine>::Scan<'a>;

    fn scan(&self, range: &KeyRange) -> Self::Scan<'_> {
        self.engine.scan(range)
    }

    fn write_batch(&self, batch: WriteBatch) -> psdb_storage::Result<()> {
        self.engine.write_batch(batch)
    }

    fn flush(&self) -> psdb_storage::Result<()> {
        if self.fail_next_flush.swap(false, Ordering::Relaxed) {
            return Err(StorageError::Io(std::io::Error::other(
                "injected flush failure",
            )));
        }
        Ok(())
    }

    fn is_persistent(&self) -> bool {
        true
    }
}
