//! Indexes, the Collection Schema, Strict Fields and unique Indexes
//! (ADR 0010, ADR 0011).
#![expect(clippy::unwrap_used, reason = "test code: a failure should panic")]

mod common;

use common::{collection, durable_shop, field_path};

use bson::oid::ObjectId;
use bson::spec::BinarySubtype;
use bson::{Binary, Bson, DateTime, Document, doc};
use proptest::prelude::*;
use psdb_core::wal::SimDisk;
use psdb_core::{
    CollectionPath, Error, FieldSchema, FieldType, IndexInfo, IndexState, Limits, Node, Transaction,
};
use psdb_storage_memory::MemoryEngine;

fn field(field_type: FieldType, strict: bool) -> FieldSchema {
    FieldSchema { field_type, strict }
}

/// The `_id`s of `docs`, sorted, since `find` promises no order (ADR 0017).
fn ids(docs: &[Document]) -> Vec<Bson> {
    let mut ids: Vec<Bson> = docs.iter().map(|d| d.get("_id").unwrap().clone()).collect();
    ids.sort_by_key(|id| id.as_i32().expect("every _id in these tests is an int"));
    ids
}

/// `shop.orders` with `path` declared and indexed.
fn indexed(path: &str, field_type: FieldType, strict: bool, unique: bool) -> Node<MemoryEngine> {
    let node = common::shop();
    let path = field_path(path);
    node.set_field_type(&collection("shop.orders"), &path, field(field_type, strict))
        .unwrap();
    node.create_index(&collection("shop.orders"), &path, unique)
        .unwrap();
    node
}

#[derive(Debug, Clone)]
enum Op {
    Insert(i32, Option<Bson>),
    Replace(i32, Option<Bson>),
    Delete(i32),
}

fn value() -> impl Strategy<Value = Bson> {
    let typed: Vec<_> = FieldType::ALL.into_iter().map(value_of).collect();
    prop_oneof![
        prop::strategy::Union::new(typed),
        Just(Bson::Null),
        Just(Bson::Array(vec![Bson::Int32(1)])),
        Just(Bson::Document(doc! { "x": 1 })),
    ]
}

/// Few distinct values of `field_type`, so that equal values, and ints,
/// doubles and coerced keys, collide often.
fn value_of(field_type: FieldType) -> BoxedStrategy<Bson> {
    match field_type {
        FieldType::Int => prop_oneof![
            (-3i32..3).prop_map(Bson::Int32),
            (-3i64..3).prop_map(Bson::Int64),
        ]
        .boxed(),
        FieldType::Double => {
            prop::sample::select(vec![-1.5, -0.0, 0.5, 1.0, 2.5, f64::NAN, f64::INFINITY])
                .prop_map(Bson::Double)
                .boxed()
        }
        FieldType::String => prop::sample::select(vec!["a", "b", "1"])
            .prop_map(|s| Bson::String(s.into()))
            .boxed(),
        FieldType::Date => prop::sample::select(vec![-1i64, 0, 5])
            .prop_map(|ms| Bson::DateTime(DateTime::from_millis(ms)))
            .boxed(),
        FieldType::Bool => any::<bool>().prop_map(Bson::Boolean).boxed(),
        FieldType::ObjectId => prop::sample::select(vec![1u8, 2])
            .prop_map(|b| Bson::ObjectId(ObjectId::from_bytes([b; 12])))
            .boxed(),
        FieldType::Binary => prop::sample::select(vec![vec![], vec![1u8], vec![1, 0]])
            .prop_map(|bytes| {
                Bson::Binary(Binary {
                    subtype: BinarySubtype::Generic,
                    bytes,
                })
            })
            .boxed(),
        other => panic!("no values for {other:?}; add them here"),
    }
}

/// Writes to `_id`s that collide often, with values mostly of `field_type`:
/// a Strict Field refuses the others, so drawing every type evenly would
/// leave an Index on one almost empty.
fn op(field_type: FieldType) -> impl Strategy<Value = Op> {
    // Negative too, so `_id` ranges cross zero.
    let id = -3..4i32;
    let maybe_value =
        prop::option::weighted(0.8, prop_oneof![3 => value_of(field_type), 1 => value()]);
    prop_oneof![
        (id.clone(), maybe_value.clone()).prop_map(|(i, v)| Op::Insert(i, v)),
        (id.clone(), maybe_value).prop_map(|(i, v)| Op::Replace(i, v)),
        id.prop_map(Op::Delete),
    ]
}

fn comparison() -> impl Strategy<Value = Document> {
    let op = prop::sample::select(vec!["$eq", "$gt", "$gte", "$lt", "$lte", "$ne"]);
    (op, value()).prop_map(|(op, v)| doc! { "a.v": { op: v } })
}

fn id_comparison() -> impl Strategy<Value = Document> {
    let op = prop::sample::select(vec!["$eq", "$gt", "$gte", "$lt", "$lte", "$ne"]);
    let id = prop_oneof![
        (-4i32..5).prop_map(Bson::Int32),
        (-4i64..5).prop_map(Bson::Int64),
        prop::sample::select(vec![-1.5, 0.5, 2.0, f64::NAN, f64::NEG_INFINITY])
            .prop_map(Bson::Double),
        Just(Bson::String("1".into())),
        Just(Bson::Null),
    ];
    (op, id).prop_map(|(op, v)| doc! { "_id": { op: v } })
}

fn filter() -> impl Strategy<Value = Document> {
    prop_oneof![
        comparison(),
        id_comparison(),
        (id_comparison(), comparison()).prop_map(|(x, y)| doc! { "$and": [x, y] }),
        (id_comparison(), comparison()).prop_map(|(x, y)| doc! { "$or": [x, y] }),
        (comparison(), comparison()).prop_map(|(x, y)| doc! { "$or": [x, y] }),
        (comparison(), comparison(), comparison())
            .prop_map(|(x, y, z)| doc! { "$and": [x, { "$or": [y, z] }] }),
        // `a.w` is never indexed and always missing, so this branch matches
        // every Document: an Index union over the other branch alone would
        // miss them.
        comparison().prop_map(|x| doc! { "$or": [x, { "a.w": null }] }),
    ]
}

fn doc_with(id: i32, v: Option<&Bson>) -> Document {
    if let Some(v) = v {
        doc! { "_id": id, "a": { "v": v.clone() } }
    } else {
        doc! { "_id": id, "a": {} }
    }
}

/// Apply `op` to `shop.orders`, which gets the Index, then to `shop.plain`,
/// which never does. A write refused in `orders` is not made in `plain`
/// either, so a write a unique Index refuses keeps the two the same.
fn apply(txn: &mut Transaction<'_, MemoryEngine>, op: &Op) -> psdb_core::Result<()> {
    for coll in [collection("shop.orders"), collection("shop.plain")] {
        match op {
            Op::Insert(id, v) => txn.insert(&coll, doc_with(*id, v.as_ref())).map(|_| ())?,
            Op::Replace(id, v) => txn
                .replace(&coll, &Bson::Int32(*id), doc_with(*id, v.as_ref()))
                .map(|_| ())?,
            Op::Delete(id) => txn.delete(&coll, &Bson::Int32(*id)).map(|_| ())?,
        }
    }
    Ok(())
}

/// Index `a.v` in `shop.orders`. A unique build may meet Documents that
/// already share a value; then `orders` stays unindexed.
fn create_index(node: &Node<MemoryEngine>, unique: bool) {
    match node.create_index(&collection("shop.orders"), &field_path("a.v"), unique) {
        Err(Error::DuplicateValue(_)) if unique => {}
        other => other.unwrap(),
    }
}

/// A write may fail only for a reason the generated writes can cause.
fn check_failure_reason(outcome: psdb_core::Result<()>, unique: bool) -> Result<(), TestCaseError> {
    match outcome {
        Ok(()) | Err(Error::TypeMismatch(_) | Error::DuplicateId(_)) => Ok(()),
        Err(Error::DuplicateValue(_)) if unique => Ok(()),
        Err(e) => Err(TestCaseError::fail(format!("unexpected {e:?}"))),
    }
}

/// `find` in `orders` and in `plain` return the same Documents.
fn same_in_both(
    find: &mut dyn FnMut(&CollectionPath) -> psdb_core::Result<Vec<Document>>,
    filter: &Document,
) -> Result<(), TestCaseError> {
    // Compared by _id: a Document holding NaN never equals itself.
    let want = ids(&find(&collection("shop.plain")).unwrap());
    prop_assert_eq!(
        ids(&find(&collection("shop.orders")).unwrap()),
        want,
        "{}",
        filter
    );
    Ok(())
}

proptest! {
    /// Whatever the writes and the indexed field's Field Type, whether the
    /// Index is unique, and whether it existed before the writes or was
    /// built after some of them, `find` through it returns exactly what a
    /// full scan of an unindexed Collection returns: both for committed
    /// Documents and in a Transaction that has written more of its own.
    #[test]
    fn index_backed_find_matches_a_full_scan(
        (field_type, ops, own_writes) in prop::sample::select(FieldType::ALL.to_vec())
            .prop_flat_map(|ty| (
                Just(ty),
                prop::collection::vec(op(ty), 0..30),
                prop::collection::vec(op(ty), 0..10),
            )),
        strict in any::<bool>(),
        unique in any::<bool>(),
        build_after in 0..30usize,
        filters in prop::collection::vec(filter(), 1..8),
    ) {
        let node = common::shop();
        node.create_collection(&collection("shop.plain")).unwrap();
        // A unique Index needs a Strict Field. Both Collections declare it,
        // so they refuse the same Type Mismatches.
        let declared = field(field_type, strict || unique);
        for coll in ["shop.orders", "shop.plain"] {
            node.set_field_type(&collection(coll), &field_path("a.v"), declared).unwrap();
        }
        for (n, op) in ops.iter().enumerate() {
            if n == build_after {
                create_index(&node, unique);
            }
            // What each write did is checked by comparing the Collections;
            // here only that it failed, if it did, for a reason it may.
            check_failure_reason(node.run(|t| apply(t, op)), unique)?;
        }
        if build_after >= ops.len() {
            create_index(&node, unique);
        }
        // An equality on every value written, so that a value two Documents
        // share is always looked up, as well as the random filters.
        let written = ops.iter().chain(&own_writes).filter_map(|op| match op {
            Op::Insert(_, Some(v)) | Op::Replace(_, Some(v)) => Some(doc! { "a.v": v.clone() }),
            _ => None,
        });
        let filters: Vec<Document> = filters
            .into_iter()
            .chain([doc! { "a.v": null }])
            .chain(written)
            .collect();
        for f in &filters {
            same_in_both(&mut |coll| node.find(coll, f), f)?;
        }
        let mut txn = node.begin_transaction();
        for op in &own_writes {
            check_failure_reason(apply(&mut txn, op), unique)?;
        }
        for f in &filters {
            same_in_both(&mut |coll| txn.find(coll, f)?.collect(), f)?;
        }
    }
}

/// A build that spans several chunks of Documents, the last holding one,
/// indexes every Document.
#[test]
fn build_across_chunks_matches_a_full_scan() {
    let filters = [
        doc! { "a.v": 3 },
        doc! { "a.v": { "$gte": 2 } },
        doc! { "a.v": { "$lt": 1500 } },
        doc! { "a.v": 2048 },
        doc! { "a.v": "s1" },
        doc! { "a.v": { "$gt": "s2" } },
        doc! { "a.v": null },
    ];
    for (field_type, unique) in [
        (FieldType::Int, false),
        (FieldType::String, false),
        (FieldType::Int, true),
    ] {
        let node = common::shop();
        node.create_collection(&collection("shop.plain")).unwrap();
        // Two chunks of 1024 Documents and one of 1.
        node.run(|t| {
            for i in 0..2049 {
                let v = match (unique, i % 3) {
                    (true, _) => Bson::Int32(i),
                    (false, 0) => Bson::Int32(i % 7),
                    (false, 1) => Bson::String(format!("s{}", i % 5)),
                    (false, _) => Bson::Null,
                };
                apply(t, &Op::Insert(i, Some(v)))?;
            }
            Ok(())
        })
        .unwrap();
        for coll in ["shop.orders", "shop.plain"] {
            node.set_field_type(
                &collection(coll),
                &field_path("a.v"),
                field(field_type, unique),
            )
            .unwrap();
        }
        node.create_index(&collection("shop.orders"), &field_path("a.v"), unique)
            .unwrap();
        for f in &filters {
            let want = ids(&node.find(&collection("shop.plain"), f).unwrap());
            assert_eq!(
                ids(&node.find(&collection("shop.orders"), f).unwrap()),
                want,
                "{f} ({field_type}, unique: {unique})"
            );
        }
    }
}

#[test]
fn numbers_compare_exactly_through_an_int_index() {
    let node = indexed("n", FieldType::Int, false, false);
    let big = 9_007_199_254_740_993i64; // 2⁵³ + 1
    node.insert(&collection("shop.orders"), doc! { "_id": 1, "n": big })
        .unwrap();
    node.insert(&collection("shop.orders"), doc! { "_id": 2, "n": 30.5 })
        .unwrap();
    node.insert(&collection("shop.orders"), doc! { "_id": 3, "n": 30 })
        .unwrap();
    let find = |f| ids(&node.find(&collection("shop.orders"), &f).unwrap());
    assert!(
        find(doc! { "n": 9_007_199_254_740_992.0 }).is_empty(),
        "2⁵³ is not 2⁵³ + 1"
    );
    assert_eq!(
        find(doc! { "n": { "$gt": 30 } }),
        [Bson::Int32(1), Bson::Int32(2)]
    );
    assert_eq!(
        find(doc! { "n": 30.5 }),
        [Bson::Int32(2)],
        "30.5 shares key 30 with 30"
    );
}

#[test]
fn membership_follows_the_documents_current_type() {
    let node = indexed("age", FieldType::Int, false, false);
    node.insert(&collection("shop.orders"), doc! { "_id": 7, "age": "30" })
        .unwrap();
    let find30 = || {
        ids(&node
            .find(&collection("shop.orders"), &doc! { "age": 30 })
            .unwrap())
    };
    assert_eq!(find30(), []);
    node.replace(
        &collection("shop.orders"),
        &Bson::Int32(7),
        doc! { "age": 30 },
    )
    .unwrap();
    assert_eq!(find30(), [Bson::Int32(7)]);
    node.replace(
        &collection("shop.orders"),
        &Bson::Int32(7),
        doc! { "age": "x" },
    )
    .unwrap();
    assert_eq!(find30(), []);
}

#[test]
fn snapshots_see_the_index_as_of_their_timestamp() {
    let node = indexed("age", FieldType::Int, false, false);
    node.insert(&collection("shop.orders"), doc! { "_id": 7, "age": 30 })
        .unwrap();
    let mut old = node.begin_transaction();
    node.replace(
        &collection("shop.orders"),
        &Bson::Int32(7),
        doc! { "age": 31 },
    )
    .unwrap();
    assert_eq!(
        ids(&old
            .find(&collection("shop.orders"), &doc! { "age": 30 })
            .unwrap()
            .map(Result::unwrap)
            .collect::<Vec<_>>()),
        [Bson::Int32(7)]
    );
    assert!(
        old.find(&collection("shop.orders"), &doc! { "age": 31 })
            .unwrap()
            .next()
            .is_none()
    );
    assert_eq!(
        ids(&node
            .find(&collection("shop.orders"), &doc! { "age": 31 })
            .unwrap()),
        [Bson::Int32(7)]
    );
}

#[test]
fn own_writes_are_found_through_the_index() {
    let node = indexed("age", FieldType::Int, false, false);
    node.insert(&collection("shop.orders"), doc! { "_id": 1, "age": 5 })
        .unwrap();
    let mut txn = node.begin_transaction();
    txn.insert(&collection("shop.orders"), doc! { "_id": 2, "age": 5 })
        .unwrap();
    txn.delete(&collection("shop.orders"), &Bson::Int32(1))
        .unwrap();
    assert_eq!(
        ids(&txn
            .find(&collection("shop.orders"), &doc! { "age": 5 })
            .unwrap()
            .map(Result::unwrap)
            .collect::<Vec<_>>()),
        [Bson::Int32(2)]
    );
}

#[test]
fn unique_index_rejects_duplicates_but_not_missing_or_null() {
    let node = indexed("email", FieldType::String, true, true);
    node.insert(
        &collection("shop.orders"),
        doc! { "_id": 1, "email": "a@x" },
    )
    .unwrap();
    assert!(matches!(
        node.insert(
            &collection("shop.orders"),
            doc! { "_id": 2, "email": "a@x" }
        ),
        Err(Error::DuplicateValue(_))
    ));
    for id in 3..6 {
        node.insert(&collection("shop.orders"), doc! { "_id": id })
            .unwrap();
        node.insert(
            &collection("shop.orders"),
            doc! { "_id": id + 10, "email": null },
        )
        .unwrap();
    }
    // Moving a value to another Document in one Transaction is fine.
    node.run(|t| {
        t.replace(
            &collection("shop.orders"),
            &Bson::Int32(1),
            doc! { "email": "b@x" },
        )?;
        t.insert(
            &collection("shop.orders"),
            doc! { "_id": 2, "email": "a@x" },
        )
    })
    .unwrap();
    // Rewriting a Document with its own value is not a duplicate.
    node.replace(
        &collection("shop.orders"),
        &Bson::Int32(2),
        doc! { "email": "a@x", "n": 1 },
    )
    .unwrap();
}

#[test]
fn unique_int_index_treats_30_and_30_0_as_the_same_value() {
    let node = indexed("n", FieldType::Int, true, true);
    node.insert(&collection("shop.orders"), doc! { "_id": 1, "n": 30 })
        .unwrap();
    assert!(matches!(
        node.insert(&collection("shop.orders"), doc! { "_id": 2, "n": 30.0 }),
        Err(Error::DuplicateValue(_))
    ));
    assert!(matches!(
        node.insert(&collection("shop.orders"), doc! { "_id": 3, "n": 30.5 }),
        Err(Error::TypeMismatch(_))
    ));
}

#[test]
fn concurrent_duplicates_conflict() {
    let node = indexed("email", FieldType::String, true, true);
    let (mut t1, mut t2) = (node.begin_transaction(), node.begin_transaction());
    t1.insert(
        &collection("shop.orders"),
        doc! { "_id": 1, "email": "a@x" },
    )
    .unwrap();
    t2.insert(
        &collection("shop.orders"),
        doc! { "_id": 2, "email": "a@x" },
    )
    .unwrap();
    t1.commit().unwrap();
    assert!(matches!(t2.commit(), Err(Error::WriteConflict)));
}

#[test]
fn failed_write_leaves_nothing_behind() {
    let node = common::shop();
    node.set_field_type(
        &collection("shop.orders"),
        &field_path("a"),
        field(FieldType::Int, false),
    )
    .unwrap();
    node.set_field_type(
        &collection("shop.orders"),
        &field_path("b"),
        field(FieldType::Int, true),
    )
    .unwrap();
    node.create_index(&collection("shop.orders"), &field_path("a"), false)
        .unwrap();
    node.create_index(&collection("shop.orders"), &field_path("b"), true)
        .unwrap();
    node.insert(
        &collection("shop.orders"),
        doc! { "_id": 1, "a": 1, "b": 1 },
    )
    .unwrap();
    let mut txn = node.begin_transaction();
    let dup = txn.insert(
        &collection("shop.orders"),
        doc! { "_id": 2, "a": 2, "b": 1 },
    );
    assert!(matches!(dup, Err(Error::DuplicateValue(_))));
    txn.commit().unwrap();
    assert_eq!(
        node.find(&collection("shop.orders"), &doc! { "a": 2 })
            .unwrap(),
        []
    );
}

#[test]
fn strict_fields_reject_other_types() {
    let node = common::shop();
    node.set_field_type(
        &collection("shop.orders"),
        &field_path("n"),
        field(FieldType::Int, true),
    )
    .unwrap();
    assert!(matches!(
        node.insert(&collection("shop.orders"), doc! { "n": "thirty" }),
        Err(Error::TypeMismatch(_))
    ));
    node.insert(&collection("shop.orders"), doc! { "n": 30.0 })
        .unwrap();
    node.insert(&collection("shop.orders"), doc! { "n": null })
        .unwrap();
    node.insert(&collection("shop.orders"), doc! {}).unwrap();
    node.set_field_type(
        &collection("shop.orders"),
        &field_path("f"),
        field(FieldType::Double, true),
    )
    .unwrap();
    assert!(matches!(
        node.insert(&collection("shop.orders"), doc! { "f": f64::NAN }),
        Err(Error::TypeMismatch(_))
    ));
    assert!(matches!(
        node.insert(&collection("shop.orders"), doc! { "f": (1i64 << 53) + 1 }),
        Err(Error::TypeMismatch(_))
    ));
}

#[test]
fn making_a_field_strict_checks_existing_documents() {
    let node = common::shop();
    node.insert(&collection("shop.orders"), doc! { "_id": 1, "n": "thirty" })
        .unwrap();
    assert!(matches!(
        node.set_field_type(
            &collection("shop.orders"),
            &field_path("n"),
            field(FieldType::Int, true)
        ),
        Err(Error::TypeMismatch(_))
    ));
    assert!(
        node.collection_schema(&collection("shop.orders"))
            .unwrap()
            .is_empty(),
        "nothing changed"
    );
    node.set_field_type(
        &collection("shop.orders"),
        &field_path("n"),
        field(FieldType::Int, false),
    )
    .unwrap();
    node.delete(&collection("shop.orders"), &Bson::Int32(1))
        .unwrap();
    node.set_field_type(
        &collection("shop.orders"),
        &field_path("n"),
        field(FieldType::Int, true),
    )
    .unwrap();
}

#[test]
fn schema_rules_around_indexes() {
    let node = common::shop();
    assert!(
        matches!(
            node.create_index(&collection("shop.orders"), &field_path("n"), false),
            Err(Error::InvalidSchema(_))
        ),
        "type not declared"
    );
    node.set_field_type(
        &collection("shop.orders"),
        &field_path("n"),
        field(FieldType::Int, false),
    )
    .unwrap();
    assert!(
        matches!(
            node.create_index(&collection("shop.orders"), &field_path("n"), true),
            Err(Error::InvalidSchema(_))
        ),
        "unique needs strict"
    );
    node.create_index(&collection("shop.orders"), &field_path("n"), false)
        .unwrap();
    assert!(matches!(
        node.create_index(&collection("shop.orders"), &field_path("n"), false),
        Err(Error::IndexExists { .. })
    ));
    assert!(
        matches!(
            node.set_field_type(
                &collection("shop.orders"),
                &field_path("n"),
                field(FieldType::Double, false)
            ),
            Err(Error::InvalidSchema(_))
        ),
        "no type change while indexed"
    );
    assert!(matches!(
        node.remove_field_type(&collection("shop.orders"), &field_path("n")),
        Err(Error::InvalidSchema(_))
    ));
    node.set_field_type(
        &collection("shop.orders"),
        &field_path("n"),
        field(FieldType::Int, true),
    )
    .unwrap();
    node.drop_index(&collection("shop.orders"), &field_path("n"))
        .unwrap();
    node.create_index(&collection("shop.orders"), &field_path("n"), true)
        .unwrap();
    assert!(
        matches!(
            node.set_field_type(
                &collection("shop.orders"),
                &field_path("n"),
                field(FieldType::Int, false)
            ),
            Err(Error::InvalidSchema(_))
        ),
        "unique index keeps the field strict"
    );
    assert_eq!(
        node.list_indexes(&collection("shop.orders")).unwrap(),
        [IndexInfo {
            path: field_path("n"),
            unique: true,
            state: IndexState::Ready,
        }]
    );
    node.drop_index(&collection("shop.orders"), &field_path("n"))
        .unwrap();
    assert!(matches!(
        node.drop_index(&collection("shop.orders"), &field_path("n")),
        Err(Error::NoSuchIndex { .. })
    ));
    node.remove_field_type(&collection("shop.orders"), &field_path("n"))
        .unwrap();
    // `_id` is never declared, so it is never indexed either.
    for path in ["_id", "_id.x"] {
        assert!(
            matches!(
                node.set_field_type(
                    &collection("shop.orders"),
                    &field_path(path),
                    field(FieldType::Int, false)
                ),
                Err(Error::InvalidSchema(_))
            ),
            "{path}"
        );
    }
}

#[test]
fn index_inside_a_transaction_needs_an_empty_collection() {
    let node = common::shop();
    node.set_field_type(
        &collection("shop.orders"),
        &field_path("n"),
        field(FieldType::Int, false),
    )
    .unwrap();
    node.insert(&collection("shop.orders"), doc! { "n": 1 })
        .unwrap();
    let mut txn = node.begin_transaction();
    assert!(matches!(
        txn.create_index_on_empty(&collection("shop.orders"), &field_path("n"), false),
        Err(Error::CollectionNotEmpty { .. })
    ));
    drop(txn);

    // A Collection created, typed, indexed and filled in one Transaction.
    node.run(|t| {
        t.create_collection(&collection("shop.users"))?;
        t.set_field_type(
            &collection("shop.users"),
            &field_path("age"),
            field(FieldType::Int, false),
        )?;
        t.create_index_on_empty(&collection("shop.users"), &field_path("age"), false)?;
        t.insert(&collection("shop.users"), doc! { "_id": 1, "age": 40 })
    })
    .unwrap();
    assert_eq!(
        ids(&node
            .find(&collection("shop.users"), &doc! { "age": { "$gt": 30 } })
            .unwrap()),
        [Bson::Int32(1)]
    );
}

#[test]
fn concurrent_insert_aborts_an_index_created_on_an_empty_collection() {
    let node = common::shop();
    node.set_field_type(
        &collection("shop.orders"),
        &field_path("n"),
        field(FieldType::Int, false),
    )
    .unwrap();
    let mut txn = node.begin_transaction();
    txn.create_index_on_empty(&collection("shop.orders"), &field_path("n"), false)
        .unwrap();
    node.insert(&collection("shop.orders"), doc! { "n": 1 })
        .unwrap();
    assert!(matches!(txn.commit(), Err(Error::CollectionChanged)));
}

#[test]
fn concurrent_insert_aborts_making_a_field_strict() {
    let node = common::shop();
    let mut txn = node.begin_transaction();
    txn.set_field_type(
        &collection("shop.orders"),
        &field_path("n"),
        field(FieldType::Int, true),
    )
    .unwrap();
    node.insert(&collection("shop.orders"), doc! { "n": "thirty" })
        .unwrap();
    assert!(matches!(txn.commit(), Err(Error::CollectionChanged)));
}

#[test]
fn other_collections_and_build_chunks_do_not_abort_making_a_field_strict() {
    let node = unindexed();
    node.create_collection(&collection("shop.users")).unwrap();
    let mut build = node
        .start_index_build(&collection("shop.orders"), &field_path("n"), false)
        .unwrap();
    let mut txn = node.begin_transaction();
    txn.set_field_type(
        &collection("shop.orders"),
        &field_path("m"),
        field(FieldType::Int, true),
    )
    .unwrap();
    node.insert(&collection("shop.users"), doc! { "m": "thirty" })
        .unwrap();
    assert!(!build.step().unwrap());
    txn.commit().unwrap();
}

#[test]
fn writer_aborts_when_indexes_change_under_it() {
    let node = common::shop();
    node.set_field_type(
        &collection("shop.orders"),
        &field_path("n"),
        field(FieldType::Int, false),
    )
    .unwrap();
    let mut txn = node.begin_transaction();
    txn.insert(&collection("shop.orders"), doc! { "n": 1 })
        .unwrap();
    node.create_index(&collection("shop.orders"), &field_path("n"), false)
        .unwrap();
    assert!(matches!(txn.commit(), Err(Error::CollectionChanged)));

    // Dropping writes only the Index's own entry, which the writer read.
    let mut txn = node.begin_transaction();
    txn.insert(&collection("shop.orders"), doc! { "n": 1 })
        .unwrap();
    node.drop_index(&collection("shop.orders"), &field_path("n"))
        .unwrap();
    assert!(matches!(txn.commit(), Err(Error::CollectionChanged)));
}

#[test]
fn writer_aborts_when_a_building_index_becomes_ready() {
    let node = unindexed();
    let mut build = node
        .start_index_build(&collection("shop.orders"), &field_path("n"), false)
        .unwrap();
    let mut txn = node.begin_transaction();
    txn.insert(&collection("shop.orders"), doc! { "_id": 9999, "n": 9999 })
        .unwrap();
    while !build.step().unwrap() {}
    assert!(matches!(txn.commit(), Err(Error::CollectionChanged)));
}

#[test]
fn an_old_snapshot_still_sees_a_dropped_index() {
    let node = indexed("age", FieldType::Int, false, false);
    let mut old = node.begin_transaction();
    node.drop_index(&collection("shop.orders"), &field_path("age"))
        .unwrap();
    assert_eq!(
        old.list_indexes(&collection("shop.orders")).unwrap().len(),
        1
    );
    assert_eq!(node.list_indexes(&collection("shop.orders")).unwrap(), []);
}

/// `shop.orders` after a unique Index build on `n` failed with Duplicate
/// Value past its first chunk, so some of its entries were committed.
fn failed_unique_build() -> Node<MemoryEngine> {
    let node = common::shop();
    node.set_field_type(
        &collection("shop.orders"),
        &field_path("n"),
        field(FieldType::Int, true),
    )
    .unwrap();
    for i in 0..3000 {
        node.insert(&collection("shop.orders"), doc! { "_id": i, "n": i % 2500 })
            .unwrap();
    }
    assert!(matches!(
        node.create_index(&collection("shop.orders"), &field_path("n"), true),
        Err(Error::DuplicateValue(_))
    ));
    node
}

#[test]
fn building_a_unique_index_over_duplicates_fails_and_leaves_no_index() {
    let node = failed_unique_build();
    assert_eq!(node.list_indexes(&collection("shop.orders")).unwrap(), []);
    // The orphaned entries never surface in a later Index.
    node.create_index(&collection("shop.orders"), &field_path("n"), false)
        .unwrap();
    assert_eq!(
        node.find(&collection("shop.orders"), &doc! { "n": 7 })
            .unwrap()
            .len(),
        2
    );
}

/// A durable `shop.orders` of 2500 Documents, enough for three build
/// chunks, with a strict `int` field `n` equal to `_id`.
fn durable_unindexed(disk: &SimDisk) -> Node<MemoryEngine> {
    let node = durable_shop(disk);
    for i in 0..2500 {
        node.insert(&collection("shop.orders"), doc! { "_id": i, "n": i })
            .unwrap();
    }
    node.set_field_type(
        &collection("shop.orders"),
        &field_path("n"),
        field(FieldType::Int, true),
    )
    .unwrap();
    node
}

#[test]
fn built_index_survives_reopen() {
    let disk = SimDisk::new();
    durable_unindexed(&disk)
        .create_index(&collection("shop.orders"), &field_path("n"), false)
        .unwrap();
    let node = common::open(&disk).unwrap();
    let found = node
        .find(
            &collection("shop.orders"),
            &doc! { "n": { "$gte": 42, "$lt": 45 } },
        )
        .unwrap();
    assert_eq!(
        ids(&found),
        [Bson::Int32(42), Bson::Int32(43), Bson::Int32(44)]
    );
}

#[test]
fn index_build_cut_off_by_power_loss_is_rebuilt_after_reopen() {
    let disk = SimDisk::new();
    let node = durable_unindexed(&disk);
    // Each commit is an append and a sync: the first chunk becomes durable,
    // then the power fails while the second is appended.
    disk.crash_after(2, 0);
    assert!(
        node.create_index(&collection("shop.orders"), &field_path("n"), true)
            .is_err()
    );
    drop(node);
    let node = common::open(&disk).unwrap();
    assert_eq!(node.list_indexes(&collection("shop.orders")).unwrap(), []);
    // The replayed chunk holds an entry for `n: 0`. If the new build reused
    // its Index ID, that orphan would make the value look taken.
    node.delete(&collection("shop.orders"), &Bson::Int32(0))
        .unwrap();
    node.create_index(&collection("shop.orders"), &field_path("n"), true)
        .unwrap();
    node.insert(&collection("shop.orders"), doc! { "_id": -1, "n": 0 })
        .unwrap();
}

#[test]
fn write_set_cap_fails_the_write_that_crosses_it() {
    let limits = Limits::default().with_max_write_set_bytes(2000);
    let node = Node::with_limits(MemoryEngine::new(), limits).unwrap();
    node.create_namespace("d").unwrap();
    node.create_collection(&collection("d.c")).unwrap();
    let mut txn = node.begin_transaction();
    let mut written = 0;
    let err = loop {
        match txn.insert(
            &collection("d.c"),
            doc! { "_id": written, "pad": "x".repeat(100) },
        ) {
            Ok(_) => written += 1,
            Err(e) => break e,
        }
    };
    assert!(matches!(err, Error::TransactionTooLarge), "{err}");
    assert!(!err.is_retryable());
    txn.commit().unwrap();
    assert_eq!(
        node.find(&collection("d.c"), &doc! {}).unwrap().len(),
        usize::try_from(written).unwrap()
    );
}

#[test]
fn overwriting_a_key_counts_only_its_latest_value_against_the_cap() {
    let limits = Limits::default().with_max_write_set_bytes(2000);
    let node = Node::with_limits(MemoryEngine::new(), limits).unwrap();
    node.create_namespace("d").unwrap();
    node.create_collection(&collection("d.c")).unwrap();
    node.run(|t| {
        t.insert(
            &collection("d.c"),
            doc! { "_id": 1, "pad": "x".repeat(100) },
        )?;
        for _ in 0..100 {
            t.replace(
                &collection("d.c"),
                &Bson::Int32(1),
                doc! { "pad": "x".repeat(100) },
            )?;
        }
        Ok(())
    })
    .unwrap();
}

#[test]
fn largest_document_fits_the_default_write_set_cap() {
    let node = indexed("s", FieldType::String, false, false);
    let max = node.limits().max_document_bytes;
    // The worst case for the Write Set: the largest Document, with an
    // indexed string as long as a key allows, replaced by another one. The
    // replace deletes the old Index entry and adds the new one, and NUL
    // bytes take twice the room in a key.
    let indexed_chars = 30_000;
    // Headroom for the field names and the BSON framing.
    let padding = max - indexed_chars - 100;
    let largest_document_of = |c: &str| {
        doc! { "s": c.repeat(indexed_chars), "pad": "x".repeat(padding) }
    };
    node.insert(&collection("shop.orders"), doc! { "_id": 1 })
        .unwrap();
    for c in ["\0", "x"] {
        node.replace(
            &collection("shop.orders"),
            &Bson::Int32(1),
            largest_document_of(c),
        )
        .unwrap();
    }
    let found = node
        .find(
            &collection("shop.orders"),
            &doc! { "s": "x".repeat(indexed_chars) },
        )
        .unwrap();
    assert_eq!(ids(&found), [Bson::Int32(1)]);
}

#[test]
fn build_over_large_documents_reads_them_in_byte_bounded_chunks() {
    let node = common::shop();
    let pad = "x".repeat(1024 * 1024);
    // 40 MiB of Documents, so the build stops several chunks on bytes, not
    // on the Document count.
    for i in 0..40 {
        node.insert(
            &collection("shop.orders"),
            doc! { "_id": i, "n": i % 4, "pad": &pad },
        )
        .unwrap();
    }
    node.set_field_type(
        &collection("shop.orders"),
        &field_path("n"),
        field(FieldType::Int, false),
    )
    .unwrap();
    node.create_index(&collection("shop.orders"), &field_path("n"), false)
        .unwrap();
    assert_eq!(
        node.find(&collection("shop.orders"), &doc! { "n": 3 })
            .unwrap()
            .len(),
        10
    );
}

#[test]
fn refused_index_in_a_transaction_writes_nothing() {
    let node = common::shop();
    node.set_field_type(
        &collection("shop.orders"),
        &field_path("n"),
        field(FieldType::Int, false),
    )
    .unwrap();
    node.insert(&collection("shop.orders"), doc! { "n": 1 })
        .unwrap();
    let mut txn = node.begin_transaction();
    let snapshot = txn.snapshot_ts();
    assert!(matches!(
        txn.create_index_on_empty(&collection("shop.orders"), &field_path("n"), false),
        Err(Error::CollectionNotEmpty { .. })
    ));
    // Still read-only: committing returns the Snapshot, not a new timestamp.
    assert_eq!(txn.commit().unwrap(), snapshot);
}

#[test]
fn deleting_the_last_document_lets_a_transaction_create_an_index() {
    let node = common::shop();
    node.set_field_type(
        &collection("shop.orders"),
        &field_path("n"),
        field(FieldType::Int, false),
    )
    .unwrap();
    node.insert(&collection("shop.orders"), doc! { "_id": 1, "n": 1 })
        .unwrap();
    node.run(|t| {
        t.delete(&collection("shop.orders"), &Bson::Int32(1))?;
        t.create_index_on_empty(&collection("shop.orders"), &field_path("n"), false)
    })
    .unwrap();
}

#[test]
fn orphaned_index_entries_do_not_make_a_collection_look_non_empty() {
    let node = failed_unique_build();
    node.run(|t| {
        for i in 0..3000 {
            t.delete(&collection("shop.orders"), &Bson::Int32(i))?;
        }
        Ok(())
    })
    .unwrap();
    // The failed build's entries share the Collection's range, below its
    // Documents.
    assert_eq!(node.find(&collection("shop.orders"), &doc! {}).unwrap(), []);
    node.run(|t| t.create_index_on_empty(&collection("shop.orders"), &field_path("n"), true))
        .unwrap();
}

#[test]
fn a_dropped_index_leaves_nothing_in_a_new_one() {
    let node = indexed("n", FieldType::Int, true, true);
    node.insert(&collection("shop.orders"), doc! { "_id": 1, "n": 5 })
        .unwrap();
    node.drop_index(&collection("shop.orders"), &field_path("n"))
        .unwrap();
    // Unindexed now, so the dropped Index keeps its stale entry for 5.
    node.delete(&collection("shop.orders"), &Bson::Int32(1))
        .unwrap();
    node.create_index(&collection("shop.orders"), &field_path("n"), true)
        .unwrap();
    node.insert(&collection("shop.orders"), doc! { "_id": 2, "n": 5 })
        .unwrap();
}

#[test]
fn making_a_field_strict_reads_only_documents_not_index_entries() {
    let node = indexed("n", FieldType::Int, false, false);
    node.insert(&collection("shop.orders"), doc! { "n": 1, "m": 2 })
        .unwrap();
    node.set_field_type(
        &collection("shop.orders"),
        &field_path("m"),
        field(FieldType::Int, true),
    )
    .unwrap();
}

/// `shop.orders` of 2049 Documents, enough for three build chunks, with a
/// strict `int` field `n` equal to `_id`.
fn unindexed() -> Node<MemoryEngine> {
    let node = common::shop();
    node.run(|t| {
        for i in 0..2049 {
            t.insert(&collection("shop.orders"), doc! { "_id": i, "n": i })?;
        }
        Ok(())
    })
    .unwrap();
    node.set_field_type(
        &collection("shop.orders"),
        &field_path("n"),
        field(FieldType::Int, true),
    )
    .unwrap();
    node
}

fn states(node: &Node<MemoryEngine>) -> Vec<IndexState> {
    node.list_indexes(&collection("shop.orders"))
        .unwrap()
        .into_iter()
        .map(|ix| ix.state)
        .collect()
}

#[test]
fn a_build_chunk_reads_documents_replaced_after_the_previous_chunk() {
    let node = unindexed();
    let mut build = node
        .start_index_build(&collection("shop.orders"), &field_path("n"), true)
        .unwrap()
        .with_chunk_documents(10);
    assert!(!build.step().unwrap());
    // A Document of a later chunk, replaced between chunks: its chunk must
    // index the new value, not a Version read before the replace.
    node.replace(
        &collection("shop.orders"),
        &Bson::Int32(20),
        doc! { "n": 9999 },
    )
    .unwrap();
    while !build.step().unwrap() {}
    node.insert(&collection("shop.orders"), doc! { "_id": 5000, "n": 20 })
        .unwrap();
}

#[test]
fn a_build_chunk_stops_at_16_mib() {
    let node = common::shop();
    node.set_field_type(
        &collection("shop.orders"),
        &field_path("n"),
        field(FieldType::Int, false),
    )
    .unwrap();
    // Two of these fit in 16 MiB, three do not.
    for i in 0..3 {
        node.insert(
            &collection("shop.orders"),
            doc! { "_id": i, "n": i, "pad": "x".repeat(6 << 20) },
        )
        .unwrap();
    }
    let mut build = node
        .start_index_build(&collection("shop.orders"), &field_path("n"), false)
        .unwrap();
    assert!(
        !build.step().unwrap(),
        "the third Document is left for a second chunk"
    );
    assert!(build.step().unwrap());
}

#[test]
fn queries_ignore_an_index_until_its_build_finishes() {
    let node = unindexed();
    let mut build = node
        .start_index_build(&collection("shop.orders"), &field_path("n"), false)
        .unwrap();
    assert_eq!(states(&node), [IndexState::Building]);
    assert!(!build.step().unwrap(), "first of three chunks");
    // The first chunk covered `_id` 0..1024, so a query through the Index
    // would miss 2000.
    let late = doc! { "n": 2000 };
    assert_eq!(
        ids(&node.find(&collection("shop.orders"), &late).unwrap()),
        [Bson::Int32(2000)]
    );
    while !build.step().unwrap() {}
    assert_eq!(states(&node), [IndexState::Ready]);
    assert_eq!(
        ids(&node.find(&collection("shop.orders"), &late).unwrap()),
        [Bson::Int32(2000)]
    );
}

#[test]
fn dropping_the_index_or_its_collection_cancels_the_build() {
    let node = unindexed();
    let mut build = node
        .start_index_build(&collection("shop.orders"), &field_path("n"), false)
        .unwrap();
    build.step().unwrap();
    node.drop_index(&collection("shop.orders"), &field_path("n"))
        .unwrap();
    // A new Index on the same field is a different build.
    node.create_index(&collection("shop.orders"), &field_path("n"), false)
        .unwrap();
    assert!(matches!(build.step(), Err(Error::IndexBuildCancelled)));
    assert_eq!(states(&node), [IndexState::Ready]);

    let node = unindexed();
    let mut build = node
        .start_index_build(&collection("shop.orders"), &field_path("n"), false)
        .unwrap();
    node.drop_collection(&collection("shop.orders")).unwrap();
    assert!(matches!(build.step(), Err(Error::IndexBuildCancelled)));
}

#[test]
fn a_unique_build_accepts_a_document_a_writer_already_indexed() {
    let node = unindexed();
    let mut build = node
        .start_index_build(&collection("shop.orders"), &field_path("n"), true)
        .unwrap();
    build.step().unwrap();
    // Ahead of the build: the writer files `n: 5000` under `_id` 2000, and
    // the build reaches the same Document later.
    node.replace(
        &collection("shop.orders"),
        &Bson::Int32(2000),
        doc! { "n": 5000 },
    )
    .unwrap();
    while !build.step().unwrap() {}
    assert_eq!(
        ids(&node
            .find(&collection("shop.orders"), &doc! { "n": 5000 })
            .unwrap()),
        [Bson::Int32(2000)]
    );
}

#[test]
fn a_duplicate_ahead_of_a_unique_build_fails_it_and_removes_the_index() {
    let node = unindexed();
    let mut build = node
        .start_index_build(&collection("shop.orders"), &field_path("n"), true)
        .unwrap();
    build.step().unwrap();
    // Behind the build the Index already rejects a duplicate...
    assert!(matches!(
        node.insert(&collection("shop.orders"), doc! { "_id": 5000, "n": 10 }),
        Err(Error::DuplicateValue(_))
    ));
    // ...but ahead of it, `n: 2040` is not in the Index yet.
    node.insert(&collection("shop.orders"), doc! { "_id": 5000, "n": 2040 })
        .unwrap();
    let outcome = loop {
        match build.step() {
            Ok(false) => {}
            outcome => break outcome,
        }
    };
    assert!(matches!(outcome, Err(Error::DuplicateValue(_))));
    assert_eq!(states(&node), []);
}

#[test]
fn builds_on_two_fields_of_one_collection_both_finish() {
    let node = unindexed();
    node.set_field_type(
        &collection("shop.orders"),
        &field_path("m"),
        field(FieldType::Int, false),
    )
    .unwrap();
    let mut n = node
        .start_index_build(&collection("shop.orders"), &field_path("n"), false)
        .unwrap();
    let mut m = node
        .start_index_build(&collection("shop.orders"), &field_path("m"), false)
        .unwrap();
    let (mut n_done, mut m_done) = (false, false);
    while !(n_done && m_done) {
        n_done = n_done || n.step().unwrap();
        m_done = m_done || m.step().unwrap();
    }
    assert_eq!(states(&node), [IndexState::Ready, IndexState::Ready]);
}

#[test]
fn a_writer_that_began_before_a_build_aborts() {
    let node = unindexed();
    let mut txn = node.begin_transaction();
    txn.replace(
        &collection("shop.orders"),
        &Bson::Int32(10),
        doc! { "n": 5000 },
    )
    .unwrap();
    // The first chunk indexes `n: 10`; the writer knows nothing of the
    // Index, so committing would leave that entry pointing at a Document
    // that no longer has the value.
    let mut build = node
        .start_index_build(&collection("shop.orders"), &field_path("n"), false)
        .unwrap();
    build.step().unwrap();
    assert!(matches!(txn.commit(), Err(Error::CollectionChanged)));
}

#[test]
fn index_plan_with_overlapping_ranges_returns_each_document_once() {
    let node = Node::new(MemoryEngine::new()).unwrap();
    let orders = collection("shop.orders");
    node.create_namespace("shop").unwrap();
    node.create_collection(&orders).unwrap();
    node.set_field_type(&orders, &field_path("age"), field(FieldType::Int, false))
        .unwrap();
    for id in 0..10 {
        node.insert(&orders, doc! { "_id": id, "age": 10 - id })
            .unwrap();
    }
    node.create_index(&orders, &field_path("age"), false)
        .unwrap();
    let filter = doc! { "$or": [
        { "age": { "$gte": 2, "$lte": 6 } },
        { "age": { "$gte": 4 } },
    ] };
    let found = node.find(&orders, &filter).unwrap();
    assert_eq!(ids(&found), (0..9).map(Bson::Int32).collect::<Vec<_>>());
}

#[test]
fn an_or_of_an_index_and_an_id_returns_a_document_in_both_once() {
    let node = indexed("age", FieldType::Int, false, false);
    let orders = collection("shop.orders");
    node.insert(&orders, doc! { "_id": 1, "age": 30 }).unwrap();
    node.insert(&orders, doc! { "_id": 2, "age": 30 }).unwrap();
    node.insert(&orders, doc! { "_id": 3, "age": 40 }).unwrap();
    let filter = doc! { "$or": [{ "age": 30 }, { "_id": 1 }] };
    let found = node.find(&orders, &filter).unwrap();
    assert_eq!(ids(&found), [Bson::Int32(1), Bson::Int32(2)]);
}

#[test]
fn a_nested_or_with_overlapping_branches_returns_each_document_once() {
    let node = indexed("age", FieldType::Int, false, false);
    let orders = collection("shop.orders");
    for id in 0..6 {
        node.insert(&orders, doc! { "_id": id, "age": id * 10 })
            .unwrap();
    }
    // Documents 2 and 3 lie in all three ranges, nested ones included, so
    // each comes back three times unless earlier ranges are checked.
    let filter = doc! { "$or": [
        { "age": { "$lte": 30 } },
        { "$or": [{ "_id": { "$gte": 2 } }, { "age": { "$gte": 20 } }] },
    ] };
    let found = node.find(&orders, &filter).unwrap();
    assert_eq!(ids(&found), (0..6).map(Bson::Int32).collect::<Vec<_>>());
}

#[test]
fn an_indexed_value_too_long_for_a_key_is_refused_before_the_wal() {
    let disk = SimDisk::new();
    let node = durable_shop(&disk);
    let path = field_path("name");
    node.set_field_type(
        &collection("shop.orders"),
        &path,
        field(FieldType::String, false),
    )
    .unwrap();
    node.create_index(&collection("shop.orders"), &path, false)
        .unwrap();

    let err = node
        .insert(
            &collection("shop.orders"),
            doc! { "_id": 1, "name": "x".repeat(70_000) },
        )
        .unwrap_err();
    assert!(matches!(err, Error::KeyTooLarge), "{err}");
    assert!(err.to_string().contains("65535 bytes"), "{err}");
    assert!(!err.is_retryable() && !err.requires_reopen());
    node.insert(&collection("shop.orders"), doc! { "_id": 2, "name": "ok" })
        .unwrap();
    drop(node);

    let node = common::open(&disk).unwrap();
    let found = node.find(&collection("shop.orders"), &doc! {}).unwrap();
    assert_eq!(ids(&found), [Bson::Int32(2)]);
}
