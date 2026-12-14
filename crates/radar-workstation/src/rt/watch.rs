//! One value, many readers: the latest value wins, and a reader never holds
//! up a publisher (ADR-0036 §6). Serves the ingest status, backfill's
//! closed-volume counter, the cold-start anchor hand-off and, through
//! [`super::Shutdown`], the shutdown signal.
//!
//! A watch is a `Mutex` plus a `Condvar`. Each waiter checks its predicate
//! under the same mutex the publisher takes before it notifies, so no wakeup
//! is lost. Every wait has a timeout, so the worst a bug could do is delay a
//! wait; it could never hang one (ADR-0036 §6). Every lock recovers from poison,
//! as `AppState` does (ADR-0018): a panic in one thread cannot stop another
//! from reading the value.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// A wait's end point. `None` when `now + timeout` overflows `Instant`,
/// which in practice means "no deadline".
#[derive(Clone, Copy)]
pub(super) struct Deadline(Option<Instant>);

impl Deadline {
    pub(super) fn after(timeout: Duration) -> Self {
        Self(Instant::now().checked_add(timeout))
    }

    pub(super) fn remaining(self) -> Duration {
        self.0.map_or(Duration::MAX, |at| at.saturating_duration_since(Instant::now()))
    }
}

struct State<T> {
    value: T,
    /// Live [`Publisher`]s. The watch is closed at 0.
    publishers: usize,
}

struct Shared<T> {
    state: Mutex<State<T>>,
    changed: Condvar,
}

impl<T> Shared<T> {
    fn lock(&self) -> MutexGuard<'_, State<T>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Creates a watch holding `initial`.
pub fn watch<T>(initial: T) -> (Publisher<T>, Reader<T>) {
    let shared = Arc::new(Shared {
        state: Mutex::new(State { value: initial, publishers: 1 }),
        changed: Condvar::new(),
    });
    (Publisher(Arc::clone(&shared)), Reader(shared))
}

/// The writing half. Every clone publishes into the same watch. The watch
/// closes, waking every waiter, when the last clone drops.
pub struct Publisher<T>(Arc<Shared<T>>);

impl<T> Clone for Publisher<T> {
    fn clone(&self) -> Self {
        self.0.lock().publishers += 1;
        Self(Arc::clone(&self.0))
    }
}

impl<T> Drop for Publisher<T> {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.publishers -= 1;
        if state.publishers == 0 {
            drop(state);
            self.0.changed.notify_all();
        }
    }
}

impl<T> Publisher<T> {
    /// Changes the value in place and wakes every waiting reader. Works
    /// whether or not any reader is left.
    pub fn modify(&self, f: impl FnOnce(&mut T)) {
        f(&mut self.0.lock().value);
        self.0.changed.notify_all();
    }

    /// Replaces the value and wakes every waiting reader.
    pub fn set(&self, value: T) {
        self.modify(|v| *v = value);
    }

    /// A new reader of this watch.
    pub fn reader(&self) -> Reader<T> {
        Reader(Arc::clone(&self.0))
    }
}

/// The reading half. Readers are independent of one another.
pub struct Reader<T>(Arc<Shared<T>>);

impl<T> Clone for Reader<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<T> Reader<T> {
    /// Whether every [`Publisher`] has dropped, or `pred` holds for the
    /// value. One lock, so the two are read together.
    pub(super) fn is_closed_or(&self, pred: impl FnOnce(&T) -> bool) -> bool {
        let state = self.0.lock();
        state.publishers == 0 || pred(&state.value)
    }
}

impl<T: Clone> Reader<T> {
    /// The current value.
    pub fn get(&self) -> T {
        self.0.lock().value.clone()
    }

    /// Waits until `pred` holds for the value, for at most `timeout`. If the
    /// value already satisfies `pred`, this returns at once, even when the
    /// watch is closed.
    pub fn wait_for(&self, mut pred: impl FnMut(&T) -> bool, timeout: Duration) -> Wait<T> {
        let deadline = Deadline::after(timeout);
        let mut state = self.0.lock();
        loop {
            if pred(&state.value) {
                return Wait::Ready(state.value.clone());
            }
            if state.publishers == 0 {
                return Wait::Closed;
            }
            let remaining = deadline.remaining();
            if remaining.is_zero() {
                return Wait::TimedOut;
            }
            state = self.0.changed.wait_timeout(state, remaining).unwrap_or_else(PoisonError::into_inner).0;
        }
    }
}

/// How [`Reader::wait_for`] ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Wait<T> {
    /// The predicate held for this value.
    Ready(T),
    TimedOut,
    /// Every [`Publisher`] dropped before the predicate held.
    Closed,
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::*;
    use crate::rt::test_util::{timed, LONG, SHORT, WAKE_WITHIN};

    #[test]
    fn wait_for_is_ready_at_once_when_the_predicate_already_holds() {
        let (_publisher, reader) = watch(7);
        assert_eq!(reader.wait_for(|v| *v == 7, LONG), Wait::Ready(7));
    }

    #[test]
    fn wait_for_is_ready_on_a_closed_watch_when_the_predicate_holds() {
        let (publisher, reader) = watch(7);
        drop(publisher);
        assert_eq!(reader.wait_for(|v| *v == 7, LONG), Wait::Ready(7));
        assert_eq!(reader.wait_for(|v| *v == 8, LONG), Wait::Closed);
    }

    #[test]
    fn wait_for_times_out_no_earlier_than_asked() {
        let (_publisher, reader) = watch(0);
        let start = Instant::now();
        assert_eq!(reader.wait_for(|v| *v > 0, SHORT), Wait::TimedOut);
        assert!(start.elapsed() >= SHORT, "{:?}", start.elapsed());
        assert_eq!(reader.wait_for(|v| *v > 0, Duration::ZERO), Wait::TimedOut);
    }

    #[test]
    fn modify_from_another_thread_wakes_a_waiting_reader() {
        let (publisher, reader) = watch(0);
        let waiting = timed(move || reader.wait_for(|v| *v == 2, LONG));
        thread::sleep(SHORT);
        publisher.modify(|v| *v += 1);
        publisher.set(2);
        let (outcome, _, elapsed) = waiting.join().unwrap();
        assert_eq!(outcome, Wait::Ready(2));
        assert!(elapsed < WAKE_WITHIN, "{elapsed:?}");
        assert_eq!(publisher.reader().get(), 2);
    }

    #[test]
    fn dropping_the_last_publisher_wakes_a_waiting_reader_with_closed() {
        let (publisher, reader) = watch(0);
        let waiting = timed(move || reader.wait_for(|v| *v > 0, LONG));
        thread::sleep(SHORT);
        drop(publisher);
        let (outcome, _, elapsed) = waiting.join().unwrap();
        assert_eq!(outcome, Wait::Closed);
        assert!(elapsed < WAKE_WITHIN, "{elapsed:?}");
    }

    #[test]
    fn a_cloned_publisher_keeps_the_watch_open_until_the_last_clone_drops() {
        let (publisher, reader) = watch(0);
        let second = publisher.clone();
        drop(publisher);
        assert_eq!(reader.wait_for(|v| *v > 0, SHORT), Wait::TimedOut, "one publisher is still alive");
        let waiting = timed({
            let reader = reader.clone();
            move || reader.wait_for(|v| *v > 0, LONG)
        });
        thread::sleep(SHORT);
        second.set(1);
        assert_eq!(waiting.join().unwrap().0, Wait::Ready(1));
        drop(second);
        assert_eq!(reader.wait_for(|v| *v > 1, LONG), Wait::Closed);
    }

    #[test]
    fn a_panic_inside_modify_poisons_nothing_that_matters() {
        let (publisher, reader) = watch(1);
        let panicking = publisher.clone();
        let outcome = thread::spawn(move || panicking.modify(|_| panic!("deliberate panic inside modify"))).join();
        assert!(outcome.is_err());
        assert!(publisher.0.state.is_poisoned(), "the test must actually poison the lock");
        assert_eq!(reader.get(), 1);
        publisher.modify(|v| *v += 1);
        assert_eq!(reader.get(), 2);
        assert_eq!(reader.wait_for(|v| *v == 2, LONG), Wait::Ready(2));
    }
}
