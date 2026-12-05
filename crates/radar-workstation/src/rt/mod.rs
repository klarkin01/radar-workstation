//! The runtime boundary (`design/tokio-removal-plan.md`, M-1/M-9). `rt` is
//! the one place concurrency primitives are defined: named threads
//! ([`spawn`], [`spawn_scoped`]), the watch that carries one value to many
//! readers ([`watch`]), the shutdown signal ([`shutdown`]), and blocking on a
//! future ([`block_on`]). It depends on `std` only.
//!
//! **Boundary rule.** Concurrency primitives (threads, channels, watches,
//! shutdown, blocking on futures) are defined in `rt`. Domain modules use
//! them through `rt` and do not reach for a runtime or `std::thread`
//! directly. `http-ingest` owns its own socket I/O and its DNS helper.
//!
//! **Shutdown bounds (DEC-11).** Every blocking wait in a pipeline thread
//! observes shutdown within a bound:
//!
//! | Wait | How shutdown ends it | Bound |
//! |---|---|---|
//! | Sleep between polls, retry delay, obs gap, supervisor backoff | [`Shutdown::sleep`], a wait on the shutdown watch itself | immediate |
//! | Blocked socket read or write, TLS handshake | the client's abort handle shuts the socket down | immediate |
//! | DNS + TCP connect | not interruptible; ends at the connect deadline | ≤ `Timeouts::connect` (5 s) |
//! | Waiting on another watch (backfill settle, anchor) or a channel | [`Shutdown::wait_on`] / [`Shutdown::recv`]: waited in slices of [`SHUTDOWN_SLICE`], checking the flag between slices | ≤ 50 ms |
//! | Gridding one sweep | runs to completion; the flag is checked before the next chunk | one sweep |
//!
//! **A closed shutdown signal counts as shutdown (DEC-12).** If the
//! [`ShutdownTrigger`] is dropped without being triggered, every
//! [`Shutdown`] reports [`Shutdown::is_set`] as `true`.

use std::time::Duration;

mod block_on;
mod shutdown;
mod thread;
mod watch;

pub use block_on::block_on;
pub use shutdown::{shutdown, Shutdown, ShutdownTrigger};
pub use thread::{spawn, spawn_scoped};
pub use watch::{watch, Publisher, Reader, Wait};

/// The stack every `rt` thread gets (DEC-4). This is Rust's default, and the
/// size gridding has always run with. A smaller stack would save no RSS,
/// because untouched stack pages are never resident, and a stack overflow
/// aborts the process instead of unwinding.
pub const THREAD_STACK_BYTES: usize = 2 * 1024 * 1024;

/// How long a wait on a second condition sleeps before it checks shutdown
/// again (DEC-11). [`Shutdown::wait_on`] and [`Shutdown::recv`] use it.
pub const SHUTDOWN_SLICE: Duration = Duration::from_millis(50);

/// Timing helpers shared by the `rt` tests.
#[cfg(test)]
mod test_util {
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    /// A bound that only a real hang would break.
    pub(super) const LONG: Duration = Duration::from_secs(5);
    pub(super) const WAKE_WITHIN: Duration = Duration::from_secs(1);
    pub(super) const SHORT: Duration = Duration::from_millis(30);

    /// Runs `f` on a thread and returns its result, the moment it finished,
    /// and how long it took.
    pub(super) fn timed<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> JoinHandle<(T, Instant, Duration)> {
        thread::spawn(move || {
            let start = Instant::now();
            let out = f();
            let end = Instant::now();
            (out, end, end - start)
        })
    }
}
