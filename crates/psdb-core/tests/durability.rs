//! A durable Node: replay on open, Checkpoints, and poisoning when the WAL
//! or a Checkpoint fails.
#![expect(clippy::unwrap_used, reason = "test code: a failure should panic")]
#![expect(
    clippy::disallowed_methods,
    reason = "durability is tested on the real filesystem"
)]

mod common;

use common::{PersistentMemory, collection, durable_shop, open};

use std::path::Path;
use std::sync::Arc;

use bson::{Bson, doc};
use psdb_core::wal::SimDisk;
use psdb_core::{Error, FieldPath, FieldSchema, FieldType, IdGenerator, Limits, Node};
use psdb_storage::{KeyRange, StorageEngine, WriteBatch};
use psdb_storage_fjall::FjallEngine;
use psdb_storage_memory::MemoryEngine;

#[test]
fn reopen_replays_every_commit() {
    let disk = SimDisk::new();
    let node = durable_shop(&disk);
    node.insert(&collection("shop.orders"), doc! { "_id": 1, "v": 1 })
        .unwrap();
    node.insert(&collection("shop.orders"), doc! { "_id": 2, "v": 2 })
        .unwrap();
    let mut txn = node.begin_transaction();
    txn.replace(
        &collection("shop.orders"),
        &Bson::Int32(1),
        doc! { "v": 10 },
    )
    .unwrap();
    txn.delete(&collection("shop.orders"), &Bson::Int32(2))
        .unwrap();
    let last = txn.commit().unwrap();
    node.create_collection(&collection("shop.dropped")).unwrap();
    node.drop_collection(&collection("shop.dropped")).unwrap();
    drop(node);
    disk.power_loss(0);

    let node = open(&disk).unwrap();
    assert_eq!(
        node.find(&collection("shop.orders"), &doc! {}).unwrap(),
        [doc! { "_id": 1, "v": 10 }]
    );
    assert_eq!(node.list_collections("shop").unwrap(), ["orders"]);

    let next = node.begin_transaction();
    assert!(next.snapshot_ts() > last, "Snapshots see recovered commits");
    drop(next);
    node.insert(&collection("shop.orders"), doc! { "_id": 3 })
        .unwrap();
    drop(node);
    let node = open(&disk).unwrap();
    assert_eq!(
        node.find(&collection("shop.orders"), &doc! {})
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn a_data_directory_is_open_in_one_node_at_a_time() {
    let dir = std::env::temp_dir().join(format!("psdb-lock-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let node = Node::open(&dir, |_| Ok(MemoryEngine::new())).unwrap();
    assert!(matches!(
        Node::open(&dir, must_not_open),
        Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock
    ));
    drop(node);
    Node::open(&dir, |_| Ok(MemoryEngine::new())).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
}

/// An engine opener for a Node that must fail before opening its engine.
fn must_not_open(_: &Path) -> psdb_storage::Result<MemoryEngine> {
    panic!("a second Node must not touch the engine")
}

#[test]
fn the_engine_opens_in_the_engine_subdirectory() {
    let dir = std::env::temp_dir().join(format!("psdb-engine-path-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut engine_path = None;
    Node::open(&dir, |path| {
        engine_path = Some(path.to_path_buf());
        Ok(MemoryEngine::new())
    })
    .unwrap();
    assert_eq!(engine_path, Some(dir.join("engine")));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A durable Node over `engine` and the WAL on `disk`.
fn open_shared<E: StorageEngine>(
    engine: &Arc<E>,
    disk: &SimDisk,
) -> psdb_core::Result<Node<Arc<E>>> {
    Node::open_with(
        Arc::clone(engine),
        disk.file(),
        Limits::default(),
        IdGenerator::default(),
    )
}

/// Every key and value in `engine`.
fn contents(engine: &MemoryEngine) -> Vec<(Vec<u8>, Vec<u8>)> {
    engine
        .scan(&KeyRange::all())
        .collect::<psdb_storage::Result<_>>()
        .unwrap()
}

#[test]
fn reopen_over_the_same_engine_replays_only_newer_records() {
    let (engine, disk) = (Arc::new(MemoryEngine::new()), SimDisk::new());
    let node = open_shared(&engine, &disk).unwrap();
    node.create_namespace("shop").unwrap();
    node.create_collection(&collection("shop.orders")).unwrap();
    node.insert(&collection("shop.orders"), doc! { "_id": 1 })
        .unwrap();
    node.delete(&collection("shop.orders"), &Bson::Int32(1))
        .unwrap();
    let mut txn = node.begin_transaction();
    txn.insert(&collection("shop.orders"), doc! { "_id": 2 })
        .unwrap();
    let last = txn.commit().unwrap();
    // Removes `_id: 1`'s Versions; replaying its WAL Records would bring them back.
    node.collect_garbage().unwrap();
    let before = contents(&engine);
    drop(node);

    let node = open_shared(&engine, &disk).unwrap();
    assert_eq!(contents(&engine), before, "nothing replayed");
    let mut txn = node.begin_transaction();
    txn.insert(&collection("shop.orders"), doc! { "_id": 3 })
        .unwrap();
    assert_eq!(txn.commit().unwrap(), last + 1);
    drop(node);

    // The WAL agrees: a fresh engine replays every Record.
    let node = open(&disk).unwrap();
    assert_eq!(
        node.find(&collection("shop.orders"), &doc! {}).unwrap(),
        [doc! { "_id": 2 }, doc! { "_id": 3 }]
    );
}

#[test]
fn reopen_over_a_lagging_engine_replays_what_it_lacks() {
    let disk = SimDisk::new();
    let node = durable_shop(&disk);
    drop(node);
    // An engine that holds the first two commits only, as a crash may leave it.
    let engine = Arc::new(MemoryEngine::new());
    let node = open_shared(&engine, &disk).unwrap();
    drop(node);
    let node = open(&disk).unwrap();
    node.insert(&collection("shop.orders"), doc! { "_id": 1 })
        .unwrap();
    drop(node);

    let node = open_shared(&engine, &disk).unwrap();
    assert_eq!(
        node.find(&collection("shop.orders"), &doc! {}).unwrap(),
        [doc! { "_id": 1 }]
    );
}

#[test]
fn engine_ahead_of_the_wal_or_without_applied_up_to_is_refused() {
    let engine = Arc::new(MemoryEngine::new());
    durable_shop_over(&engine, &SimDisk::new());
    assert!(matches!(
        open_shared(&engine, &SimDisk::new()),
        Err(Error::Corruption(_))
    ));

    let with_data = MemoryEngine::new();
    let mut batch = WriteBatch::new();
    batch.put(b"k".to_vec(), b"v".to_vec());
    with_data.write_batch(batch).unwrap();
    let with_data = Arc::new(with_data);
    assert!(matches!(
        open_shared(&with_data, &SimDisk::new()),
        Err(Error::Corruption(_))
    ));
    assert!(matches!(Node::new(with_data), Err(Error::Corruption(_))));
}

#[test]
fn a_node_without_a_wal_reopens_its_engine() {
    let engine = Arc::new(MemoryEngine::new());
    let node = Node::new(Arc::clone(&engine)).unwrap();
    node.create_namespace("shop").unwrap();
    drop(node);
    let node = Node::new(engine).unwrap();
    assert_eq!(node.list_namespaces().unwrap(), ["shop"]);
    node.create_namespace("toys").unwrap();
}

/// Create `shop.orders` in a durable Node over `engine`, then drop it.
fn durable_shop_over(engine: &Arc<MemoryEngine>, disk: &SimDisk) {
    let node = open_shared(engine, disk).unwrap();
    node.create_namespace("shop").unwrap();
    node.create_collection(&collection("shop.orders")).unwrap();
}

#[test]
fn failed_fsync_poisons_and_leaves_the_outcome_unknown() {
    let disk = SimDisk::new();
    let node = durable_shop(&disk);
    node.insert(&collection("shop.orders"), doc! { "_id": 1 })
        .unwrap();

    disk.fail_next_sync();
    let err = node
        .insert(&collection("shop.orders"), doc! { "_id": 2 })
        .unwrap_err();
    assert!(matches!(err, Error::CommitOutcomeUnknown(_)), "{err}");
    assert!(!err.is_retryable());

    let later = node
        .insert(&collection("shop.orders"), doc! { "_id": 3 })
        .unwrap_err();
    assert!(matches!(later, Error::Poisoned), "{later}");
    assert!(
        matches!(
            node.get(&collection("shop.orders"), &Bson::Int32(1)),
            Err(Error::Poisoned)
        ),
        "even read-only commits fail"
    );
    drop(node);

    // The unsynced record is still in the page cache: reopening without a
    // power loss finds it, although its commit reported failure. This is
    // why the outcome is unknown rather than an Abort.
    let ids = |node: &Node<MemoryEngine>| -> Vec<Bson> {
        node.find(&collection("shop.orders"), &doc! {})
            .unwrap()
            .into_iter()
            .map(|d| d.get("_id").unwrap().clone())
            .collect()
    };
    assert_eq!(ids(&open(&disk).unwrap()), [Bson::Int32(1), Bson::Int32(2)]);
    // Opening synced what it replayed, so a power loss now keeps it: what
    // a Node serves is always Durable.
    disk.power_loss(0);
    assert_eq!(ids(&open(&disk).unwrap()), [Bson::Int32(1), Bson::Int32(2)]);

    // A power loss before any reopen loses it.
    let disk = SimDisk::new();
    let node = durable_shop(&disk);
    node.insert(&collection("shop.orders"), doc! { "_id": 1 })
        .unwrap();
    disk.fail_next_sync();
    node.insert(&collection("shop.orders"), doc! { "_id": 2 })
        .unwrap_err();
    drop(node);
    disk.power_loss(0);
    assert_eq!(ids(&open(&disk).unwrap()), [Bson::Int32(1)]);
}

/// A durable Node over a Persistent engine, with `shop.orders` already
/// created in commits 1 and 2.
fn persistent_shop(engine: &Arc<PersistentMemory>, disk: &SimDisk) -> Node<Arc<PersistentMemory>> {
    let node = open_shared(engine, disk).unwrap();
    node.create_namespace("shop").unwrap();
    node.create_collection(&collection("shop.orders")).unwrap();
    node
}

/// Magic, format version, `trimmed_up_to` and their CRC32C: a WAL holding
/// no Record.
const HEADER_BYTES: usize = 24;

#[test]
fn a_checkpoint_trims_the_wal_and_reopens_where_it_left_off() {
    let (engine, disk) = (Arc::new(PersistentMemory::default()), SimDisk::new());
    let node = persistent_shop(&engine, &disk);
    node.insert(&collection("shop.orders"), doc! { "_id": 1 })
        .unwrap();
    assert_eq!(node.checkpoint().unwrap(), 3);
    assert_eq!(disk.contents().len(), HEADER_BYTES);
    assert_eq!(node.checkpoint().unwrap(), 3, "runs with nothing new");
    drop(node);
    disk.power_loss(0);

    let node = open_shared(&engine, &disk).unwrap();
    assert_eq!(
        node.find(&collection("shop.orders"), &doc! {}).unwrap(),
        [doc! { "_id": 1 }]
    );
    let mut txn = node.begin_transaction();
    txn.insert(&collection("shop.orders"), doc! { "_id": 2 })
        .unwrap();
    assert_eq!(txn.commit().unwrap(), 4);
    drop(node);

    // An engine missing commits the WAL no longer holds lost flushed data.
    assert!(matches!(
        open_shared(&Arc::new(PersistentMemory::default()), &disk),
        Err(Error::Corruption(_))
    ));
}

#[test]
fn a_checkpoint_needs_a_wal_and_a_persistent_engine() {
    let disk = SimDisk::new();
    let node = durable_shop(&disk);
    let before = disk.contents();
    assert!(matches!(
        node.checkpoint(),
        Err(Error::CheckpointUnsupported)
    ));
    assert_eq!(disk.contents(), before);

    let node = Node::new(PersistentMemory::default()).unwrap();
    assert!(matches!(
        node.checkpoint(),
        Err(Error::CheckpointUnsupported)
    ));
}

#[test]
fn a_poisoned_node_does_not_checkpoint() {
    let (engine, disk) = (Arc::new(PersistentMemory::default()), SimDisk::new());
    let node = persistent_shop(&engine, &disk);
    disk.fail_next_sync();
    node.insert(&collection("shop.orders"), doc! { "_id": 1 })
        .unwrap_err();
    let before = disk.contents();
    assert!(matches!(node.checkpoint(), Err(Error::Poisoned)));
    assert_eq!(disk.contents(), before);
}

#[test]
fn a_failed_engine_flush_poisons_and_leaves_the_wal() {
    let (engine, disk) = (Arc::new(PersistentMemory::default()), SimDisk::new());
    let node = persistent_shop(&engine, &disk);
    let before = disk.contents();
    engine.fail_next_flush();
    assert!(matches!(node.checkpoint(), Err(Error::Storage(_))));
    assert!(matches!(
        node.insert(&collection("shop.orders"), doc! { "_id": 1 }),
        Err(Error::Poisoned)
    ));
    assert_eq!(disk.contents(), before);
}

#[test]
fn a_failed_wal_replace_poisons() {
    let (engine, disk) = (Arc::new(PersistentMemory::default()), SimDisk::new());
    let node = persistent_shop(&engine, &disk);
    // Power is cut before the new WAL replaces the old one.
    disk.crash_after(0, 0);
    assert!(matches!(node.checkpoint(), Err(Error::Io(_))));
    assert!(matches!(
        node.insert(&collection("shop.orders"), doc! { "_id": 1 }),
        Err(Error::Poisoned)
    ));
    drop(node);
    let node = open_shared(&engine, &disk).unwrap();
    assert_eq!(node.list_collections("shop").unwrap(), ["orders"]);
}

#[test]
fn index_build_chunks_commit_through_the_poisoning_path() {
    let disk = SimDisk::new();
    let node = durable_shop(&disk);
    let orders = collection("shop.orders");
    let total: FieldPath = "total".parse().unwrap();
    node.insert(&orders, doc! { "total": 1 }).unwrap();
    let field = FieldSchema {
        field_type: FieldType::Int,
        strict: false,
    };
    node.set_field_type(&orders, &total, field).unwrap();

    disk.fail_next_sync();
    assert!(matches!(
        node.create_index(&orders, &total, false),
        Err(Error::CommitOutcomeUnknown(_))
    ));
    assert!(matches!(
        node.create_index(&orders, &total, false),
        Err(Error::Poisoned)
    ));
}

#[test]
fn failed_append_poisons() {
    let disk = SimDisk::new();
    let node = durable_shop(&disk);
    disk.fail_next_append();
    assert!(matches!(
        node.insert(&collection("shop.orders"), doc! { "_id": 1 }),
        Err(Error::CommitOutcomeUnknown(_))
    ));
    assert!(matches!(
        node.insert(&collection("shop.orders"), doc! { "_id": 2 }),
        Err(Error::Poisoned)
    ));
}

#[test]
fn a_node_on_fjall_reads_its_data_after_a_checkpoint_and_reopening() {
    let dir = std::env::temp_dir().join(format!("psdb-fjall-node-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let node = Node::open(&dir, FjallEngine::open).unwrap();
    node.create_namespace("shop").unwrap();
    node.create_collection(&collection("shop.orders")).unwrap();
    node.insert(&collection("shop.orders"), doc! { "_id": 1, "v": 1 })
        .unwrap();
    assert_eq!(node.checkpoint().unwrap(), 3);
    assert_eq!(
        std::fs::metadata(dir.join("wal")).unwrap().len(),
        HEADER_BYTES as u64
    );
    drop(node);

    let node = Node::open(&dir, FjallEngine::open).unwrap();
    assert_eq!(
        node.get(&collection("shop.orders"), &Bson::Int32(1))
            .unwrap(),
        Some(doc! { "_id": 1, "v": 1 })
    );
    drop(node);
    std::fs::remove_dir_all(&dir).unwrap();
}
