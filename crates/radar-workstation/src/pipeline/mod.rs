//! The data pipeline's threads (stage-2-make-the-application-exist.md S2-W2; ADR-0036 §3,
//! §4):
//! spawns, supervises, and cleanly shuts down every unit that fetches data.
//! [`Pipeline::spawn`] is the production entry point; `spawn_from_chunks` is
//! the test seam (stage-2-make-the-application-exist.md §4.5) that skips the real `S3Poller` so the chain and
//! shutdown are exercised offline.
//!
//! **Units are threads.** Each unit runs on one named thread, supervised in
//! place ([`supervise`]):
//!
//! ```text
//! main  (winit render loop, or headless::run)
//!  ├─ rw-live       supervise { S3Poller::run(sink = Chain(Live)) }   always
//!  ├─ rw-backfill   anchor wait, then supervise { scope {             launch only, if history.backfill
//!  │                    fetch → sync_channel(32) → rw-bf-chain: Chain(Backfill) } }
//!  └─ rw-obs        supervise { obs::task::run }                       if obs.enabled, windowed only
//! ```
//!
//! Steady state is `main` plus `rw-live` (plus `rw-obs`): one poll every ~5 s,
//! one BZ2 decompression and one decode per chunk, and gridding is not a
//! throughput problem. A thread per core would cost threads per instance
//! against NFR-P-1's four simultaneous instances and *Lightweight by Design*
//! for nothing; the render loop has the main thread to itself. rayon remains
//! deferred (ADR-0005 erratum).
//!
//! **Supervision granularity.** The live unit — poll, decode, assemble,
//! grid, apply — is **one thread**: the poller hands each chunk straight to
//! the chain ([`chain::Chain`] as the poller's `ChunkSink`). A panic anywhere
//! in it unwinds the whole unit, and [`supervise`] rebuilds it from scratch,
//! with a fresh `S3Poller` and `VolumeAssembler`. "Restarting from Idle costs
//! at most one volume of continuity" (ADR-0012) holds, since the whole unit
//! re-enters `Idle` together. One thread also means a chain panic can never
//! hide behind a healthy-looking poller, and backpressure is structural: the
//! poller cannot poll again until the chain has caught up (ADR-0018 §3.5).
//!
//! **Launch backfill (ADR-0033) is a second, separately supervised unit.**
//! It has its own `S3Client` (a second connection to the same bucket —
//! `http-ingest` serializes requests on one connection, so sharing the
//! poller's would stall live polling) and its own chain, because
//! `VolumeAssembler` tracks one volume at a time and interleaving two
//! volumes' chunks would corrupt both. It keeps its fetch/grid overlap: the
//! fetcher runs on `rw-backfill` and its chain on a scoped `rw-bf-chain`,
//! joined by one bounded channel, so the next volume downloads while the
//! last one grids. The scope joins the chain thread before an attempt ends,
//! even while unwinding, and re-raises its panic, so no thread outlives its
//! attempt. The one thing that crosses between the two units is the cold
//! start's listing and anchor, handed over once through an [`AnchorSlot`].
//!
//! **Shutdown** is "set the flag, abort the handles, join", written once in
//! [`Pipeline::shutdown`]. Each network unit has one `AbortHandle` for its
//! whole life, given to every client a restart builds; aborting it ends a
//! request in flight at once (ADR-0036 §5).

mod chain;

use std::io;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use http_ingest::AbortHandle;

use crate::event::{Event, TaskKind};
use crate::ingest::backfill::{self, AnchorSlot, AnchorWait, BackfillStatus, FetchPlan};
use crate::ingest::s3_poll::{self, S3Poller, StatusPublisher};
use crate::ingest::volume_seq::VolumeSeq;
use crate::rt::{self, Shutdown, ShutdownTrigger};
use crate::sites::Site;
use crate::state::{AppState, Origin};
use chain::{run_chain, Chain};

/// fetcher → chain channel capacity, for launch backfill and the test seam.
/// A volume is ~79 chunks; 32 absorbs a burst without letting a stalled
/// consumer buffer a whole volume of raw bytes. Deliberately bounded
/// (ADR-0018 §3.5) — backpressure here is correct behavior (it delays the
/// next fetch rather than growing memory); do not "fix" it by unbounding
/// this channel.
const CHUNK_CHANNEL_CAPACITY: usize = 32;

const BACKOFF_INITIAL_SECS: u64 = 1;
const BACKOFF_CAP: Duration = Duration::from_secs(30);
/// How long a supervised unit must run cleanly before a subsequent panic is
/// treated as a fresh failure rather than a continuation of a crash loop.
const BACKOFF_RESET_AFTER_CLEAN: Duration = Duration::from_secs(5 * 60);

/// Capped exponential backoff for supervised task restarts (stage-2-make-the-application-exist.md S2-d): 1s
/// doubling to a 30s cap. `consecutive_restarts` is clamped before
/// shifting, so this never risks overflow no matter how long a process has
/// been crash-looping.
fn backoff(consecutive_restarts: u32) -> Duration {
    let doublings = consecutive_restarts.min(5); // 1 << 5 = 32s already exceeds the cap
    Duration::from_secs(BACKOFF_INITIAL_SECS << doublings).min(BACKOFF_CAP)
}

/// Restart bookkeeping for one supervised unit: how long to wait before
/// respawning, and when to forget past failures. Pure aside from the
/// `Instant` it's given — same shape as `VolumeAssembler`/`state::apply`,
/// so the reset-after-clean-running behavior is an ordinary unit test
/// rather than something that needs five real minutes to pass.
struct RestartPolicy {
    consecutive_restarts: u32,
    last_restart_at: Option<Instant>,
}

impl RestartPolicy {
    fn new() -> Self {
        Self { consecutive_restarts: 0, last_restart_at: None }
    }

    /// Called when the supervised unit panics. Returns how long to wait
    /// before respawning.
    fn on_panic(&mut self, now: Instant) -> Duration {
        if let Some(last) = self.last_restart_at {
            if now.duration_since(last) >= BACKOFF_RESET_AFTER_CLEAN {
                self.consecutive_restarts = 0;
            }
        }
        let delay = backoff(self.consecutive_restarts);
        self.consecutive_restarts += 1;
        self.last_restart_at = Some(now);
        delay
    }
}

/// Runs `attempt` under supervision, in place on the calling thread.
/// `attempt` is called fresh for every (re)start — that's what makes
/// "restart from scratch" possible, since each attempt builds brand new
/// state of its own.
///
/// A panic is reported as `TaskPanicked`, waits out a capped exponential
/// backoff (ended at once by `shutdown`), is reported as `TaskRestarted`, and
/// runs `attempt` again. A *normal* return — the unit decided to stop,
/// whether because `shutdown` fired or its consumer went away — ends
/// supervision without restarting; only a panic does. Any thread an attempt
/// starts is scoped to it (`std::thread::scope`), so none is left running
/// once this returns.
fn supervise(kind: TaskKind, state: &AppState, shutdown: &Shutdown, mut attempt: impl FnMut()) {
    let mut policy = RestartPolicy::new();
    loop {
        // `AssertUnwindSafe` is sound here: `AppState` recovers poisoned
        // locks (ADR-0018), every attempt rebuilds its own state from
        // scratch, and the only state shared across attempts — backfill's
        // `AtomicUsize` progress and the `rt` publishers — cannot be left
        // half-written, and the publishers recover poison the same way.
        match catch_unwind(AssertUnwindSafe(&mut attempt)) {
            Ok(()) => return,
            Err(_panic) => {
                state.report(Event::TaskPanicked { task: kind });
                if shutdown.is_set() {
                    return; // shutting down anyway; do not restart
                }
                let delay = policy.on_panic(Instant::now());
                state.report(Event::TaskRestarted { task: kind, after: delay });
                if shutdown.sleep(delay).is_none() {
                    return;
                }
            }
        }
    }
}

/// The live unit (`rw-live`): a fresh `S3Client` and `S3Poller` per attempt,
/// with a fresh chain as the poller's sink — see this module's doc comment
/// for why it is one thread. `status` is a clone of the one publisher `main`
/// created — see `S3Poller::new`'s doc comment for why every restart
/// publishes into the same long-lived watch rather than a fresh one.
/// `anchor_slot` is `Some` when launch backfill is on.
fn run_live(
    site_id: &'static str,
    state: &AppState,
    shutdown: &Shutdown,
    status: &StatusPublisher,
    poll_interval: Duration,
    anchor_slot: Option<&Arc<AnchorSlot>>,
    abort: &AbortHandle,
) {
    supervise(TaskKind::IngestPipeline, state, shutdown, || {
        let client = http_ingest::S3Client::new(http_ingest::Bucket::Chunks).with_abort(abort.clone());
        let mut poller = S3Poller::new(site_id, client, status.clone());
        if let Some(slot) = anchor_slot {
            poller = poller.with_anchor_slot(Arc::clone(slot));
        }
        let mut chain = Chain::new(state, Origin::Live, None);
        poller.run(state, shutdown, poll_interval, &mut chain);
    });
}

/// The launch backfill unit (`rw-backfill`, ADR-0033). Waits for the live
/// poller's cold start, picks the volumes behind its anchor, then fetches
/// them under supervision. Returns once backfill has stopped, or at once on
/// `shutdown` before the anchor arrives. `requested` is `history.frames − 1`.
fn run_backfill(
    site_id: &'static str,
    state: &AppState,
    shutdown: &Shutdown,
    status: &StatusPublisher,
    anchor: AnchorWait,
    requested: usize,
    abort: &AbortHandle,
) {
    // Live first: the poller publishes only after its first successful poll
    // has delivered the live volume's chunks.
    let Some(cold_start) = anchor.wait(shutdown) else { return };

    let targets = s3_poll::backfill_targets(&cold_start.folders, cold_start.anchor, requested);
    status.modify(|s| s.backfill = BackfillStatus::Backfilling { done: 0, of: targets.len() });
    let progress = AtomicUsize::new(0);

    supervise(TaskKind::Backfill, state, shutdown, || {
        run_backfill_attempt(site_id, state, shutdown, status, &targets, requested, &progress, abort);
    });
}

/// One supervised backfill attempt: a fresh `S3Client` (the second
/// connection) and a fresh chain on its own scoped thread, fetching from
/// `progress` onwards. Reports the stop once, after the chain has drained,
/// so the event and the `Complete` status follow the last volume into the
/// ring; a chain panic, re-raised by the scope, skips both.
#[allow(clippy::too_many_arguments)]
fn run_backfill_attempt(
    site_id: &'static str,
    state: &AppState,
    shutdown: &Shutdown,
    status: &StatusPublisher,
    targets: &[VolumeSeq],
    requested: usize,
    progress: &AtomicUsize,
    abort: &AbortHandle,
) {
    let mut client = http_ingest::S3Client::new(http_ingest::Bucket::Chunks).with_abort(abort.clone());
    let (chunk_tx, chunk_rx) = mpsc::sync_channel(CHUNK_CHANNEL_CAPACITY);
    let (closed, closed_reader) = rt::watch(0usize);
    let plan = FetchPlan {
        site_id,
        targets,
        requested,
        progress,
        retry_delay: backfill::RETRY_DELAY,
        settle_timeout: backfill::SETTLE_TIMEOUT,
    };

    let reason = thread::scope(|scope| {
        let chain = Chain::new(state, Origin::Backfill, Some(closed));
        // A thread that cannot be spawned panics the attempt on purpose, so
        // `supervise` retries it with backoff rather than backfill silently
        // stopping.
        if let Err(e) = rt::spawn_scoped(scope, "rw-bf-chain", move || run_chain(chunk_rx, chain, shutdown)) {
            panic!("could not start the backfill chain thread: {e}");
        }
        backfill::fetch(&mut client, plan, chunk_tx, closed_reader, state, status, shutdown)
    });

    state.report(Event::BackfillFinished { fetched: progress.load(Ordering::SeqCst), requested, reason });
    status.modify(|s| s.backfill = BackfillStatus::Complete);
}

/// Owns the running pipeline's threads and the means to stop them: the live
/// unit, plus the launch backfill unit when it is on (ADR-0033), and the
/// surface-observation unit when it is on (ADR-0035,
/// [`Pipeline::spawn_obs`]).
pub struct Pipeline {
    threads: Vec<JoinHandle<()>>,
    trigger: ShutdownTrigger,
    /// One per network unit, aborted at shutdown (ADR-0036 §5).
    aborts: Vec<AbortHandle>,
}

impl Pipeline {
    fn new() -> (Self, Shutdown) {
        let (trigger, shutdown) = rt::shutdown();
        (Self { threads: Vec::new(), trigger, aborts: Vec::new() }, shutdown)
    }

    /// A new abort handle for one network unit, aborted by
    /// [`Self::shutdown`].
    fn abort_handle(&mut self) -> AbortHandle {
        let handle = AbortHandle::new();
        self.aborts.push(handle.clone());
        handle
    }

    /// Production entry point: polls `site`'s real-time chunk stream,
    /// assembles volumes, and applies them into `state`, indefinitely,
    /// restarting the live unit with backoff if any part of it panics.
    /// `status` publishes into the watch whose reader the caller already
    /// gave to `state`'s `AppState::new` (FR-DA-5) — passed in rather than
    /// created here so that watch outlives every individual `S3Poller` a
    /// restart creates. `poll_interval` is `Config::poll_interval` (stage-2-make-the-application-exist.md S2-W4,
    /// FR-DA-2) — already clamped to `[config::POLL_INTERVAL_MIN,
    /// config::POLL_INTERVAL_MAX]` by the caller; this function does not
    /// re-validate it.
    ///
    /// `backfill_volumes` is how many volumes behind the live one launch
    /// backfill fetches (ADR-0033) — `history.frames − 1`, or 0 when
    /// `history.backfill = false`. 0 spawns no backfill thread and opens no
    /// second connection.
    ///
    /// Fails only if a thread cannot be spawned; anything already started is
    /// then stopped (see `Drop`).
    pub fn spawn(
        site: &'static Site,
        state: Arc<AppState>,
        status: StatusPublisher,
        poll_interval: Duration,
        backfill_volumes: usize,
    ) -> io::Result<Self> {
        let (mut pipeline, shutdown) = Self::new();
        let site_id = site.id;

        let anchor_slot = if backfill_volumes > 0 {
            let (slot, anchor) = AnchorSlot::new();
            let abort = pipeline.abort_handle();
            let (state, shutdown, status) = (Arc::clone(&state), shutdown.clone(), status.clone());
            pipeline.threads.push(rt::spawn("rw-backfill", move || {
                run_backfill(site_id, &state, &shutdown, &status, anchor, backfill_volumes, &abort);
            })?);
            Some(slot)
        } else {
            None
        };

        let abort = pipeline.abort_handle();
        pipeline.threads.push(rt::spawn("rw-live", move || {
            run_live(site_id, &state, &shutdown, &status, poll_interval, anchor_slot.as_ref(), &abort);
        })?);

        Ok(pipeline)
    }

    /// Adds the surface-observation unit (ADR-0035, `rw-obs`), supervised on
    /// its own (`TaskKind::Obs`) and stopped by the same shutdown signal as
    /// everything else. `main` calls this only on the windowed path and only
    /// when `obs.enabled` is set (ADR-0035 §2):
    /// otherwise no `AwcClient` is ever built and no connection to
    /// `aviationweather.gov` is ever opened. Each attempt gets a fresh
    /// client and reloads the station table.
    pub fn spawn_obs(&mut self, cfg: crate::obs::task::TaskConfig, state: Arc<AppState>) -> io::Result<()> {
        let shutdown = self.trigger.observer();
        let abort = self.abort_handle();
        self.threads.push(rt::spawn("rw-obs", move || {
            supervise(TaskKind::Obs, &state, &shutdown, || {
                let client = http_ingest::AwcClient::new().with_abort(abort.clone());
                crate::obs::task::run(client, cfg.clone(), &state, &shutdown);
            });
        })?);
        Ok(())
    }

    /// Test seam (stage-2-make-the-application-exist.md §4.5): skips `S3Poller` entirely, feeding chunks from
    /// `rx` (which the caller retains the paired sender for) directly into a
    /// live chain, and — when `backfill_rx` is `Some` — chunks from it into
    /// a second, backfill-origin chain (ADR-0033), skipping the backfill
    /// fetcher the same way. One `rw-chain` thread each. Not wrapped in
    /// `supervise`, because each `Receiver` is a single-use resource: it
    /// cannot be recreated after a panic drops it. Panic-survival is
    /// exercised generically instead, against `supervise` directly with a
    /// synthetic repeatable attempt — see `tests::` below.
    #[cfg(test)]
    fn spawn_from_chunks(
        rx: mpsc::Receiver<crate::ingest::ChunkEnvelope>,
        backfill_rx: Option<mpsc::Receiver<crate::ingest::ChunkEnvelope>>,
        state: Arc<AppState>,
    ) -> Self {
        let (mut pipeline, shutdown) = Self::new();
        let sources = std::iter::once((rx, Origin::Live)).chain(backfill_rx.map(|rx| (rx, Origin::Backfill)));
        for (rx, origin) in sources {
            let (state, shutdown) = (Arc::clone(&state), shutdown.clone());
            let thread = rt::spawn("rw-chain", move || run_chain(rx, Chain::new(&state, origin, None), &shutdown));
            pipeline.threads.push(thread.expect("chain thread"));
        }
        pipeline
    }

    /// Signals shutdown, aborts every request in flight, then joins every
    /// thread. Safe to call even if the pipeline already exited on its own —
    /// triggering a signal nobody observes any more is a no-op, and joining
    /// an already-finished thread returns immediately.
    pub fn shutdown(mut self) {
        self.stop();
        for thread in std::mem::take(&mut self.threads) {
            // `supervise` catches every panic, so an `Err` here cannot carry
            // one worth re-raising.
            let _ = thread.join();
        }
    }

    fn stop(&self) {
        self.trigger.trigger();
        for abort in &self.aborts {
            abort.abort();
        }
    }
}

/// A pipeline dropped without [`Pipeline::shutdown`] (an early return)
/// still stops: no request is left blocked and no unit keeps running. It
/// does not wait for the threads.
impl Drop for Pipeline {
    fn drop(&mut self) {
        if !self.threads.is_empty() {
            self.stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU32;

    use super::*;
    use crate::ingest::ChunkEnvelope;
    use crate::test_support::{app_state as test_app_state, join_within, wait_until};

    #[test]
    fn backoff_doubles_up_to_the_cap() {
        assert_eq!(backoff(0), Duration::from_secs(1));
        assert_eq!(backoff(1), Duration::from_secs(2));
        assert_eq!(backoff(2), Duration::from_secs(4));
        assert_eq!(backoff(3), Duration::from_secs(8));
        assert_eq!(backoff(4), Duration::from_secs(16));
        assert_eq!(backoff(5), Duration::from_secs(30));
        assert_eq!(backoff(6), Duration::from_secs(30));
        assert_eq!(backoff(1_000_000), Duration::from_secs(30), "must never overflow, however large the streak");
    }

    #[test]
    fn restart_policy_resets_after_a_clean_running_period() {
        let mut policy = RestartPolicy::new();
        let t0 = Instant::now();

        assert_eq!(policy.on_panic(t0), Duration::from_secs(1));
        assert_eq!(policy.on_panic(t0 + Duration::from_secs(1)), Duration::from_secs(2));
        assert_eq!(policy.on_panic(t0 + Duration::from_secs(2)), Duration::from_secs(4));

        let long_after = t0 + Duration::from_secs(2) + BACKOFF_RESET_AFTER_CLEAN;
        assert_eq!(policy.on_panic(long_after), Duration::from_secs(1), "streak must reset after a clean period");
    }

    /// stage-2-make-the-application-exist.md S2-d: an injected panic is caught, surfaced as typed
    /// `TaskPanicked`/`TaskRestarted` events, and the supervised unit
    /// restarts with backoff rather than taking the process down. Exercises
    /// `supervise` directly with a synthetic repeatable attempt —
    /// `spawn_from_chunks`'s real channel wiring can't survive a panic
    /// (see its doc comment), so this is the seam that actually tests
    /// restart-through-panic. Real backoff delays (1s, 2s) elapse for real
    /// — deliberately, since this is exactly the timing behavior under
    /// test.
    #[test]
    fn supervise_restarts_after_panics_and_reports_typed_events() {
        let state = test_app_state();
        let (_trigger, shutdown) = rt::shutdown();
        let attempts = AtomicU32::new(0);

        supervise(TaskKind::IngestPipeline, &state, &shutdown, || {
            let n = attempts.fetch_add(1, Ordering::SeqCst);
            if n < 2 {
                panic!("synthetic panic on attempt {n}");
            }
            // Third attempt returns normally; supervise stops here.
        });

        assert_eq!(attempts.load(Ordering::SeqCst), 3, "must retry indefinitely, not give up after one failure");
        assert_eq!(state.event_log_len(), 4, "2 panics x (TaskPanicked + TaskRestarted) = 4 events");
    }

    #[test]
    fn supervise_does_not_restart_after_a_clean_exit() {
        let state = test_app_state();
        let (_trigger, shutdown) = rt::shutdown();
        let attempts = AtomicU32::new(0);

        supervise(TaskKind::IngestPipeline, &state, &shutdown, || {
            attempts.fetch_add(1, Ordering::SeqCst);
        });

        assert_eq!(attempts.load(Ordering::SeqCst), 1, "a normal return must not trigger a restart");
        assert_eq!(state.event_log_len(), 0);
    }

    /// Runs `Pipeline::shutdown` on a thread and waits for it within `within`.
    fn shutdown_within(pipeline: Pipeline, within: Duration, what: &str) {
        join_within(thread::spawn(move || pipeline.shutdown()), within, what);
    }

    /// stage-2-make-the-application-exist.md §4.2: spawn with an injected chunk source, assert the handle joins
    /// within a short timeout, assert shutdown is safe even after the
    /// pipeline already exited on its own.
    #[test]
    fn spawn_from_chunks_joins_promptly_on_shutdown() {
        let (chunk_tx, chunk_rx) = mpsc::sync_channel::<ChunkEnvelope>(CHUNK_CHANNEL_CAPACITY);
        let pipeline = Pipeline::spawn_from_chunks(chunk_rx, None, test_app_state());
        drop(chunk_tx); // nothing to feed; the pipeline should still shut down cleanly

        shutdown_within(pipeline, Duration::from_secs(5), "shutdown must complete promptly, not hang");
    }

    #[test]
    fn spawn_from_chunks_shutdown_is_safe_after_the_pipeline_already_exited() {
        let (chunk_tx, chunk_rx) = mpsc::sync_channel::<ChunkEnvelope>(CHUNK_CHANNEL_CAPACITY);
        let pipeline = Pipeline::spawn_from_chunks(chunk_rx, None, test_app_state());
        // Closing the sender disconnects the chain's receiver, ending the
        // pipeline on its own before shutdown() is ever called.
        drop(chunk_tx);
        thread::sleep(Duration::from_millis(50));

        shutdown_within(pipeline, Duration::from_secs(5), "shutdown on an already-exited pipeline must not hang or panic");
    }

    // --- launch backfill through the test seam (ADR-0033) ---

    const START_OF_VOLUME: &[u8] = include_bytes!("../../../nexrad-decoder/tests/fixtures/kdox_vcp35_start_of_volume.bin");
    const END_OF_VOLUME: &[u8] = include_bytes!("../../../nexrad-decoder/tests/fixtures/kdox_vcp35_end_of_volume.bin");
    const LIVE_SCAN_MS: u32 = 64_800_000;
    const VOLUME_MS: u32 = 300_000;

    /// A fixture Message 31 restamped with `scan_time_ms` — the collection
    /// time sits after the 12-byte CTM header, the 16-byte message header
    /// and the 4-byte radar id (`docs/architecture/nexrad-binary-format.md`).
    /// The first radial's time is what makes a `VolumeId`, so restamping
    /// turns one fixture into as many distinct volumes as a test needs.
    fn stamped(message: &[u8], scan_time_ms: u32) -> Vec<u8> {
        let mut m = message.to_vec();
        m[32..36].copy_from_slice(&scan_time_ms.to_be_bytes());
        m
    }

    /// One whole (tiny) volume as a single real `-E` chunk: a negative
    /// length prefix, then a BZh9 block of the start-of-volume radial
    /// (elevation 1) and the end-of-volume radial (elevation 16). Decodes
    /// through the production `chunk`/decoder/assembly path into two
    /// gridded sweeps and a closed volume.
    fn whole_volume_chunk(scan_time_ms: u32) -> ChunkEnvelope {
        use std::io::Write as _;
        let mut stream = stamped(START_OF_VOLUME, scan_time_ms);
        stream.extend(stamped(END_OF_VOLUME, scan_time_ms));
        let mut encoder = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::best());
        encoder.write_all(&stream).unwrap();
        let compressed = encoder.finish().unwrap();
        let mut raw = (-(compressed.len() as i32)).to_be_bytes().to_vec();
        raw.extend(compressed);
        ChunkEnvelope { kind: crate::chunk::ChunkKind::End, raw_bytes: bytes::Bytes::from(raw) }
    }

    fn wait_for_frames(state: &AppState, n: usize) -> crate::state::StateSnapshot {
        wait_until(Duration::from_secs(10), &format!("{n} frame(s) in the ring"), || state.snapshot().frames.len() >= n);
        state.snapshot()
    }

    fn scan_times(snapshot: &crate::state::StateSnapshot) -> Vec<u32> {
        snapshot.frames.iter().map(|f| f.volume.scan_time_ms).collect()
    }

    #[test]
    fn backfilled_volumes_land_behind_the_live_head_in_volume_order() {
        let state = test_app_state();
        let (live_tx, live_rx) = mpsc::sync_channel(CHUNK_CHANNEL_CAPACITY);
        let (backfill_tx, backfill_rx) = mpsc::sync_channel(CHUNK_CHANNEL_CAPACITY);
        let pipeline = Pipeline::spawn_from_chunks(live_rx, Some(backfill_rx), Arc::clone(&state));

        live_tx.send(whole_volume_chunk(LIVE_SCAN_MS)).unwrap();
        wait_for_frames(&state, 1);
        // Newest first, as `backfill::fetch` sends them.
        backfill_tx.send(whole_volume_chunk(LIVE_SCAN_MS - VOLUME_MS)).unwrap();
        backfill_tx.send(whole_volume_chunk(LIVE_SCAN_MS - 2 * VOLUME_MS)).unwrap();
        let snapshot = wait_for_frames(&state, 3);
        pipeline.shutdown();

        assert_eq!(
            scan_times(&snapshot),
            vec![LIVE_SCAN_MS - 2 * VOLUME_MS, LIVE_SCAN_MS - VOLUME_MS, LIVE_SCAN_MS],
            "three frames, oldest first"
        );
        assert!(
            snapshot.sweeps.iter().all(|s| s.volume.scan_time_ms == LIVE_SCAN_MS),
            "the live view still comes from the live head"
        );
    }

    #[test]
    fn shutting_down_mid_backfill_leaves_a_consistent_ring() {
        let state = test_app_state();
        let (live_tx, live_rx) = mpsc::sync_channel(CHUNK_CHANNEL_CAPACITY);
        let (backfill_tx, backfill_rx) = mpsc::sync_channel(CHUNK_CHANNEL_CAPACITY);
        let pipeline = Pipeline::spawn_from_chunks(live_rx, Some(backfill_rx), Arc::clone(&state));

        live_tx.send(whole_volume_chunk(LIVE_SCAN_MS)).unwrap();
        wait_for_frames(&state, 1);
        for k in 1..=4 {
            backfill_tx.send(whole_volume_chunk(LIVE_SCAN_MS - k * VOLUME_MS)).unwrap();
        }
        shutdown_within(pipeline, Duration::from_secs(5), "shutdown must not wait for backfill to finish");

        let times = scan_times(&state.snapshot());
        assert_eq!(times.last(), Some(&LIVE_SCAN_MS), "the live head is still the head");
        assert!(times.windows(2).all(|w| w[0] < w[1]), "strictly oldest → newest, whatever landed: {times:?}");
        assert!(times.len() <= 5);
    }
}
