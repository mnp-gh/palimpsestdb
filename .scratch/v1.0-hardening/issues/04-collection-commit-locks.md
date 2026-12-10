# Collection commit locks

Status: needs-triage

Scheduled for v1.0, if its benchmarks show commits in one Collection stalling on checks or build chunks in another. v0.5 and v0.6 must keep it cheap (see Timing).

Today `Transaction::commit_under_lock` (`transaction.rs`) runs its conflict checks under the Node-wide commit lock, before `apply_commit`. That costs one engine seek per Catalog entry read and per written key, Index entries included, so a bulk insert of 100k Documents with two Indexes does about 300k seeks while every commit in every other Collection waits. Index build chunks (`IndexBuild::step`) likewise scan their Documents under the commit lock. The checks only need to exclude commits to the same keys, and every key belongs to one Collection (ADR 0005), so a lock per Collection covers them; only `apply_commit` (Commit Timestamp, WAL, Apply, publish) needs the commit lock.

## Out of scope

- Group commit (one fsync for many commits). In a durable Node the fsync dominates the commit lock's hold time for small Transactions; this spec does not change that.
- Read Markers (v0.5), beyond the constraint under Timing.

## Change

- A fixed array of commit slots (mutexes) in `Node`, indexed by a hash of the Collection ID: bounded memory at ~1M Collections, nothing created or reclaimed per Collection. Two Collections sharing a slot wait for each other; add a `shortcut:` comment with the slot count. Each slot serves its takers first come, first served, like the commit lock (ADR 0019): an Index build holds its Collection's slot per chunk, so an unfair slot would let it starve that Collection's writers.
- A key maps to a slot: Document and Index entry keys and a Collection's Catalog entry and its Index entries by Collection ID; a Namespace entry by Namespace ID; keys outside any Namespace (`create_namespace`) to one root slot.
- A commit takes the slots of its written keys, its `catalog_entry_reads` and its `collection_content_reads`, in ascending slot order (no deadlock), runs the checks, then takes the commit lock for `apply_commit`. It releases the commit lock, then the slots. Slots are held through `apply_commit`, so no conflicting commit validates before this one is Applied.
- `collection_updated_at` leaves `CommitState`: it is read in the checks, now outside the commit lock. Either per slot, or a concurrent map; v1.0 issue 02 (its growth) may be solved at the same time.
- `IndexBuild::step` holds its Collection's slot while reading the chunk and computing entries, and takes the commit lock only to commit them. ADR 0013's rule (no Document changes between a chunk reading it and committing its entries) still holds, since every writer to that Collection takes the same slot.
- Checkpoint keeps taking only the commit lock.
- A new ADR amending ADR 0013: the commit lock no longer covers conflict checks.

## Tests

- A commit to Collection A completes while a commit to Collection B is held in its checks (test seam that blocks inside the checks).
- Two commits writing the same key still give one Write Conflict.
- Index build: a writer to another Collection commits while a chunk is scanning.
- Simulator interleavings over two or more Collections, including drops and Index builds.

## Timing

Effort now (on v0.4.7): about 2–3 days. Roughly 200–300 lines plus tests and the ADR. Issue 10 (builds starving writers) should land first or together, since its fix also touches `IndexBuild::step`.

Effort after v0.5: about 1–2 days more. v0.5 adds Read Marker validation to the same pre-apply section, written assuming the commit lock serialises every validation. Partitioning it later means locking the slots of the Collections a Transaction read too (or write skew across disjoint slots slips through), and re-checking SSI under partitioned validation. In return, v0.5's history checker would verify the change.

Effort at v1.0: about 3–5 days. On top of v0.5's rework, v0.6's group commit batches `apply_commit` under a leader's fsync, and a commit's slots must stay held until that fsync covers it. v0.9's own Storage Engine changes what each conflict-check seek costs, so measure on it, not earlier.

Constraints on earlier versions, so this stays cheap:

- v0.5: keep Read Marker state keyed by Collection, and validate a Transaction only against markers of Collections it read or wrote.
- v0.6: keep the conflict checks a separate step before the batched Apply and fsync, so slots can later wrap the checks without redesigning group commit.

Measure first: time the checks against the fsync on a bulk insert and on small Transactions, with concurrent clients through the server.
