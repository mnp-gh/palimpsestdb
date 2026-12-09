# v0.4.7: Unordered find, streamed listings

Status: ready-for-agent

Needs v0.4.4 (pull iterators). v0.4.3 streams `find` but still buffers every candidate key of an Index plan to keep Document ID order, and leaves Catalog listings unstreamed. This drops the order promise so nothing is buffered ([ADR 0017](../../docs/adr/0017-find-results-are-unordered.md)), and streams listings so a Namespace can hold ~1M Collections.

## Out of scope

- Sorting or ordering options (v0.8).
- Read Markers for a stream the caller stops reading partway (v0.5).
- A Catalog caching strategy: the Catalog cache still loads every Catalog entry when the Node opens. Loading on demand or a bounded cache with eviction needs its own design (Unscheduled).
- Bloom filters or planner changes for huge `$or`s (Unscheduled).
- Streaming `Node::list_namespaces`, `Node::list_collections` and `Node::find`: they collect into a `Vec` and are to be removed later, so at 1M Collections one call holds every name.

## Change

- `find` promises no order (ADR 0017). `candidate_keys` and its `BTreeSet` go (`transaction.rs:451`): a full scan or `_id` range streams Documents as today; an Index range streams its entries from the engine iterator (v0.4.4) and reads each Document by key.
- `$or` plans: `index::plan` keeps returning one flat list of ranges. They are read in turn; a candidate from range *k* is returned only if it matches the whole filter and lies in no range 0..*k*-1 (its Document key, or its Index entry key built from the Document, against each range). Anything in an earlier range was a candidate there, checked against the same filter at the same Snapshot, so it was already returned; this covers nested `$or` with no recursion. Add a `shortcut:` comment: work grows with the square of the range count; see the Unscheduled roadmap item.
- `Transaction::list_namespaces` and `list_collections` return `Result<impl Iterator<Item = Result<String>> + '_>`, like `find`. `Node::list_namespaces` and `Node::list_collections` stay autocommit and collect into a `Vec`, like `Node::find`. Listings keep their byte-order promise: they stream in key order, which is name order, so ADR 0017 does not apply to them.
- Namespace and Collection listings always read the engine at the Snapshot, through the same iterator as `find`, never the Catalog cache. The Index listing inside `collection_entry` (`catalog.rs:395`) keeps reading the cache through `Transaction::scan` and `CatalogCache::scan_at` (`transaction.rs:165`): it runs on every Document operation, a Collection has few Indexes, and the cache holds every entry in RAM either way. Update `Transaction::scan`'s doc comment to say only the Index listing uses it. Add a `shortcut:` comment on `CatalogCache` that it loads the whole Catalog into RAM.
- Doc comments that promise Document ID order (`Transaction::find`, `Node::find`) say results are unordered.

## Tests

- An Index plan returns the same Documents as a full scan (compared as sorted IDs).
- An `$or` with overlapping branches (`{$or: [{age: 30}, {_id: X}]}`, X has age 30) returns each Document once.
- A nested `$or` with overlapping branches returns each Document once.
- `list_collections` returns every name once, and still matches the Snapshot when a Collection is created after it partway through.
- Existing `find` tests that assume Document ID order compare sorted IDs.
