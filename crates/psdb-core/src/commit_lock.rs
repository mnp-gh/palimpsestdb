//! The commit lock, which serves its takers first come, first served
//! (ADR 0019).

use std::ops::{Deref, DerefMut};
use std::sync::{Condvar, Mutex, MutexGuard};

use crate::node::CommitState;

/// A ticket lock around [`CommitState`]: each taker draws the next ticket
/// and waits until it is served, so a taker that releases the lock and asks
/// again at once queues behind those already waiting.
pub(crate) struct CommitLock {
    /// Private, so nothing can take it without a ticket. The ticket already
    /// leaves it uncontended; the Mutex hands out `&mut` from `&self` without
    /// `unsafe`, and its poisoning fails takers fast after a panic.
    state: Mutex<CommitState>,
    /// A Mutex, not atomics: `released` needs one to wait without a lost
    /// wakeup.
    ticket_counter: Mutex<TicketCounter>,
    released: Condvar,
}

struct TicketCounter {
    next: u64,
    serving: u64,
}

impl CommitLock {
    pub(crate) fn new(state: CommitState) -> Self {
        Self {
            state: Mutex::new(state),
            ticket_counter: Mutex::new(TicketCounter {
                next: 0,
                serving: 0,
            }),
            released: Condvar::new(),
        }
    }

    /// Wait for every earlier taker to finish, then take the lock.
    ///
    /// # Panics
    ///
    /// If a thread panicked while holding it. The next ticket is still
    /// served, so the takers queued behind panic in turn instead of hanging.
    pub(crate) fn lock(&self) -> CommitGuard<'_> {
        let turn = self.wait_for_turn();
        // On a panic here `turn` drops and serves the next ticket.
        let state = self.state.lock().expect("lock poisoned");
        CommitGuard { state, _turn: turn }
    }

    fn wait_for_turn(&self) -> Turn<'_> {
        let mut ticket_counter = self.ticket_counter.lock().expect("lock poisoned");
        let ticket = ticket_counter.next;
        ticket_counter.next += 1;
        let _served = self
            .released
            .wait_while(ticket_counter, |ticket_counter| {
                ticket_counter.serving != ticket
            })
            .expect("lock poisoned");
        Turn(self)
    }

    pub(crate) fn is_poisoned(&self) -> bool {
        self.state.is_poisoned()
    }
}

/// Holds the commit lock until dropped, also on a panic.
pub(crate) struct CommitGuard<'a> {
    // Fields drop in order: `state` unlocks before the next ticket is served.
    state: MutexGuard<'a, CommitState>,
    // Its own value, not a `Drop` on `CommitGuard`: it serves the next ticket
    // even if `lock()` panics before a guard exists, and only after `state`
    // unlocks, since a struct's own `drop` runs before its fields drop.
    _turn: Turn<'a>,
}

impl Deref for CommitGuard<'_> {
    type Target = CommitState;

    fn deref(&self) -> &CommitState {
        &self.state
    }
}

impl DerefMut for CommitGuard<'_> {
    fn deref_mut(&mut self) -> &mut CommitState {
        &mut self.state
    }
}

/// The ticket being served; dropping it serves the next one.
struct Turn<'a>(&'a CommitLock);

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let lock = self.0;
        lock.ticket_counter.lock().expect("lock poisoned").serving += 1;
        // shortcut: every release wakes every waiter; give each waiter its
        // own Condvar if a profile shows it
        lock.released.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::mpsc;
    use std::thread;

    use super::*;

    fn commit_lock() -> CommitLock {
        CommitLock::new(CommitState::new(None))
    }

    fn queued(lock: &CommitLock) -> u64 {
        let ticket_counter = lock.ticket_counter.lock().unwrap();
        ticket_counter.next - ticket_counter.serving
    }

    #[test]
    fn serves_takers_in_the_order_they_arrive() {
        let lock = commit_lock();
        let held = lock.lock();
        let (served, order) = mpsc::channel();
        thread::scope(|s| {
            for taker in 1..=3 {
                let (lock, served) = (&lock, served.clone());
                s.spawn(move || {
                    let _guard = lock.lock();
                    served.send(taker).unwrap();
                });
                while queued(lock) <= taker {
                    thread::yield_now();
                }
            }
            drop(held);
        });
        assert_eq!(order.try_iter().collect::<Vec<_>>(), [1, 2, 3]);
    }

    #[test]
    fn takers_queued_behind_a_poisoned_lock_panic_instead_of_hanging() {
        let lock = commit_lock();
        let _ = catch_unwind(AssertUnwindSafe(|| {
            let _guard = lock.lock();
            panic!("test induced panic to poison commit lock");
        }));
        assert!(lock.is_poisoned());
        for _ in 0..2 {
            assert!(catch_unwind(AssertUnwindSafe(|| lock.lock())).is_err());
        }
    }
}
