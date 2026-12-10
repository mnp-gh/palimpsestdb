//! Transactions: Snapshot reads, a private Write Set, and first-committer-
//! wins Snapshot Isolation at commit.

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::sync::atomic::Ordering;

use bson::{Bson, Document, RawDocument};
use psdb_storage::{KeyRange, StorageEngine};

use crate::catalog::{Cached, CollectionEntry};
use crate::collection_path::CollectionPath;
use crate::document;
use crate::error::{Error, Result};
use crate::filter::Filter;
use crate::index::{self, CandidateRange};
use crate::keys;
use crate::mvcc;
use crate::node::{CommitState, Node};

/// One entry of a Write Set: a logical key and its new value (`None`
/// deletes).
pub(crate) type Write<'a> = (&'a [u8], Option<&'a [u8]>);

/// Logical key → new value (`None` deletes), in key order.
pub(crate) type WriteSet = BTreeMap<Vec<u8>, Option<Vec<u8>>>;

/// Documents read as they are pulled, each as its key and stored bytes.
type StoredDocuments<'a> = Box<dyn Iterator<Item = Result<(Vec<u8>, Vec<u8>)>> + 'a>;

/// A Transaction: reads see the Snapshot taken at
/// [`Node::begin_transaction`] plus this Transaction's own writes; writes
/// stay in its Write Set until [`commit`](Self::commit).
///
/// Dropping a Transaction without committing aborts it.
pub struct Transaction<'node, E: StorageEngine> {
    pub(crate) node: &'node Node<E>,
    snapshot_ts: u64,
    /// Ordered so scans can overlay it on the Snapshot.
    write_set: WriteSet,
    /// Bytes of every key and value in the Write Set, checked against
    /// [`Limits::max_write_set_bytes`](crate::Limits::max_write_set_bytes).
    write_set_bytes: usize,
    /// Keys of the Catalog entries this Transaction used: Namespaces, and
    /// Collections with their schema and Indexes. At commit, one point
    /// lookup per key; a newer Version aborts with Collection Changed
    /// (ADR 0006). Added only through
    /// [`depend_on_catalog_entry`](Self::depend_on_catalog_entry).
    catalog_entry_reads: BTreeSet<Vec<u8>>,
    /// Key prefixes of Collections whose Documents and Index entries a
    /// schema change or Index creation relied on. The Catalog entry is not
    /// under the prefix, so it is covered by `catalog_entry_reads`. At
    /// commit, a Document committed into one after the Snapshot aborts with
    /// Collection Changed. Added only through
    /// [`depend_on_whole_collection`](Self::depend_on_whole_collection).
    collection_content_reads: BTreeSet<Vec<u8>>,
}

impl<'node, E: StorageEngine> Transaction<'node, E> {
    /// A Transaction whose Snapshot is the latest Visible commit.
    pub(crate) fn new(node: &'node Node<E>) -> Self {
        Self {
            node,
            snapshot_ts: node.register_snapshot(),
            write_set: WriteSet::new(),
            write_set_bytes: 0,
            catalog_entry_reads: BTreeSet::new(),
            collection_content_reads: BTreeSet::new(),
        }
    }

    /// A Transaction whose Write Set is `write_set`, outside the Write Set
    /// cap: a chunk of an Index build (ADR 0010).
    pub(crate) fn with_write_set(node: &'node Node<E>, write_set: WriteSet) -> Self {
        let mut txn = Self::new(node);
        txn.write_set = write_set;
        txn
    }

    /// The Commit Timestamp this Transaction's Snapshot was taken at.
    pub fn snapshot_ts(&self) -> u64 {
        self.snapshot_ts
    }

    /// Record that this Transaction used the Catalog entry at `key`, so the
    /// commit aborts with Collection Changed if another commit changes it
    /// after the Snapshot (ADR 0006).
    pub(crate) fn depend_on_catalog_entry(&mut self, key: Vec<u8>) {
        self.catalog_entry_reads.insert(key);
    }

    /// Record that this Transaction relied on every Document under
    /// `prefix`, so the commit aborts with Collection Changed if any
    /// Document there is committed after the Snapshot.
    pub(crate) fn depend_on_whole_collection(&mut self, prefix: Vec<u8>) {
        self.collection_content_reads.insert(prefix);
    }

    /// Read a logical key: own writes first, then the Snapshot, from the
    /// Catalog cache when it has the answer.
    pub(crate) fn read(&self, logical: &[u8]) -> Result<Option<Vec<u8>>> {
        if let Some(own) = self.write_set.get(logical) {
            return Ok(own.clone());
        }
        if keys::is_catalog_entry_key(logical)
            && let Cached::Known(cached) =
                self.node.catalog_cache.read_at(logical, self.snapshot_ts)
        {
            debug_assert_eq!(
                cached,
                mvcc::read_at(&self.node.engine, logical, self.snapshot_ts)?,
                "Catalog cache disagrees with the engine"
            );
            return Ok(cached);
        }
        mvcc::read_at(&self.node.engine, logical, self.snapshot_ts)
    }

    pub(crate) fn write(&mut self, logical: Vec<u8>, value: Option<Vec<u8>>) -> Result<()> {
        self.write_all(vec![(logical, value)])
    }

    /// Add every write to the Write Set, or none of them if together they
    /// would cross the Write Set cap.
    fn write_all(&mut self, writes: Vec<(Vec<u8>, Option<Vec<u8>>)>) -> Result<()> {
        let size =
            |key: &[u8], value: &Option<Vec<u8>>| key.len() + value.as_ref().map_or(0, Vec::len);
        let mut total = self.write_set_bytes;
        for (key, value) in &writes {
            total += size(key, value);
            if let Some(old) = self.write_set.get(key) {
                total -= size(key, old);
            }
        }
        if total > self.node.limits.max_write_set_bytes {
            return Err(Error::TransactionTooLarge);
        }
        self.write_set.extend(writes);
        self.write_set_bytes = total;
        Ok(())
    }

    /// Whether any live value exists in `range`, in the Snapshot with own
    /// writes overlaid. Stops at the first one.
    pub(crate) fn any_live_in(&self, range: &KeyRange) -> Result<bool> {
        let mut own = self
            .write_set
            .range(range.start.clone()..)
            .take_while(|(k, _)| range.contains(k));
        if own.any(|(_, v)| v.is_some()) {
            return Ok(true);
        }
        for item in mvcc::scan_range_at(&self.node.engine, range, self.snapshot_ts) {
            let (key, _) = item?;
            let deleted_by_own_write = self.write_set.get(&key) == Some(&None);
            if !deleted_by_own_write {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Every live value under `prefix`: the Snapshot with own writes
    /// overlaid, in key order, from the Catalog cache when it has the
    /// answer. Only the Index listing in `collection_entry` uses it: that
    /// listing runs on every Document operation and is short, since a
    /// Collection has few Indexes.
    pub(crate) fn scan(&self, prefix: &[u8]) -> Result<BTreeMap<Vec<u8>, Vec<u8>>> {
        let range = KeyRange::prefix(prefix);
        if keys::is_catalog_entry_key(prefix)
            && let Some(cached) = self.node.catalog_cache.scan_at(prefix, self.snapshot_ts)
        {
            debug_assert_eq!(
                cached,
                self.scan_snapshot(&range)?,
                "Catalog cache disagrees with the engine"
            );
            return Ok(self.overlay_own_writes(&range, cached));
        }
        let live = self.scan_snapshot(&range)?;
        Ok(self.overlay_own_writes(&range, live))
    }

    /// Every live value in `range` at the Snapshot, read from the engine.
    fn scan_snapshot(&self, range: &KeyRange) -> Result<BTreeMap<Vec<u8>, Vec<u8>>> {
        mvcc::scan_range_at(&self.node.engine, range, self.snapshot_ts).collect()
    }

    /// `live` with this Transaction's writes in `range` laid over it.
    fn overlay_own_writes(
        &self,
        range: &KeyRange,
        mut live: BTreeMap<Vec<u8>, Vec<u8>>,
    ) -> BTreeMap<Vec<u8>, Vec<u8>> {
        let own = self
            .write_set
            .range(range.start.clone()..)
            .take_while(|(k, _)| range.contains(k));
        for (key, value) in own {
            match value {
                Some(v) => live.insert(key.clone(), v.clone()),
                None => live.remove(key),
            };
        }
        live
    }

    /// Every live key and value in `range`: the Snapshot with own writes
    /// overlaid, in key order, pulled from one engine iterator (ADR 0018).
    // `use<..>` leaves `range` out: the iterator keeps a clone, so callers
    // may pass a temporary.
    pub(crate) fn scan_range(
        &self,
        range: &KeyRange,
    ) -> impl Iterator<Item = Result<(Vec<u8>, Vec<u8>)>> + use<'_, 'node, E> {
        let snapshot = mvcc::scan_range_at(&self.node.engine, range, self.snapshot_ts);
        let range = range.clone();
        let own = self
            .write_set
            .range(range.start.clone()..)
            .take_while(move |(key, _)| range.contains(key));
        Self::overlay(snapshot, own)
    }

    /// `snapshot` with the own writes in `own` laid over it. Both come in
    /// key order, and so does the result: it is the merge step of merge
    /// sort, except that where both have a key the own write wins, and an
    /// own delete (`None`) hides the key. A Snapshot error is passed on as
    /// soon as it comes; the caller stops there.
    fn overlay<'w>(
        snapshot: impl Iterator<Item = Result<(Vec<u8>, Vec<u8>)>>,
        own: impl Iterator<Item = (&'w Vec<u8>, &'w Option<Vec<u8>>)>,
    ) -> impl Iterator<Item = Result<(Vec<u8>, Vec<u8>)>> {
        use std::cmp::Ordering::{Equal, Greater, Less};

        let mut snapshot = snapshot.peekable();
        let mut own = own.peekable();
        std::iter::from_fn(move || {
            loop {
                // Whose key comes next: `Less` is the Snapshot's, `Greater`
                // the own write's, `Equal` a key both have.
                let next = match (snapshot.peek(), own.peek()) {
                    (None, None) => return None,
                    (Some(Err(_)), _) => return snapshot.next(),
                    (Some(Ok(_)), None) => Less,
                    (None, Some(_)) => Greater,
                    (Some(Ok((key, _))), Some((own_key, _))) => key.cmp(own_key),
                };
                match next {
                    // A key this Transaction did not write.
                    Less => return snapshot.next(),
                    // The own write replaces the Snapshot's value.
                    Equal => drop(snapshot.next()),
                    // A key only this Transaction wrote.
                    Greater => {}
                }
                // A delete returns nothing, so the loop moves on to the next key.
                if let Some((key, Some(value))) = own.next() {
                    return Some(Ok((key.clone(), value.clone())));
                }
            }
        })
    }

    /// Insert a Document. If it has no `_id`, a UUIDv7 is generated.
    /// Returns the Document ID.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidId`] if `_id` is not a valid Document ID.
    /// - [`Error::InvalidDocument`] if the Document breaks a [`Limits`](crate::Limits) limit.
    /// - [`Error::DuplicateId`] if a Document with this `_id` exists.
    /// - [`Error::TypeMismatch`] if it gives a Strict Field a value of
    ///   another type.
    /// - [`Error::DuplicateValue`] if it gives a unique Index a value another
    ///   Document has.
    pub fn insert(&mut self, collection: &CollectionPath, doc: Document) -> Result<Bson> {
        let entry = self.collection_entry(collection)?;
        let (id, bytes) = document::prepare(doc, None, &self.node.limits, &self.node.id_generator)?;
        let key = keys::document_key(entry.namespace_id, entry.id, &id)?;
        if self.read(&key)?.is_some() {
            return Err(Error::DuplicateId(id));
        }
        self.write_document(&entry, key, None, Some(bytes))?;
        Ok(id)
    }

    /// The Document with this Document ID, if it exists.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidId`] if `id` is not a valid Document ID.
    pub fn get(&mut self, collection: &CollectionPath, id: &Bson) -> Result<Option<Document>> {
        let (ns_id, coll_id) = self.resolve_collection(collection)?;
        let key = keys::document_key(ns_id, coll_id, id)?;
        self.read(&key)?
            .map(|bytes| document::decode(&bytes))
            .transpose()
    }

    /// Replace the whole Document with this Document ID. `doc` may omit
    /// `_id`; if present it must equal `id`. Returns `false` if no such
    /// Document exists (nothing is written).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidId`] if `id` is not a valid Document ID.
    /// - [`Error::InvalidDocument`] if `doc` has another `_id`, or breaks a
    ///   [`Limits`](crate::Limits) limit.
    /// - [`Error::TypeMismatch`] if it gives a Strict Field a value of
    ///   another type.
    /// - [`Error::DuplicateValue`] if it gives a unique Index a value another
    ///   Document has.
    pub fn replace(
        &mut self,
        collection: &CollectionPath,
        id: &Bson,
        doc: Document,
    ) -> Result<bool> {
        let entry = self.collection_entry(collection)?;
        let key = keys::document_key(entry.namespace_id, entry.id, id)?;
        let Some(old) = self.read(&key)? else {
            return Ok(false);
        };
        let (_, bytes) =
            document::prepare(doc, Some(id), &self.node.limits, &self.node.id_generator)?;
        self.write_document(&entry, key, Some(&old), Some(bytes))?;
        Ok(true)
    }

    /// Delete the Document with this Document ID. Returns `false` if no such
    /// Document exists.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidId`] if `id` is not a valid Document ID.
    pub fn delete(&mut self, collection: &CollectionPath, id: &Bson) -> Result<bool> {
        let entry = self.collection_entry(collection)?;
        let key = keys::document_key(entry.namespace_id, entry.id, id)?;
        let Some(old) = self.read(&key)? else {
            return Ok(false);
        };
        self.write_document(&entry, key, Some(&old), None)?;
        Ok(true)
    }

    /// Write a Document's new Version (`None` deletes) together with the
    /// changes to every Index of its Collection, after checking Strict
    /// Fields and unique Indexes. Nothing is written if any check fails.
    fn write_document(
        &mut self,
        entry: &CollectionEntry,
        key: Vec<u8>,
        old: Option<&[u8]>,
        new: Option<Vec<u8>>,
    ) -> Result<()> {
        let old = old.map(document::raw).transpose()?;
        let new_doc = new.as_deref().map(document::raw).transpose()?;
        if let Some(doc) = new_doc {
            entry.check_strict(doc)?;
        }
        let doc_id = &key[entry.prefix().len()..];
        let mut writes = Vec::new();
        for ix in &entry.indexes {
            let index_entry = |doc: Option<&RawDocument>| match doc {
                Some(doc) => entry.index_entry(ix, doc, doc_id),
                None => Ok(None),
            };
            let (before, after) = (index_entry(old)?, index_entry(new_doc)?);
            // An unchanged value keeps its entry: it points to the Document
            // ID, not to a Version (ADR 0011).
            if before == after {
                continue;
            }
            // During a build a unique value can still have two owners; keep the
            // other Document's entry. With no entry at the Snapshot, still
            // write the removal: a chunk may have written one since, and the
            // write-write check catches it (ADR 0013).
            if let Some(before) = before
                && (!before.unique || self.read(&before.key)?.is_none_or(|owner| owner == doc_id))
            {
                writes.push((before.key, None));
            }
            if let Some(after) = after {
                if after.unique
                    && let Some(owner) = self.read(&after.key)?
                    && owner != doc_id
                {
                    return Err(Error::DuplicateValue(format!(
                        "another document already has this {} in the unique index on it",
                        ix.path
                    )));
                }
                writes.push((after.key, Some(doc_id.to_vec())));
            }
        }
        writes.push((key, new));
        self.write_all(writes)
    }

    /// Every Document in the Collection that matches `filter`, in no
    /// particular order (ADR 0017). Reads candidates from a range of `_id`s
    /// or from an Index when one fits the filter (see
    /// [`Node::create_index`]), and the whole Collection otherwise; either
    /// way every candidate is checked against the whole filter.
    ///
    /// The Documents stream: they are read from the engine a chunk at a
    /// time as the iterator advances (ADR 0016), so the Transaction stays
    /// borrowed (`'txn`) until the iterator is dropped.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidFilter`] if `filter` cannot be parsed. The iterator
    /// yields the read errors, and ends after the first.
    pub fn find<'txn>(
        &'txn mut self,
        collection: &CollectionPath,
        filter: &Document,
    ) -> Result<impl Iterator<Item = Result<Document>> + 'txn> {
        let filter = Filter::parse(filter)?;
        let entry = self.collection_entry(collection)?;
        // From here on only reads, so the iterator can borrow `self` shared.
        let this = &*self;
        let mut candidates: Box<dyn Iterator<Item = Result<Vec<u8>>> + 'txn> =
            match index::plan(&filter, &entry) {
                None => {
                    let documents = this.scan_range(&entry.documents());
                    Box::new(documents.map(|item| item.map(|(_, bytes)| bytes)))
                }
                Some(ranges) => Box::new(this.read_plan(entry, ranges)),
            };
        Ok(std::iter::from_fn(move || {
            while let Some(bytes) = candidates.next() {
                match bytes.and_then(|bytes| Self::decode_if_matches(&filter, &bytes)) {
                    Ok(None) => {}
                    Ok(Some(doc)) => return Some(Ok(doc)),
                    Err(e) => {
                        // End the iterator after its first error.
                        candidates = Box::new(std::iter::empty());
                        return Some(Err(e));
                    }
                }
            }
            None
        }))
    }

    /// The Documents an Index plan's `ranges` name in the Collection
    /// `entry`, each once. The ranges are read in turn, and a Document that
    /// lies in an earlier range is skipped: it was a candidate there, checked
    /// against the same filter at the same Snapshot (ADR 0017).
    fn read_plan(
        &self,
        entry: CollectionEntry,
        ranges: Vec<CandidateRange>,
    ) -> impl Iterator<Item = Result<Vec<u8>>> + '_ {
        // Each range's iterator needs the plan, and the returned iterator
        // owns them all, so they share it.
        let entry = Rc::new(entry);
        let ranges = Rc::new(ranges);
        (0..ranges.len()).flat_map(move |k| {
            let (entry, ranges) = (Rc::clone(&entry), Rc::clone(&ranges));
            self.read_range(&entry.prefix(), &ranges[k])
                .filter_map(move |item| {
                    let (key, bytes) = match item {
                        Ok(document) => document,
                        Err(e) => return Some(Err(e)),
                    };
                    match Self::lies_in_any(&ranges[..k], &entry, &key, &bytes) {
                        Ok(false) => Some(Ok(bytes)),
                        // Already a candidate under an earlier range.
                        Ok(true) => None,
                        Err(e) => Some(Err(e)),
                    }
                })
        })
    }

    /// Whether any of `ranges` holds the Document `bytes`, stored at `key`
    /// in the Collection `entry`.
    fn lies_in_any(
        ranges: &[CandidateRange],
        entry: &CollectionEntry,
        key: &[u8],
        bytes: &[u8],
    ) -> Result<bool> {
        let doc = document::raw(bytes)?;
        // shortcut: every candidate is checked against every earlier range, so
        // work grows with the square of the range count; upgrade with the
        // Unscheduled roadmap item for huge `$or`s.
        for range in ranges {
            if range.holds(entry, key, doc)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The key and value of every Document `range` names, in the Collection
    /// whose keys start with `prefix`.
    fn read_range(&self, prefix: &[u8], range: &CandidateRange) -> StoredDocuments<'_> {
        match range {
            CandidateRange::Documents(range) => Box::new(self.scan_range(range)),
            CandidateRange::Index(range) => {
                let prefix = prefix.to_vec();
                Box::new(self.scan_range(range).filter_map(move |item| {
                    let doc_id = match item {
                        Ok((_, doc_id)) => doc_id,
                        Err(e) => return Some(Err(e)),
                    };
                    let key = [prefix.as_slice(), &doc_id].concat();
                    match self.read(&key) {
                        Ok(Some(bytes)) => Some(Ok((key, bytes))),
                        // A key whose Document is gone is skipped.
                        Ok(None) => None,
                        Err(e) => Some(Err(e)),
                    }
                }))
            }
        }
    }

    /// The decoded Document in `bytes` if it matches `filter`, else `None`.
    fn decode_if_matches(filter: &Filter, bytes: &[u8]) -> Result<Option<Document>> {
        if !filter.matches_raw(document::raw(bytes)?)? {
            return Ok(None);
        }
        document::decode(bytes).map(Some)
    }

    /// Commit. Returns the Commit Timestamp, or the Snapshot timestamp for a
    /// Transaction that wrote nothing.
    ///
    /// # Errors
    ///
    /// A Transaction that wrote nothing always commits, unless the Node is
    /// poisoned. Otherwise:
    ///
    /// - [`Error::WriteConflict`] (an Abort, retryable) if a concurrent
    ///   Transaction committed a write to any key this one wrote.
    /// - [`Error::CollectionChanged`] (an Abort, retryable) if a Catalog
    ///   entry this one used changed since its Snapshot, or a Document was
    ///   committed to a Collection whose every Document this one checked.
    /// - [`Error::TransactionTooLarge`], in a durable Node, if its WAL Record
    ///   would exceed 4 GiB; nothing is written.
    /// - [`Error::KeyTooLarge`] if an indexed value or a name makes a key
    ///   too long; nothing is written.
    /// - [`Error::CommitOutcomeUnknown`] if the WAL or the engine fails
    ///   partway. This poisons the Node: every later commit, read-only or
    ///   not, fails with [`Error::Poisoned`].
    ///
    /// # Panics
    ///
    /// If one of the Node's locks is poisoned; see [`Node`](crate::Node#panics).
    pub fn commit(self) -> Result<u64> {
        let node = self.node;
        // Read-only: skip the lock, so it never waits behind another commit's fsync.
        if self.write_set.is_empty() && !node.poisoned.load(Ordering::Relaxed) {
            return Ok(self.snapshot_ts);
        }
        let mut commit_state = node.commit_lock.lock().expect("lock poisoned");
        self.commit_under_lock(&mut commit_state)
    }

    /// [`commit`](Self::commit), for a caller already holding the commit
    /// lock.
    pub(crate) fn commit_under_lock(self, commit_state: &mut CommitState) -> Result<u64> {
        if self.node.poisoned.load(Ordering::Relaxed) {
            return Err(Error::Poisoned);
        }
        // A read-only Transaction saw a consistent Snapshot and wrote nothing
        // that could be lost, so it commits even if a Collection it read was
        // dropped since.
        if self.write_set.is_empty() {
            return Ok(self.snapshot_ts);
        }
        let engine = &self.node.engine;
        let changed_since_snapshot = |key: &[u8]| -> Result<bool> {
            Ok(mvcc::latest_commit_ts(engine, key)?.is_some_and(|ts| ts > self.snapshot_ts))
        };

        for key in &self.catalog_entry_reads {
            // Own Catalog writes are covered by the write-write check below.
            if !self.write_set.contains_key(key) && changed_since_snapshot(key)? {
                return Err(Error::CollectionChanged);
            }
        }
        // shortcut: on a Collection that gets Documents all the time, a
        // Strict change can abort every retry, since one lands while the
        // existing Documents are checked; upgrade to the gradual design
        // (.scratch/v1.0-hardening/issues/01-gradual-strict-field.md) if that bites.
        for prefix in &self.collection_content_reads {
            // No entry: no Document written since the Node opened, which
            // precedes every Snapshot.
            if commit_state
                .collection_updated_at
                .get(prefix)
                .is_some_and(|&ts| ts > self.snapshot_ts)
            {
                return Err(Error::CollectionChanged);
            }
        }
        for key in self.write_set.keys() {
            if changed_since_snapshot(key)? {
                return Err(Error::WriteConflict);
            }
        }
        commit_state.apply_commit(
            engine,
            &self.node.catalog_cache,
            &self.node.latest_visible_commit_ts,
            &self.node.poisoned,
            &self.write_set,
        )
    }

    /// Abort, discarding the Write Set. Same as dropping the Transaction.
    pub fn abort(self) {}
}

impl<E: StorageEngine> Drop for Transaction<'_, E> {
    fn drop(&mut self) {
        self.node.unregister_snapshot(self.snapshot_ts);
    }
}

/// Every entry of `write_set`, borrowed, in key order.
pub(crate) fn writes(write_set: &WriteSet) -> impl Iterator<Item = Write<'_>> {
    write_set.iter().map(|(k, v)| (k.as_slice(), v.as_deref()))
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use psdb_storage_memory::MemoryEngine;

    use crate::Node;
    use crate::error::Error;
    use crate::transaction::{Transaction, WriteSet};

    #[test]
    fn overlay_merges_own_writes_into_the_snapshot() {
        let pair = |k: &str, v: &str| (k.as_bytes().to_vec(), v.as_bytes().to_vec());
        let snapshot = [
            pair("a", "1"),
            pair("b", "2"),
            pair("c", "3"),
            pair("d", "4"),
        ];
        let own: WriteSet = [
            (b"b".to_vec(), Some(b"9".to_vec())),
            (b"c".to_vec(), None),
            (b"cc".to_vec(), None),
            (b"e".to_vec(), Some(b"5".to_vec())),
        ]
        .into();
        let merged: Vec<_> =
            Transaction::<MemoryEngine>::overlay(snapshot.into_iter().map(Ok), own.iter())
                .map(Result::unwrap)
                .collect();
        assert_eq!(
            merged,
            [
                pair("a", "1"),
                pair("b", "9"),
                pair("d", "4"),
                pair("e", "5")
            ],
            "b replaced, c deleted, cc deleted though never there, e inserted"
        );
    }

    #[test]
    fn overlay_passes_a_snapshot_error_on_before_later_own_writes() {
        let snapshot = [
            Ok((b"a".to_vec(), b"1".to_vec())),
            Err(Error::Corruption("bad".into())),
        ];
        let own: WriteSet = [(b"b".to_vec(), Some(b"2".to_vec()))].into();
        let mut merged = Transaction::<MemoryEngine>::overlay(snapshot.into_iter(), own.iter());
        assert!(matches!(merged.next(), Some(Ok(_))));
        assert!(matches!(merged.next(), Some(Err(Error::Corruption(_)))));
    }

    #[test]
    fn read_only_commit_does_not_wait_for_the_commit_lock() {
        let node = Node::new(MemoryEngine::new()).unwrap();
        let held = node.commit_lock.lock().unwrap();
        let (done, finished) = mpsc::channel();
        thread::scope(|s| {
            s.spawn(|| done.send(node.begin_transaction().commit()).unwrap());
            let committed = finished.recv_timeout(Duration::from_secs(5));
            drop(held);
            assert!(matches!(committed, Ok(Ok(_))), "read-only commit blocked");
        });
    }
}
