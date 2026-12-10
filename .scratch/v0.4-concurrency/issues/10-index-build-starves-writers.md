# Index builds can starve writers

Status: ready-for-agent
Priority: fix before v0.5 starts

`Node::create_index` builds in chunks, releasing the commit lock between them so other commits get through (ADR 0013). Between chunks it only calls `std::thread::yield_now()` (`index.rs`, the `shortcut:` comment). std's `Mutex` makes no fairness promise, so the build can take the lock straight back before a waiting writer runs: writers then wait for the whole build, which is what background builds exist to prevent.

## Evidence

`tests/threads.rs` `other_threads_commit_while_an_index_builds` (four writers commit in a loop during a 10,000-Document build; at least one must get through) failed in CI on PR #15, an unrelated change.

- Locally it fails in about 11% of runs under CPU contention (16 copies at once, 9 of 80 failed) and never on an idle 8-core machine (0 of 100).
- Every failing run has the same signature: each of the four writers had started one commit attempt, and none completed or aborted during the whole build. Passing runs commit 460 to 1,200 times. So the writers were blocked on the commit lock, not slow to start.

The test is `#[ignore]`d until this is fixed; re-enable it as part of the fix.

## Fix

Make the commit lock a first-come, first-served ticket lock ([ADR 0019](../../../docs/adr/0019-commit-lock-serves-first-come-first-served.md)), without a new dependency:

- New module `crates/psdb-core/src/commit_lock.rs`: `CommitLock` owns `state: Mutex<CommitState>` (private, so nothing takes it without a ticket), `tickets: Mutex<TicketCounter>` with `TicketCounter { next, serving }`, and a Condvar `released`. It exposes only `lock()`, returning a `CommitGuard`, and `is_poisoned()`.
- `lock()` draws `tickets.next`, waits on `released` until `tickets.serving` equals its ticket, then locks `state`. If `state` is poisoned, it advances `serving` before panicking, so the threads queued behind it panic in turn instead of hanging.
- `CommitGuard`'s drop (also on panic) unlocks `state`, advances `serving` and calls `released.notify_all()`, with `// shortcut: every release wakes every waiter; give each waiter its own Condvar if a profile shows it`.
- `Node.commit_lock` becomes a `CommitLock`. `Transaction::commit`, `IndexBuild::step`, `Node::checkpoint` and `poison_commit_lock_for_test` keep calling `commit_lock.lock()`; `begin()` keeps calling `is_poisoned()`. `Node::create_index` loses `yield_now()` and its `shortcut:` comment.
- `ARCHITECTURE.md` gains the module.

Rejected: a one-way hand-off (the build can still be starved), a two-way hand-off (covers only the build), `parking_lot::FairMutex` (no lock poisoning, which the Panics docs and `begin_fails_fast_when_commit_lock_is_poisoned` rely on), and holding the lock for the whole build (the lock is per Node).

Done when `other_threads_commit_while_an_index_builds` is no longer ignored and passes 80 of 80 runs under the contention above (its writers commit with no pause, so it also hangs if the build starves), `cargo fmt --check`, `scripts/lint.sh` and `scripts/mutants.sh` pass, and ROADMAP's v0.4.8 row is marked Done.
