# The commit lock serves waiters first come, first served

Every commit, Index build chunk and Checkpoint takes the one commit lock per Node (ADR 0013). std's `Mutex` makes no fairness promise: a thread that releases it and asks again at once usually gets it back before a sleeping waiter wakes, so an Index build could take every chunk in a row while writers waited out the whole build. The commit lock is now a ticket lock: each taker draws the next ticket and waits until it is served, so a build's next chunk waits behind the writers already queued and writers arriving later wait behind it. Neither starves the other, and neither starves a Checkpoint. The lock is held through a WAL fsync, so handing it to a sleeping waiter instead of a running thread costs microseconds against milliseconds.

## Considered Options

- **A yield hint between chunks** (v0.4): no guarantee; writers starved in about 11% of runs under CPU contention.
- **One-way hand-off**: count waiting writers; after a chunk the build waits until one has taken the lock. Writers no longer starve, but a steady stream of writers can still starve the build.
- **Two-way hand-off**: also stop writers while the build waits for the lock. Neither starves, but only the build is covered, and the flag needs its own guard so a failed chunk cannot stall every writer.
- **`parking_lot::FairMutex`**: hands the lock to the longest waiter, waking only that one, but it has no lock poisoning, on which a Node relies to fail fast after a panic mid-commit; and it is a new dependency.
- **Hold the lock for the whole build**, as PostgreSQL's plain `CREATE INDEX` blocks writes to its table: here the lock is per Node, so every Collection's writes would stop (ADR 0010, replaced by ADR 0013).

## Consequences

- The mutex is private to `CommitLock`, so no code can take it without a ticket.
- A poisoned commit lock still serves the next ticket: each queued taker moves the queue on, then panics, as every taker did before.
- Every release wakes every waiter, and all but the next go back to sleep. Fine at embedded-mode thread counts; a wake-up per waiter is the upgrade if it shows in a profile.
- Commits are served in arrival order too, giving up the throughput an unfair lock gains from a running thread taking it straight back.
