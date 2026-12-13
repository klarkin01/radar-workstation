//! The shutdown signal: one [`ShutdownTrigger`] held by whoever owns the
//! pipeline, any number of [`Shutdown`] observers. Built on [`super::watch`],
//! so a dropped trigger closes the watch, which counts as shutdown (ADR-0036 §5).

use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use super::watch::{watch, Deadline, Publisher, Reader, Wait};
use super::SHUTDOWN_SLICE;

/// Creates a shutdown signal that is not yet set.
pub fn shutdown() -> (ShutdownTrigger, Shutdown) {
    let (publisher, reader) = watch(false);
    (ShutdownTrigger(publisher), Shutdown(reader))
}

/// Sets the signal. Dropping it without triggering also counts as shutdown
/// (ADR-0036 §5).
pub struct ShutdownTrigger(Publisher<bool>);

impl ShutdownTrigger {
    pub fn trigger(&self) {
        self.0.set(true);
    }

    /// Another observer of this signal.
    pub fn observer(&self) -> Shutdown {
        Shutdown(self.0.reader())
    }
}

/// Observes the signal. Every wait returns `None` on shutdown, so a driver
/// can use `?`.
#[derive(Clone)]
pub struct Shutdown(Reader<bool>);

impl Shutdown {
    /// True if the signal is set, or if the trigger was dropped (ADR-0036 §5).
    pub fn is_set(&self) -> bool {
        self.0.is_closed_or(|set| *set)
    }

    /// Sleeps for `d`. Returns `None` at once if shutdown comes first.
    pub fn sleep(&self, d: Duration) -> Option<()> {
        match self.0.wait_for(|set| *set, d) {
            Wait::TimedOut => Some(()),
            Wait::Ready(_) | Wait::Closed => None,
        }
    }

    /// Sleeps until `deadline`. Returns `None` at once if shutdown comes first.
    pub fn sleep_until(&self, deadline: Instant) -> Option<()> {
        self.sleep(deadline.saturating_duration_since(Instant::now()))
    }

    /// Waits until `pred` holds for `reader`'s value, for at most `timeout`.
    /// Returns `None` within [`SHUTDOWN_SLICE`] of shutdown.
    pub fn wait_on<T: Clone>(
        &self,
        reader: &Reader<T>,
        mut pred: impl FnMut(&T) -> bool,
        timeout: Duration,
    ) -> Option<Wait<T>> {
        self.sliced(timeout, |slice| reader.wait_for(&mut pred, slice), |w| matches!(w, Wait::TimedOut))
    }

    /// Receives from `rx`, for at most `timeout`. Returns `None` within
    /// [`SHUTDOWN_SLICE`] of shutdown.
    pub fn recv<T>(&self, rx: &Receiver<T>, timeout: Duration) -> Option<Result<T, RecvTimeoutError>> {
        self.sliced(timeout, |slice| rx.recv_timeout(slice), |r| matches!(r, Err(RecvTimeoutError::Timeout)))
    }

    /// Runs `once` in slices of at most [`SHUTDOWN_SLICE`] until it returns
    /// something other than a timeout, `timeout` passes, or shutdown is set.
    /// This is how one thread waits on two conditions without a `select!`
    /// (ADR-0036 §5). `once` gets the slice length and runs at least once, so a
    /// condition that already holds is seen even with a zero `timeout`.
    fn sliced<R>(
        &self,
        timeout: Duration,
        mut once: impl FnMut(Duration) -> R,
        timed_out: impl Fn(&R) -> bool,
    ) -> Option<R> {
        let deadline = Deadline::after(timeout);
        loop {
            if self.is_set() {
                return None;
            }
            let remaining = deadline.remaining();
            let slice = remaining.min(SHUTDOWN_SLICE);
            let outcome = once(slice);
            if !timed_out(&outcome) {
                return Some(outcome);
            }
            if slice == remaining {
                return (!self.is_set()).then_some(outcome);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;

    use super::*;
    use crate::rt::test_util::{timed, LONG, SHORT, WAKE_WITHIN};

    #[test]
    fn sleep_returns_none_promptly_when_triggered_and_some_otherwise() {
        let (trigger, shutdown) = shutdown();
        assert_eq!(shutdown.sleep(Duration::from_millis(10)), Some(()));
        assert_eq!(shutdown.sleep_until(Instant::now() + Duration::from_millis(10)), Some(()));
        let sleeping = timed({
            let shutdown = shutdown.clone();
            move || shutdown.sleep(LONG)
        });
        thread::sleep(SHORT);
        trigger.trigger();
        let (outcome, _, elapsed) = sleeping.join().unwrap();
        assert_eq!(outcome, None);
        assert!(elapsed < WAKE_WITHIN, "{elapsed:?}");
        assert_eq!(shutdown.sleep_until(Instant::now() + LONG), None);
    }

    #[test]
    fn a_dropped_trigger_counts_as_set() {
        let (trigger, shutdown) = shutdown();
        assert!(!shutdown.is_set());
        drop(trigger);
        assert!(shutdown.is_set());
        assert_eq!(shutdown.sleep(LONG), None);
        let (_publisher, reader) = watch(0);
        assert_eq!(shutdown.wait_on(&reader, |v| *v > 0, LONG), None);
    }

    #[test]
    fn trigger_sets_every_observer() {
        let (trigger, first) = shutdown();
        let second = trigger.observer();
        assert!(!first.is_set() && !second.is_set());
        trigger.trigger();
        assert!(first.is_set() && second.is_set() && first.clone().is_set());
    }

    /// Triggers shutdown while `wait` blocks on a thread, and asserts it
    /// returns `None` within 2 × [`SHUTDOWN_SLICE`] of the trigger.
    fn assert_ends_promptly_on_trigger<T: Send + std::fmt::Debug + 'static>(
        wait: impl FnOnce(Shutdown) -> Option<T> + Send + 'static,
    ) {
        let (trigger, shutdown) = shutdown();
        let waiting = timed(move || wait(shutdown));
        thread::sleep(3 * SHUTDOWN_SLICE);
        let triggered_at = Instant::now();
        trigger.trigger();
        let (outcome, ended_at, _) = waiting.join().unwrap();
        assert!(outcome.is_none(), "{outcome:?}");
        let latency = ended_at.saturating_duration_since(triggered_at);
        assert!(latency < 2 * SHUTDOWN_SLICE, "returned {latency:?} after the trigger");
    }

    #[test]
    fn wait_on_returns_none_within_two_slices_of_the_trigger() {
        let (publisher, reader) = watch(0);
        assert_ends_promptly_on_trigger(move |shutdown| shutdown.wait_on(&reader, |v| *v > 0, LONG));
        drop(publisher);
    }

    #[test]
    fn recv_returns_none_within_two_slices_of_the_trigger() {
        let (tx, rx) = mpsc::channel::<u32>();
        assert_ends_promptly_on_trigger(move |shutdown| shutdown.recv(&rx, LONG));
        drop(tx);
    }

    #[test]
    fn wait_on_passes_through_ready_timed_out_and_closed() {
        let (_trigger, shutdown) = shutdown();
        let (publisher, reader) = watch(0);
        assert_eq!(shutdown.wait_on(&reader, |v| *v == 0, Duration::ZERO), Some(Wait::Ready(0)));
        let start = Instant::now();
        let long_timeout = SHUTDOWN_SLICE + SHORT;
        assert_eq!(shutdown.wait_on(&reader, |v| *v > 0, long_timeout), Some(Wait::TimedOut));
        assert!(start.elapsed() >= long_timeout, "{:?}", start.elapsed());
        let waiting = timed({
            let (shutdown, reader) = (shutdown.clone(), reader.clone());
            move || shutdown.wait_on(&reader, |v| *v == 5, LONG)
        });
        thread::sleep(3 * SHUTDOWN_SLICE);
        publisher.set(5);
        assert_eq!(waiting.join().unwrap().0, Some(Wait::Ready(5)));
        drop(publisher);
        assert_eq!(shutdown.wait_on(&reader, |v| *v > 5, LONG), Some(Wait::Closed));
    }

    #[test]
    fn recv_passes_through_messages_timeouts_and_disconnection() {
        let (_trigger, shutdown) = shutdown();
        let (tx, rx) = mpsc::channel();
        tx.send(1).unwrap();
        assert_eq!(shutdown.recv(&rx, Duration::ZERO), Some(Ok(1)));
        let start = Instant::now();
        let long_timeout = SHUTDOWN_SLICE + SHORT;
        assert_eq!(shutdown.recv(&rx, long_timeout), Some(Err(RecvTimeoutError::Timeout)));
        assert!(start.elapsed() >= long_timeout, "{:?}", start.elapsed());
        let sender = thread::spawn(move || {
            thread::sleep(3 * SHUTDOWN_SLICE);
            tx.send(2).unwrap();
        });
        assert_eq!(shutdown.recv(&rx, LONG), Some(Ok(2)));
        sender.join().unwrap();
        assert_eq!(shutdown.recv(&rx, LONG), Some(Err(RecvTimeoutError::Disconnected)));
    }
}
