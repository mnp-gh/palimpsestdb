//! Indexes: creating, building and dropping them, their entry keys, and
//! choosing an Index or a range of `_id`s for a filter (ADR 0010, ADR 0011).
//!
//! An Index has no type of its own: it covers values of its field's Field
//! Type, read from the Collection Schema (see [`crate::schema`]). Values of
//! other types are left out of it, except that an Index on an `int` field
//! files a double under its floor and one on a `double` field files an
//! integer as the nearest double, because filters compare integers and
//! doubles as numbers.
//!
//! An Index entry's logical key is `namespace_id ‖ collection_id ‖ 0x00 ‖
//! index_id ‖ component ‖ document_id`, inside its Collection's range but
//! below every Document, where the component encodes the Document's value
//! in the indexed field (see [`crate::keys`]). A unique Index leaves the
//! Document ID out, so two Transactions writing the same value write the
//! same key and the second to commit gets a Write Conflict; null and
//! missing keep it, because they never collide. The value of every entry
//! is the encoded Document ID, so a lookup can fetch the Document.
//!
//! Entries point to Document IDs, never to where a Version is stored, so a
//! write that leaves the indexed value unchanged writes nothing to the
//! Index. A lookup always fetches the Document at its Snapshot and rechecks
//! the whole filter, which also makes coerced keys safe: an Index on an
//! `int` field files `30.5` under `30`, and range scans include their
//! bounds.

use bson::{Bson, RawDocument};
use psdb_storage::{KeyRange, StorageEngine};

use crate::catalog::CollectionEntry;
use crate::collection_path::CollectionPath;
use crate::document::{self, lookup_raw};
use crate::error::{Error, Result};
use crate::field_path::FieldPath;
use crate::filter::{CompareOp, Filter};
use crate::keys;
use crate::mvcc;
use crate::node::{CommitState, Node};
use crate::schema::FieldType;
use crate::transaction::{Transaction, WriteSet};

/// An Index build commits the entries for at most this many Documents at a
/// time...
const BUILD_CHUNK_DOCUMENTS: usize = 1024;
/// ...and of at most this many bytes of Documents, so neither its memory
/// nor its WAL Record grows with Document size. A chunk always holds at
/// least one Document, so one larger than this, allowed by raising
/// [`Limits::max_document_bytes`](crate::Limits::max_document_bytes), is a
/// chunk of its own.
const BUILD_CHUNK_BYTES: usize = 16 * 1024 * 1024;

/// An Index as clients see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexInfo {
    /// The indexed field's path, such as `address.city`.
    pub path: FieldPath,
    /// Whether no two Documents may share a value in the field.
    pub unique: bool,
    /// Whether queries use it yet.
    pub state: IndexState,
}

/// Whether an Index is still being built (ADR 0013).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexState {
    /// Writes maintain it and enforce its uniqueness, but queries do not use it.
    Building,
    /// Queries use it.
    Ready,
}

/// An Index as the Catalog stores it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IndexDef {
    pub(crate) path: FieldPath,
    /// Unique within its Collection and never reused there (ADR 0006).
    pub(crate) id: u32,
    pub(crate) unique: bool,
    pub(crate) state: IndexState,
}

/// A Document's entry in an Index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IndexEntry {
    /// The entry's logical key.
    pub(crate) key: Vec<u8>,
    /// Whether no other Document may have this key: true in a unique Index,
    /// except for null and missing, which never collide.
    pub(crate) unique: bool,
}

impl IndexEntry {
    /// The entry in `index`, whose keys start with `prefix`, for the
    /// Document with encoded ID `doc_id` and key component `component`.
    pub(crate) fn new(prefix: Vec<u8>, index: &IndexDef, component: &[u8], doc_id: &[u8]) -> Self {
        let unique = index.unique && !keys::is_null(component);
        let mut key = prefix;
        key.extend_from_slice(component);
        if !unique {
            key.extend_from_slice(doc_id);
        }
        Self { key, unique }
    }
}

/// The Index key component for `value` (`None` when the field is missing),
/// or `None` if an Index on a field of Field Type `ty` leaves the value out.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "the casts saturate or round, which keeps the order"
)]
pub(crate) fn key_component(value: Option<&Bson>, ty: FieldType) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    match (value, ty) {
        (None | Some(Bson::Null), _) => keys::push_null(&mut out),
        (Some(Bson::Double(f)), _) if f.is_nan() => return None,
        (Some(Bson::Int32(n)), FieldType::Int) => keys::push_integer(&mut out, i64::from(*n)),
        (Some(Bson::Int64(n)), FieldType::Int) => keys::push_integer(&mut out, *n),
        // Saturates beyond the i64 range; floor keeps the order.
        (Some(Bson::Double(f)), FieldType::Int) => keys::push_integer(&mut out, f.floor() as i64),
        (Some(Bson::Int32(n)), FieldType::Double) => keys::push_double(&mut out, f64::from(*n)),
        // Rounds to the nearest double, which keeps the order.
        (Some(Bson::Int64(n)), FieldType::Double) => keys::push_double(&mut out, *n as f64),
        (Some(Bson::Double(f)), FieldType::Double) => keys::push_double(&mut out, *f),
        // Every pair of numbers was handled above; the other Field Types are
        // Document ID types, encoded as Document IDs are.
        (Some(v), _) if FieldType::of(v) == Some(ty) => {
            keys::encode_id(v, &mut out).expect("every Document ID type encodes");
        }
        _ => return None,
    }
    Some(out)
}

/// A range of keys `find` reads candidate Documents from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CandidateRange {
    /// Index entries, whose values are the encoded IDs of the Documents to
    /// fetch.
    Index(KeyRange),
    /// The Documents themselves, which are keyed by `_id` and so sorted by
    /// it: the Collection is its own `_id` Index.
    Documents(KeyRange),
}

impl CandidateRange {
    /// Whether this range holds the Document `doc`, stored at `key` in the
    /// Collection `entry`: its key, or its entry in one of the Indexes.
    pub(crate) fn holds(
        &self,
        entry: &CollectionEntry,
        key: &[u8],
        doc: &RawDocument,
    ) -> Result<bool> {
        match self {
            Self::Documents(range) => Ok(range.contains(key)),
            Self::Index(range) => {
                let doc_id = &key[entry.prefix().len()..];
                for index in &entry.indexes {
                    let index_entry = entry.index_entry(index, doc, doc_id)?;
                    if index_entry.is_some_and(|e| range.contains(&e.key)) {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
        }
    }
}

/// The ranges of the Collection with Catalog entry `collection` to read
/// for `filter`, or `None` to scan the whole Collection. Every Document the
/// filter can match is in at least one range; ranges may overlap.
///
/// A comparison can use a range when it must hold for the filter to match
/// (it is at the top level or inside `$and`), its field is `_id` or
/// indexed, and its value is one the field's type compares with. An
/// equality wins, `_id` first; failing that, an `$or` whose every branch
/// can use a range reads the union of the branches' ranges; failing that,
/// the first range comparison is used. Ties go to the first in the filter,
/// and other range comparisons on the chosen field narrow the range. `$ne`
/// never uses a range, and neither does an `$or` with a branch that
/// cannot: that branch's Documents would be missed.
pub(crate) fn plan(filter: &Filter, collection: &CollectionEntry) -> Option<Vec<CandidateRange>> {
    let mut comparisons = Vec::new();
    let mut ors = Vec::new();
    collect_conjuncts(filter, &mut comparisons, &mut ors);
    let candidates: Vec<(&FieldPath, bool, CandidateRange)> = comparisons
        .into_iter()
        .filter_map(|(path, op, value)| {
            let range = comparison_range(collection, path, op, value)?;
            Some((path, op == CompareOp::Eq, range))
        })
        .collect();
    let equality = candidates
        .iter()
        .find(|(path, eq, _)| *eq && path.as_str() == "_id")
        .or_else(|| candidates.iter().find(|(_, eq, _)| *eq));
    if equality.is_none()
        && let Some(union) = ors.iter().find_map(|branches| {
            branches.iter().try_fold(Vec::new(), |mut ranges, branch| {
                ranges.extend(plan(branch, collection)?);
                Some(ranges)
            })
        })
    {
        return Some(union);
    }
    let (chosen, _, mut candidate) = equality.or_else(|| candidates.first())?.clone();
    let (CandidateRange::Index(range) | CandidateRange::Documents(range)) = &mut candidate;
    for (path, _, other) in &candidates {
        if *path == chosen {
            let (CandidateRange::Index(other) | CandidateRange::Documents(other)) = other;
            *range = range.intersect(other);
        }
    }
    Some(vec![candidate])
}

/// Every comparison and every `$or` that must hold for `filter` to match:
/// comparisons as (Field path, operator, value), `$or`s as their branches.
fn collect_conjuncts<'f>(
    filter: &'f Filter,
    comparisons: &mut Vec<(&'f FieldPath, CompareOp, &'f Bson)>,
    ors: &mut Vec<&'f [Filter]>,
) {
    match filter {
        Filter::And(fs) => fs
            .iter()
            .for_each(|f| collect_conjuncts(f, comparisons, ors)),
        Filter::Compare { path, op, value } => comparisons.push((path, *op, value)),
        Filter::Or(branches) => ors.push(branches),
    }
}

/// The range a comparison reads: Documents for `_id`, else the field's
/// Ready Index; `None` if neither applies.
fn comparison_range(
    collection: &CollectionEntry,
    path: &FieldPath,
    op: CompareOp,
    value: &Bson,
) -> Option<CandidateRange> {
    if path.as_str() == "_id" {
        let range = bounds(&collection.prefix(), id_type(value)?, op, value)?;
        return Some(CandidateRange::Documents(range));
    }
    let index = collection
        .index_on(path)
        .filter(|ix| ix.state == IndexState::Ready)?;
    let ty = collection.schema.get(&index.path)?.field_type;
    let range = bounds(&collection.index_prefix(index), ty, op, value)?;
    Some(CandidateRange::Index(range))
}

/// The Field Type whose Index keys sort `_id` values the way filters
/// compare them with `value`. Document IDs are encoded as Index keys are,
/// integers as in an Index on an `int` field; `_id` is never a double, so a
/// double filter value works as it does against such an Index.
fn id_type(value: &Bson) -> Option<FieldType> {
    match FieldType::of(value)? {
        FieldType::Double => Some(FieldType::Int),
        ty => Some(ty),
    }
}

/// The keys under `base` (an Index's prefix, or a Collection's for `_id`)
/// that can hold a value satisfying `op value`. Bounds are inclusive even
/// for `$gt` and `$lt`, because coercion files different values under one
/// key; the recheck drops the extras.
fn bounds(base: &[u8], ty: FieldType, op: CompareOp, value: &Bson) -> Option<KeyRange> {
    let comp = match value {
        // `{f: null}` matches null and missing, which share one component.
        Bson::Null if op == CompareOp::Eq => key_component(None, ty)?,
        v if ty.compares_with(v) => key_component(Some(v), ty)?,
        _ => return None,
    };
    let at = |bytes: &[u8]| [base, bytes].concat();
    // A prefix even for an exact match: a non-unique entry's key goes on
    // past the component with the Document ID.
    let exact = KeyRange::prefix(&at(&comp));
    let whole_type = KeyRange::prefix(&at(&[keys::type_tag(&comp)]));
    let end = |r: KeyRange| r.end.expect("keys under a prefix have an upper bound");
    match op {
        CompareOp::Eq => Some(exact),
        CompareOp::Ne => None,
        _ if ty == FieldType::Binary || value == &Bson::Null => None,
        CompareOp::Gt | CompareOp::Gte => Some(KeyRange::new(exact.start, end(whole_type))),
        CompareOp::Lt | CompareOp::Lte => Some(KeyRange::new(whole_type.start, end(exact))),
    }
}

impl CollectionEntry {
    /// The Index on the field at `path`.
    pub(crate) fn index_on(&self, path: &FieldPath) -> Option<&IndexDef> {
        self.indexes.iter().find(|ix| ix.path == *path)
    }

    /// The prefix of every entry in `index`.
    pub(crate) fn index_prefix(&self, index: &IndexDef) -> Vec<u8> {
        keys::index_prefix(self.namespace_id, self.id, index.id)
    }

    /// The entry the stored Document `doc`, with encoded ID `doc_id`, has in
    /// `index`, or `None` if the Index leaves its value out.
    pub(crate) fn index_entry(
        &self,
        index: &IndexDef,
        doc: &RawDocument,
        doc_id: &[u8],
    ) -> Result<Option<IndexEntry>> {
        let ty = self.schema[&index.path].field_type;
        let value = lookup_raw(doc, &index.path)?;
        Ok(key_component(value.as_ref(), ty)
            .map(|component| IndexEntry::new(self.index_prefix(index), index, &component, doc_id)))
    }
}

impl<E: StorageEngine> Transaction<'_, E> {
    /// Create an Index on a field of an empty Collection, as part of this
    /// Transaction (ADR 0010). There is nothing to build, so it commits or
    /// aborts with the rest of the Transaction. A Document committed
    /// concurrently makes the commit abort with Collection Changed.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidSchema`] if the field's type is not declared in the
    ///   Collection Schema, or the Index is unique and the field not strict.
    /// - [`Error::IndexExists`] if the field already has an Index.
    /// - [`Error::CollectionNotEmpty`] if the Collection holds Documents: use
    ///   [`Node::create_index`](crate::Node::create_index), which builds the
    ///   Index on its own.
    pub fn create_index_on_empty(
        &mut self,
        collection: &CollectionPath,
        path: &FieldPath,
        unique: bool,
    ) -> Result<()> {
        let (entry, index) = self.prepare_index(collection, path, unique)?;
        if self.any_live_in(&entry.documents())? {
            return Err(Error::CollectionNotEmpty(collection.clone()));
        }
        self.depend_on_whole_collection(entry.prefix());
        self.write_collection_entry(&entry)?;
        self.write_index_entry(&entry, &index)
    }

    /// Check that an Index may be created and give it the Collection's next
    /// Index ID. The caller writes the returned entry, whose counter has
    /// moved past the ID, and the Index's own entry.
    pub(crate) fn prepare_index(
        &mut self,
        collection: &CollectionPath,
        path: &FieldPath,
        unique: bool,
    ) -> Result<(CollectionEntry, IndexDef)> {
        let mut entry = self.collection_entry(collection)?;
        let Some(field) = entry.schema.get(path) else {
            return Err(Error::InvalidSchema(format!(
                "declare the type of {path} in the collection schema before indexing it"
            )));
        };
        if entry.index_on(path).is_some() {
            return Err(Error::IndexExists {
                collection: collection.clone(),
                path: path.clone(),
            });
        }
        if unique && !field.strict {
            return Err(Error::InvalidSchema(format!(
                "a unique index needs a strict field; declare {path} strict first"
            )));
        }
        // A failed build's entries sit below the counter, which moved when
        // it began (ADR 0013), so the next ID holds no entries.
        let index = IndexDef {
            path: path.clone(),
            id: entry.next_index_id,
            unique,
            state: IndexState::Ready,
        };
        entry.next_index_id = index.id + 1;
        Ok((entry, index))
    }

    /// Drop the Index on a field: a Tombstone on its Catalog entry
    /// (ADR 0014). Its entries become unreachable and stay behind until
    /// Garbage Collection reclaims them.
    ///
    /// # Errors
    ///
    /// [`Error::NoSuchIndex`] if the field has no Index.
    pub fn drop_index(&mut self, collection: &CollectionPath, path: &FieldPath) -> Result<()> {
        let entry = self.collection_entry(collection)?;
        let Some(index) = entry.index_on(path) else {
            return Err(Error::NoSuchIndex {
                collection: collection.clone(),
                path: path.clone(),
            });
        };
        self.drop_index_entry(&entry, index)
    }

    /// The Collection's Indexes, in the order they were created.
    ///
    /// # Errors
    ///
    /// Only [the errors every operation can return](crate::Error#errors-every-operation-can-return).
    pub fn list_indexes(&mut self, collection: &CollectionPath) -> Result<Vec<IndexInfo>> {
        Ok(self
            .collection_entry(collection)?
            .indexes
            .into_iter()
            .map(|ix| IndexInfo {
                path: ix.path,
                unique: ix.unique,
                state: ix.state,
            })
            .collect())
    }
}

impl<E: StorageEngine> Node<E> {
    /// Create an Index on a field and build it from the Documents already in
    /// the Collection (ADR 0013). The field's type must be declared in the
    /// Collection Schema; a unique Index needs a Strict Field.
    ///
    /// A first commit adds the Index as Building: from then on writes
    /// maintain it, but queries do not use it. The calling thread then
    /// builds it one chunk at a time, each an ordinary fsynced commit under
    /// the commit lock, so other commits wait for one chunk, not the whole
    /// build. A final commit makes it Ready.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidSchema`] or [`Error::IndexExists`], as for
    ///   [`Transaction::create_index_on_empty`].
    /// - [`Error::DuplicateValue`] if the Index is unique and two Documents
    ///   share a value.
    /// - [`Error::IndexBuildCancelled`] if the Index or its Collection is
    ///   dropped meanwhile.
    /// - Those of [`Transaction::commit`], for each commit of the build.
    ///
    /// After any failure but a cancel, one commit removes the Index and the
    /// original error is returned; if that commit fails too, the Index stays
    /// Building until it is dropped or the Node reopens. Committed chunks
    /// stay behind under an Index ID that is never reused in the Collection,
    /// until Garbage Collection reclaims them.
    ///
    /// ```
    /// use bson::doc;
    /// use psdb_core::{Node, FieldSchema, FieldType};
    /// use psdb_storage_memory::MemoryEngine;
    ///
    /// let node = Node::new(MemoryEngine::new())?;
    /// node.create_namespace("shop")?;
    /// let orders = "shop.orders".parse()?;
    /// node.create_collection(&orders)?;
    /// node.insert(&orders, doc! { "total": 30 })?;
    /// let total = FieldSchema { field_type: FieldType::Int, strict: false };
    /// let total_path = "total".parse()?;
    /// node.set_field_type(&orders, &total_path, total)?;
    /// node.create_index(&orders, &total_path, false)?;
    /// assert_eq!(node.find(&orders, &doc! { "total": { "$gt": 10 } })?.len(), 1);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn create_index(
        &self,
        collection: &CollectionPath,
        path: &FieldPath,
        unique: bool,
    ) -> Result<()> {
        let mut build = self.start_build(collection, path, unique)?;
        while !build.step()? {
            // std's Mutex is unfair: without this the build often takes the
            // commit lock straight back and starves waiting writers.
            // shortcut: a hint, not a guarantee, and writers do starve under
            // CPU contention; fix before v0.5
            // (.scratch/v0.4-concurrency/issues/10-index-build-starves-writers.md).
            std::thread::yield_now();
        }
        Ok(())
    }

    /// Commit the Index as Building and return its build, for the caller to
    /// [`step`](IndexBuild::step), as [`create_index`](Self::create_index)
    /// does.
    ///
    /// # Errors
    ///
    /// The checks of [`create_index`](Self::create_index), and those of
    /// [`Transaction::commit`].
    #[cfg(any(test, feature = "testing"))]
    pub fn start_index_build(
        &self,
        collection: &CollectionPath,
        path: &FieldPath,
        unique: bool,
    ) -> Result<IndexBuild<'_, E>> {
        self.start_build(collection, path, unique)
    }

    fn start_build(
        &self,
        collection: &CollectionPath,
        path: &FieldPath,
        unique: bool,
    ) -> Result<IndexBuild<'_, E>> {
        let (entry, index_id) = self.run(|t| {
            let (entry, mut index) = t.prepare_index(collection, path, unique)?;
            index.state = IndexState::Building;
            t.write_collection_entry(&entry)?;
            t.write_index_entry(&entry, &index)?;
            Ok((entry, index.id))
        })?;
        Ok(IndexBuild {
            node: self,
            collection: collection.clone(),
            namespace_id: entry.namespace_id,
            collection_id: entry.id,
            index_id,
            remaining: entry.documents(),
            chunk_documents: BUILD_CHUNK_DOCUMENTS,
        })
    }

    /// The last step of Recovery: no Index build survives a restart, so
    /// drop every Index still Building, in one commit (ADR 0013).
    pub(crate) fn drop_building_indexes(&self) -> Result<()> {
        self.run(|t| {
            // Collected first: a listing borrows `t`, which the loop writes through.
            let namespaces: Vec<String> = t.list_namespaces()?.collect::<Result<_>>()?;
            for namespace in namespaces {
                let collections: Vec<String> =
                    t.list_collections(&namespace)?.collect::<Result<_>>()?;
                for name in collections {
                    let entry = t.collection_entry(&CollectionPath::new(&namespace, &name)?)?;
                    for index in entry
                        .indexes
                        .iter()
                        .filter(|ix| ix.state == IndexState::Building)
                    {
                        t.drop_index_entry(&entry, index)?;
                    }
                }
            }
            Ok(())
        })
    }
}

/// An Index being built, one chunk per [`step`](Self::step) (ADR 0013).
#[cfg_attr(
    not(any(test, feature = "testing")),
    expect(unreachable_pub, reason = "exported only for tests (lib.rs)")
)]
pub struct IndexBuild<'node, E: StorageEngine> {
    node: &'node Node<E>,
    collection: CollectionPath,
    /// The IDs the build started with: a dropped and recreated Namespace,
    /// Collection or Index gets new ones, so the build stops.
    namespace_id: u32,
    collection_id: u32,
    index_id: u32,
    /// The Documents not yet indexed.
    remaining: KeyRange,
    /// The most Documents one chunk indexes.
    chunk_documents: usize,
}

#[cfg_attr(
    not(any(test, feature = "testing")),
    expect(unreachable_pub, reason = "exported only for tests (lib.rs)")
)]
impl<E: StorageEngine> IndexBuild<'_, E> {
    /// Index at most `n` Documents per chunk, so tests can interleave
    /// commits between chunks of a small Collection.
    #[cfg(any(test, feature = "testing"))]
    #[must_use]
    pub fn with_chunk_documents(mut self, n: usize) -> Self {
        self.chunk_documents = n;
        self
    }

    /// Index the next chunk of Documents, read at the newest Commit
    /// Timestamp, and commit their entries; after the last chunk, make the
    /// Index Ready and return true. Holds the commit lock throughout, so no
    /// Document changes between reading it and committing its entries.
    ///
    /// # Errors
    ///
    /// Those of [`Node::create_index`]'s build, removing the Index on any
    /// failure but [`Error::IndexBuildCancelled`].
    ///
    /// # Panics
    ///
    /// If one of the Node's locks is poisoned; see [`Node`](crate::Node#panics).
    pub fn step(&mut self) -> Result<bool> {
        let mut commit_state = self.node.commit_lock.lock().expect("lock poisoned");
        let outcome = match self.index_next_chunk(&mut commit_state) {
            Ok(true) => Ok(false),
            Ok(false) => self.mark_ready(&mut commit_state).map(|()| true),
            Err(e) => Err(e),
        };
        if let Err(e) = &outcome
            && !matches!(e, Error::IndexBuildCancelled)
        {
            // If this fails too, `drop_index` or Recovery removes the Index.
            let _ = self.remove_under_lock(&mut commit_state);
        }
        outcome
    }

    /// True if Documents remain after this chunk.
    fn index_next_chunk(&mut self, commit_state: &mut CommitState) -> Result<bool> {
        let node = self.node;
        let (_, entry, index) = self.live_entry()?;
        let latest = node.latest_visible_commit_ts();
        let prefix_len = entry.prefix().len();
        let mut docs = Vec::new();
        let mut docs_bytes = 0;
        let mut next_chunk_start = None;
        // A fresh iterator per chunk: one kept open across chunks could
        // yield a Version a writer replaced between them (ADR 0018).
        for item in mvcc::scan_range_at(&node.engine, &self.remaining, latest) {
            let (key, value) = item?;
            let full = docs.len() == self.chunk_documents
                || (!docs.is_empty() && docs_bytes + value.len() > BUILD_CHUNK_BYTES);
            if full {
                next_chunk_start = Some(key);
                break;
            }
            docs_bytes += value.len();
            docs.push((key, value));
        }
        let mut chunk = WriteSet::new();
        for (key, bytes) in &docs {
            let doc_id = &key[prefix_len..];
            let Some(index_entry) = entry.index_entry(&index, document::raw(bytes)?, doc_id)?
            else {
                continue;
            };
            if index_entry.unique {
                // A writer may already have indexed this very Document.
                let owner = match chunk.get(&index_entry.key) {
                    Some(owner) => owner.clone(),
                    None => mvcc::read_at(&node.engine, &index_entry.key, latest)?,
                };
                if owner.is_some_and(|owner| owner != doc_id) {
                    return Err(Error::DuplicateValue(format!(
                        "two documents share a value of {}, so it cannot have a unique index",
                        index.path
                    )));
                }
            }
            chunk.insert(index_entry.key, Some(doc_id.to_vec()));
        }
        if !chunk.is_empty() {
            // Read and committed under the commit lock, so the conflict
            // checks pass; they run so every commit takes one path.
            let txn = Transaction::with_write_set(node, chunk);
            debug_assert_eq!(txn.snapshot_ts(), latest, "commit lock froze the timestamp");
            txn.commit_under_lock(commit_state)?;
        }
        if let Some(start) = next_chunk_start {
            // The newest Version of a key sorts first, at timestamp u64::MAX.
            self.remaining.start = keys::physical_key(&start, u64::MAX);
            return Ok(true);
        }
        Ok(false)
    }

    /// Mark the Index Ready, writing only its own Catalog entry (ADR 0014).
    fn mark_ready(&self, commit_state: &mut CommitState) -> Result<()> {
        let (mut txn, entry, mut index) = self.live_entry()?;
        index.state = IndexState::Ready;
        txn.write_index_entry(&entry, &index)?;
        txn.commit_under_lock(commit_state).map(drop)
    }

    /// Write a Tombstone on the Index's Catalog entry.
    fn remove_under_lock(&self, commit_state: &mut CommitState) -> Result<()> {
        let (mut txn, entry, index) = self.live_entry()?;
        txn.drop_index_entry(&entry, &index)?;
        txn.commit_under_lock(commit_state).map(drop)
    }

    /// The Collection's newest entry, with its Indexes, read in a
    /// Transaction at the newest Commit Timestamp, if the Index's own entry
    /// is still Building. Called under the commit lock, so the entries stay
    /// the newest until the caller commits.
    fn live_entry(&self) -> Result<(Transaction<'_, E>, CollectionEntry, IndexDef)> {
        let mut txn = Transaction::new(self.node);
        let entry = match txn.collection_entry(&self.collection) {
            Err(Error::NoSuchNamespace(_) | Error::NoSuchCollection(_)) => {
                return Err(Error::IndexBuildCancelled);
            }
            entry => entry?,
        };
        let index = entry
            .indexes
            .iter()
            .find(|ix| ix.id == self.index_id && ix.state == IndexState::Building)
            .cloned();
        match index {
            Some(index)
                if entry.namespace_id == self.namespace_id && entry.id == self.collection_id =>
            {
                Ok((txn, entry, index))
            }
            _ => Err(Error::IndexBuildCancelled),
        }
    }
}

#[cfg(test)]
mod tests {
    use bson::doc;

    use super::*;
    use crate::schema::{FieldSchema, Schema};

    fn schema(fields: &[(&str, FieldType)]) -> Schema {
        fields
            .iter()
            .map(|&(path, field_type)| {
                let field = FieldSchema {
                    field_type,
                    strict: false,
                };
                (path.parse().unwrap(), field)
            })
            .collect()
    }

    fn index(path: &str, id: u32) -> IndexDef {
        IndexDef {
            path: path.parse().unwrap(),
            id,
            unique: false,
            state: IndexState::Ready,
        }
    }

    fn planned(
        filter: &bson::Document,
        schema: &Schema,
        indexes: &[IndexDef],
    ) -> Option<Vec<CandidateRange>> {
        let collection = CollectionEntry {
            namespace_id: 1,
            name: "c".into(),
            id: 3,
            schema: schema.clone(),
            indexes: indexes.to_vec(),
            next_index_id: 0,
        };
        plan(&Filter::parse(filter).unwrap(), &collection)
    }

    fn range(candidate: &CandidateRange) -> &KeyRange {
        let (CandidateRange::Index(r) | CandidateRange::Documents(r)) = candidate;
        r
    }

    fn comp(v: &Bson, ty: FieldType) -> Vec<u8> {
        key_component(Some(v), ty).unwrap()
    }

    #[test]
    fn number_indexes_coerce_the_other_kind() {
        use FieldType::*;
        assert_eq!(comp(&Bson::Double(30.5), Int), comp(&Bson::Int32(30), Int));
        assert_eq!(
            comp(&Bson::Double(-0.5), Int),
            comp(&Bson::Int32(-1), Int),
            "floor, not truncate"
        );
        assert_eq!(
            comp(&Bson::Int64(3), Double),
            comp(&Bson::Double(3.0), Double)
        );
        assert_eq!(
            comp(&Bson::Double(1e300), Int),
            comp(&Bson::Int64(i64::MAX), Int),
            "saturates"
        );
        assert_eq!(key_component(Some(&Bson::Double(f64::NAN)), Double), None);
        assert_eq!(
            key_component(Some(&Bson::String("30".into())), Int),
            None,
            "strings are not numbers"
        );
        assert_eq!(key_component(Some(&Bson::Array(vec![])), Int), None);
        assert_eq!(
            key_component(None, Int),
            key_component(Some(&Bson::Null), String)
        );
        // Equal keys alone would pass for a constant: keys must still order.
        assert!(comp(&Bson::Double(30.5), Int) < comp(&Bson::Int32(31), Int));
        assert!(comp(&Bson::Int64(3), Double) < comp(&Bson::Double(3.5), Double));
    }

    #[test]
    fn plan_prefers_equality_and_narrows_ranges() {
        let s = schema(&[("age", FieldType::Int), ("status", FieldType::String)]);
        let ix = [index("age", 7), index("status", 9)];
        let status_range = planned(&doc! { "status": "open" }, &s, &ix).unwrap();
        assert_eq!(
            planned(&doc! { "age": { "$gte": 18 }, "status": "open" }, &s, &ix),
            Some(status_range),
            "equality wins"
        );
        let adults = planned(&doc! { "age": { "$gte": 18 } }, &s, &ix).unwrap();
        let working = planned(&doc! { "age": { "$gte": 18, "$lt": 65 } }, &s, &ix).unwrap();
        let (adults, working) = (range(&adults[0]), range(&working[0]));
        assert_eq!(working.start, adults.start);
        assert!(
            working.end < adults.end,
            "the second bound narrows the range"
        );
    }

    #[test]
    fn plan_falls_back_to_a_scan() {
        let s = schema(&[("age", FieldType::Int)]);
        let ix = [index("age", 7)];
        for filter in [
            doc! { "age": { "$ne": 3 } },
            doc! { "$or": [ { "age": 3 }, { "name": "x" } ] },
            doc! { "age": "thirty" },
            doc! { "age": { "$gt": null } },
            doc! { "age": f64::NAN },
            doc! { "name": "x" },
        ] {
            assert_eq!(planned(&filter, &s, &ix), None, "{filter}");
        }
        assert!(
            planned(&doc! { "age": null }, &s, &ix).is_some(),
            "null and missing are indexed"
        );
        assert!(planned(&doc! { "$and": [ { "age": 3 } ] }, &s, &ix).is_some());
    }

    #[test]
    fn or_reads_the_union_when_every_branch_is_indexed() {
        let s = schema(&[("age", FieldType::Int), ("status", FieldType::String)]);
        let ix = [index("age", 7), index("status", 9)];
        let either = doc! { "$or": [ { "status": "open" }, { "age": { "$gt": 65 } } ] };
        assert_eq!(planned(&either, &s, &ix).map(|r| r.len()), Some(2));
        let nested =
            doc! { "$or": [ { "status": "a" }, { "$or": [ { "status": "b" }, { "age": 1 } ] } ] };
        assert_eq!(planned(&nested, &s, &ix).map(|r| r.len()), Some(3));
        assert_eq!(
            planned(
                &doc! { "age": { "$gt": 1 }, "$or": [ { "status": "a" }, { "status": "b" } ] },
                &s,
                &ix
            )
            .map(|r| r.len()),
            Some(2),
            "an indexed $or beats a range"
        );
        assert_eq!(
            planned(
                &doc! { "age": 1, "$or": [ { "status": "a" }, { "status": "b" } ] },
                &s,
                &ix
            )
            .map(|r| r.len()),
            Some(1),
            "an equality beats an $or"
        );
        let open = planned(&doc! { "status": "open" }, &s, &ix);
        assert_eq!(
            planned(
                &doc! { "status": "open", "$or": [ { "status": "a" }, { "name": "x" } ] },
                &s,
                &ix
            ),
            open,
            "an $or with an unindexed branch is skipped, not fatal"
        );
    }

    #[test]
    fn id_comparisons_read_documents_directly() {
        let s = schema(&[("age", FieldType::Int)]);
        let ix = [index("age", 7)];
        let docs = |filter| match planned(&filter, &s, &ix).as_deref() {
            Some([CandidateRange::Documents(r)]) => Some(r.clone()),
            _ => None,
        };
        let one = docs(doc! { "_id": 5 }).unwrap();
        assert!(one.contains(&keys::document_key(1, 3, &Bson::Int32(5)).unwrap()));
        assert!(!one.contains(&keys::document_key(1, 3, &Bson::Int32(6)).unwrap()));
        assert_eq!(
            docs(doc! { "age": 1, "_id": 5 }),
            Some(one),
            "an _id equality beats an Index equality"
        );
        let below = docs(doc! { "_id": { "$lt": -2 } }).unwrap();
        assert!(below.contains(&keys::document_key(1, 3, &Bson::Int64(-7)).unwrap()));
        assert!(!below.contains(&keys::document_key(1, 3, &Bson::Int64(3)).unwrap()));
        assert!(
            docs(doc! { "_id": { "$gt": 2.5 } })
                .unwrap()
                .contains(&keys::document_key(1, 3, &Bson::Int32(3)).unwrap()),
            "a double bound works on integer IDs"
        );
        assert_eq!(
            planned(&doc! { "$or": [ { "_id": 1 }, { "age": 2 } ] }, &s, &ix).map(|r| r.len()),
            Some(2)
        );
        assert_eq!(planned(&doc! { "_id": null }, &s, &ix), None);
    }

    #[test]
    fn binary_indexes_answer_equality_only() {
        let s = schema(&[("b", FieldType::Binary)]);
        let ix = [index("b", 7)];
        let bin = Bson::Binary(bson::Binary {
            subtype: bson::spec::BinarySubtype::Generic,
            bytes: vec![1],
        });
        assert!(planned(&doc! { "b": bin.clone() }, &s, &ix).is_some());
        assert_eq!(planned(&doc! { "b": { "$gt": bin } }, &s, &ix), None);
    }
}
