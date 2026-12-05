//! Shared unit-test helpers (`design/tokio-removal-plan.md` M-8): one way to
//! build a test `AppState`, one way to wait for a condition, and one way to
//! wait for a thread.

use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::ingest::s3_poll::{IngestStatus, StatusPublisher};
use crate::rt;
use crate::state::{AppState, RetentionPolicy};

/// A KDOX `AppState` with default retention, for tests that do not publish
/// ingest status.
pub(crate) fn app_state() -> Arc<AppState> {
    app_state_with(RetentionPolicy::default()).0
}

/// A KDOX `AppState` with `policy`, and the publisher of the ingest status
/// it reads.
pub(crate) fn app_state_with(policy: RetentionPolicy) -> (Arc<AppState>, StatusPublisher) {
    let (status, reader) = rt::watch(IngestStatus::default());
    let site = crate::sites::by_id("KDOX").expect("KDOX in bundled table");
    (Arc::new(AppState::new(site, reader, policy)), status)
}

/// How often [`wait_until`] and [`join_within`] look again.
const POLL: Duration = Duration::from_millis(5);

/// Polls `pred` until it holds; panics naming `what` after `timeout`.
pub(crate) fn wait_until(timeout: Duration, what: &str, mut pred: impl FnMut() -> bool) {
    let start = Instant::now();
    while !pred() {
        if start.elapsed() >= timeout {
            panic!("timed out after {timeout:?} waiting for: {what}");
        }
        std::thread::sleep(POLL);
    }
}

/// Joins `thread` once it has finished; panics naming `what` if it has not
/// within `timeout`, and re-raises its panic if it panicked.
pub(crate) fn join_within<T>(thread: JoinHandle<T>, timeout: Duration, what: &str) -> T {
    wait_until(timeout, what, || thread.is_finished());
    thread.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}
