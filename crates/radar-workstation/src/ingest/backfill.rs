//! Launch backfill (ADR-0033, Stage 6a Part D1): fills the history ring
//! with the volumes behind the live one, so the loop is populated at launch
//! instead of after 40–60 minutes of watching.
//!
//! This module is the fetch side: the anchor hand-off from the live poller,
//! the per-volume fetch loop and its stop conditions, and the status it
//! publishes. Each chunk of an admitted volume goes to the chain as soon as
//! it is fetched (`fetch`). Assembly, compute and the applier are the same
//! code live data runs through (`pipeline::chain`); only the ring insert
//! knows a volume came from here (`state::Origin::Backfill`). `pipeline`
//! owns the threads and their supervision.
//!
//! **A second connection.** Backfill runs on its own `S3Client`, to the same
//! bucket as the live poller (`unidata-nexrad-level2-chunks`). `http-ingest`
//! sends one request at a time on one connection (ADR-0014), so sharing the
//! poller's client would hold live polling behind a whole volume of backfill
//! fetches. The connection exists only while backfill runs, and is disclosed
//! in ADR-0033 and `QUICK-START.md`; `history.backfill = false` removes it.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::Arc;
use std::time::Duration;

use crate::rt::{self, Shutdown, Wait};
use crate::state::AppState;

use super::s3_poll::{self, IngestErrorKind, PollError, StatusPublisher};
use super::store::ChunkStore;
use super::volume_seq::VolumeSeq;
use super::ChunkEnvelope;

/// Attempts per request (a volume's listing, or one chunk) before backfill
/// gives up on the network. A retry repeats only the request that failed, so
/// it never feeds a chunk twice. `http-ingest` already retries once at the
/// connection layer (ADR-0014).
const FETCH_ATTEMPTS: u32 = 3;
/// Production [`FetchPlan::retry_delay`].
pub const RETRY_DELAY: Duration = Duration::from_secs(2);
/// How long the fetcher waits for the volume it last sent to close in the
/// ring before asking the ring for room anyway. A volume grids in a few
/// seconds; one that never closes (its `-E` chunk expired or was never
/// written) stays open until the next volume's chunks supersede it, so this
/// bounds the wait rather than deadlocking on it. Production
/// [`FetchPlan::settle_timeout`].
pub const SETTLE_TIMEOUT: Duration = Duration::from_secs(30);

/// What the live poller's cold start hands to backfill: the volume-folder
/// listing it already made (so the bucket is listed once, not twice) and
/// the volume it anchored on.
#[derive(Debug, Clone)]
pub struct ColdStart {
    pub folders: Vec<VolumeSeq>,
    pub anchor: VolumeSeq,
}

/// A one-shot hand-off of the [`ColdStart`], shared by every `S3Poller` a
/// supervised restart builds. The first poller to finish a cold start
/// publishes; any later one (after a restart) finds the slot already full and
/// does nothing, so a panic in the ingest pipeline never starts a second
/// backfill (DEC-10).
pub struct AnchorSlot(rt::Publisher<Option<ColdStart>>);

impl AnchorSlot {
    pub fn new() -> (Arc<Self>, AnchorWait) {
        let (publisher, reader) = rt::watch(None);
        (Arc::new(Self(publisher)), AnchorWait(reader))
    }

    pub fn publish(&self, cold_start: ColdStart) {
        self.0.modify(|slot| {
            if slot.is_none() {
                *slot = Some(cold_start);
            }
        });
    }
}

/// Backfill's end of the [`AnchorSlot`].
pub struct AnchorWait(rt::Reader<Option<ColdStart>>);

impl AnchorWait {
    /// The first published cold start. `None` on shutdown, or once every
    /// `AnchorSlot` has dropped without publishing. No timeout of its own:
    /// the live poller publishes after its first successful poll, however
    /// long that takes, and shutdown ends the wait within
    /// [`rt::SHUTDOWN_SLICE`].
    pub fn wait(self, shutdown: &Shutdown) -> Option<ColdStart> {
        match shutdown.wait_on(&self.0, Option::is_some, Duration::MAX)? {
            Wait::Ready(cold_start) => cold_start,
            Wait::Closed | Wait::TimedOut => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn try_get(&self) -> Option<ColdStart> {
        self.0.get()
    }
}

/// Backfill's progress, as `IngestStatus::backfill` (ADR-0033). The status
/// bar shows "Backfill k/N" while `Backfilling`, so the operator can always
/// see why the loop is growing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackfillStatus {
    /// `history.backfill = false`, retention disabled, or not started yet.
    #[default]
    Off,
    /// `done` of `of` volumes fetched and handed to assembly.
    Backfilling { done: usize, of: usize },
    /// Stopped, for whichever reason `Event::BackfillFinished` gave.
    Complete,
}

/// Why backfill stopped — reported once, as `Event::BackfillFinished`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackfillStop {
    /// Every requested volume was fetched.
    Complete,
    /// The listing held fewer volumes behind the anchor than requested
    /// (the bucket's ~48 h retention, or a fresh site); all of them were
    /// fetched.
    ListingExhausted,
    /// The history ring had no room behind its head before the next volume
    /// (`history.frames` or `history.budget_mb` reached).
    HistoryFull,
    /// A request failed [`FETCH_ATTEMPTS`] times.
    Failed(IngestErrorKind),
    Shutdown,
}

impl std::fmt::Display for BackfillStop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Complete => write!(f, "complete"),
            Self::ListingExhausted => write!(f, "no older volumes in the bucket"),
            Self::HistoryFull => write!(f, "history is full (history.frames / history.budget_mb)"),
            Self::Failed(kind) => write!(f, "fetch failed ({kind:?})"),
            Self::Shutdown => write!(f, "shut down"),
        }
    }
}

/// What one backfill run needs, borrowed for the length of [`fetch`].
pub struct FetchPlan<'a> {
    pub site_id: &'a str,
    /// Newest first, from `s3_poll::backfill_targets`.
    pub targets: &'a [VolumeSeq],
    /// How many volumes were asked for (`history.frames − 1`), to tell
    /// `Complete` from `ListingExhausted`.
    pub requested: usize,
    /// Targets already fetched. Shared across supervised restarts, so a
    /// restart resumes at the volume that was in flight instead of starting
    /// over.
    pub progress: &'a AtomicUsize,
    /// Wait between attempts at one request ([`RETRY_DELAY`] in production).
    pub retry_delay: Duration,
    /// Longest wait for the last sent volume to close ([`SETTLE_TIMEOUT`] in
    /// production).
    pub settle_timeout: Duration,
}

/// Fetches `plan.targets` one volume at a time, newest first, and sends each
/// volume's chunks to `tx` in key order, each as soon as it is fetched
/// (`design/first-render-latency-plan.md` DEC-2). Newest first means a
/// backfill that stops early has still filled the most recent part of the
/// loop.
///
/// A volume is *admitted* (sent) only once the ring reflects the volume sent
/// before it, and then only if the ring still has room behind its head.
/// `volumes_closed` counts the `VolumeClosed` updates the backfill applier
/// has applied, and the fetcher waits for it to catch up. Without that wait
/// the room answer trails by everything still buffered in the chain —
/// measured at about two volumes — and backfill grids volumes the next
/// `trim` evicts. The next volume's chunks are fetched while the previous
/// one settles, and held until it is admitted (DEC-4): the fetcher checks
/// without blocking after each chunk, and blocks (up to
/// `plan.settle_timeout`) only once the whole volume is in hand. A volume
/// that is never admitted (ring full) drops what it held. The first volume
/// has nothing to wait for, so it streams from its first chunk.
///
/// A failed request retries that request alone, so a volume is never fed
/// twice. A chunk that fails every attempt stops backfill with `Failed`, and
/// whatever of its volume was already sent stays in history as an incomplete
/// frame (DEC-5).
///
/// Returns why it stopped. Drops `tx` on return, which drains and ends the
/// backfill chain behind it. A request in flight at shutdown is ended by the
/// client's abort handle; its error is not a fetch failure (DEC-13).
pub(crate) fn fetch<S: ChunkStore>(
    store: &mut S,
    plan: FetchPlan<'_>,
    tx: SyncSender<ChunkEnvelope>,
    volumes_closed: rt::Reader<usize>,
    app_state: &AppState,
    status: &StatusPublisher,
    shutdown: &Shutdown,
) -> BackfillStop {
    let (of, requested) = (plan.targets.len(), plan.requested);
    match fetch_targets(store, plan, &tx, &volumes_closed, app_state, status, shutdown) {
        Err(stop) => stop,
        Ok(()) if of >= requested => BackfillStop::Complete,
        Ok(()) => BackfillStop::ListingExhausted,
    }
}

/// [`fetch`]'s loop: `Ok` once every target has been sent, the stop reason
/// otherwise.
fn fetch_targets<S: ChunkStore>(
    store: &mut S,
    plan: FetchPlan<'_>,
    tx: &SyncSender<ChunkEnvelope>,
    volumes_closed: &rt::Reader<usize>,
    app_state: &AppState,
    status: &StatusPublisher,
    shutdown: &Shutdown,
) -> Result<(), BackfillStop> {
    let of = plan.targets.len();
    let mut sent = 0usize;
    loop {
        let done = plan.progress.load(Ordering::SeqCst);
        let Some(&target) = plan.targets.get(done) else { return Ok(()) };
        if shutdown.is_set() {
            return Err(BackfillStop::Shutdown);
        }
        if !app_state.backfill_has_room() {
            return Err(BackfillStop::HistoryFull);
        }

        let prefix = format!("{}/{target}/", plan.site_id);
        let (keys, _pages) = with_retry(plan.retry_delay, shutdown, || s3_poll::list_all_keys_after(store, &prefix, None))?;

        let mut admitted = false;
        let mut held = Vec::new();
        for key in &keys {
            let Some(envelope) = with_retry(plan.retry_delay, shutdown, || s3_poll::fetch_key(store, app_state, key))? else {
                continue;
            };
            if !admitted && volumes_closed.get() >= sent {
                admit(app_state, tx, &mut held)?;
                admitted = true;
                sent += 1;
            }
            if admitted {
                send(tx, envelope)?;
            } else {
                held.push(envelope);
            }
        }
        if !admitted {
            // A timeout counts as settled. `Closed` means the chain has
            // gone, which only happens at shutdown or when it panicked; the
            // scope that runs it re-raises the panic.
            match shutdown.wait_on(volumes_closed, |n| *n >= sent, plan.settle_timeout) {
                Some(Wait::Ready(_) | Wait::TimedOut) => {}
                None | Some(Wait::Closed) => return Err(BackfillStop::Shutdown),
            }
            if !held.is_empty() {
                sent += 1;
            }
            admit(app_state, tx, &mut held)?;
        }

        plan.progress.store(done + 1, Ordering::SeqCst);
        status.modify(|s| s.backfill = BackfillStatus::Backfilling { done: done + 1, of });
    }
}

/// Admits a volume: if the ring has room behind its head, sends what the
/// volume held, in order. `HistoryFull` otherwise, and the held chunks are
/// dropped with the volume.
fn admit(app_state: &AppState, tx: &SyncSender<ChunkEnvelope>, held: &mut Vec<ChunkEnvelope>) -> Result<(), BackfillStop> {
    if !app_state.backfill_has_room() {
        return Err(BackfillStop::HistoryFull);
    }
    held.drain(..).try_for_each(|envelope| send(tx, envelope))
}

/// `Shutdown` if the chain has gone.
fn send(tx: &SyncSender<ChunkEnvelope>, envelope: ChunkEnvelope) -> Result<(), BackfillStop> {
    tx.send(envelope).map_err(|_| BackfillStop::Shutdown)
}

/// One request, tried up to [`FETCH_ATTEMPTS`] times, `retry_delay` apart.
/// On final failure `Failed`; `Shutdown` if shutdown ends it.
fn with_retry<T>(
    retry_delay: Duration,
    shutdown: &Shutdown,
    mut request: impl FnMut() -> Result<T, PollError>,
) -> Result<T, BackfillStop> {
    let mut attempt = 1;
    loop {
        match request() {
            Ok(value) => return Ok(value),
            Err(_) if shutdown.is_set() => return Err(BackfillStop::Shutdown),
            Err(e) if attempt >= FETCH_ATTEMPTS => return Err(BackfillStop::Failed(IngestErrorKind::from(&e))),
            Err(_) => attempt += 1,
        }
        shutdown.sleep(retry_delay).ok_or(BackfillStop::Shutdown)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seq(n: u64) -> VolumeSeq {
        VolumeSeq::new(n).unwrap()
    }

    #[test]
    fn the_anchor_slot_publishes_once() {
        let (slot, wait) = AnchorSlot::new();
        slot.publish(ColdStart { folders: vec![seq(5)], anchor: seq(5) });
        slot.publish(ColdStart { folders: vec![seq(6)], anchor: seq(6) });
        let first = wait.try_get().expect("the first cold start is handed off");
        assert_eq!(first.anchor, seq(5), "a restarted poller's cold start must not replace it");
    }

    #[test]
    fn publishing_after_backfill_stopped_is_harmless() {
        let (slot, wait) = AnchorSlot::new();
        drop(wait);
        slot.publish(ColdStart { folders: Vec::new(), anchor: VolumeSeq::MIN });
    }

    // --- offline driver tests (design/tokio-removal-plan.md M-7) ---

    use std::time::Instant;

    use crate::assembly::VolumeId;
    use crate::compute::StateUpdate;
    use crate::ingest::fake_store::{Driver, FakeBucket};
    use crate::ingest::s3_poll::IngestStatus;
    use crate::state::{Origin, RetentionPolicy};
    use crate::test_support::app_state_with;

    const SITE: &str = "KDOX";
    const LIVE_SCAN_MS: u32 = 64_800_000;
    const VOLUME_MS: u32 = 300_000;

    fn volume(scan_time_ms: u32) -> VolumeId {
        VolumeId { julian_date: 20_000, scan_time_ms }
    }

    /// One sweep with no grids: enough to give `volume` a frame in the ring.
    fn sweep(scan_time_ms: u32) -> StateUpdate {
        StateUpdate::SweepGridded {
            elevation_number: 1,
            elevation_deg: 0.5,
            cut_deg: 0.5,
            volume: volume(scan_time_ms),
            vcp_number: 35,
            grids: Vec::new(),
        }
    }

    struct Setup {
        targets: Vec<u64>,
        requested: usize,
        progress: usize,
        policy: RetentionPolicy,
        retry_delay: Duration,
        settle_timeout: Duration,
    }

    impl Setup {
        fn new(targets: &[u64]) -> Self {
            Self {
                targets: targets.to_vec(),
                requested: targets.len(),
                progress: 0,
                policy: RetentionPolicy::default(),
                retry_delay: Duration::from_millis(20),
                settle_timeout: Duration::from_secs(30),
            }
        }
    }

    /// `fetch` running as `run_backfill_attempt` runs it, with the test as
    /// the backfill chain: it takes the chunks, and [`Self::close_volume`]
    /// stands in for the applier closing one.
    struct Backfill {
        driver: Driver<BackfillStop>,
        state: Arc<AppState>,
        closed: rt::Publisher<usize>,
        progress: Arc<AtomicUsize>,
    }

    impl Backfill {
        fn start(bucket: &FakeBucket, setup: Setup) -> Self {
            let (state, status) = app_state_with(setup.policy);
            state.apply_event(sweep(LIVE_SCAN_MS), Instant::now()); // the live head
            let (closed, closed_reader) = rt::watch(0usize);
            let progress = Arc::new(AtomicUsize::new(setup.progress));
            let (bucket, fetch_state, fetch_progress) = (bucket.clone(), Arc::clone(&state), Arc::clone(&progress));
            let driver = Driver::start(32, move |tx, shutdown, abort| {
                let mut store = bucket.with_abort(abort);
                let targets: Vec<VolumeSeq> = setup.targets.iter().map(|&n| seq(n)).collect();
                let plan = FetchPlan {
                    site_id: SITE,
                    targets: &targets,
                    requested: setup.requested,
                    progress: &fetch_progress,
                    retry_delay: setup.retry_delay,
                    settle_timeout: setup.settle_timeout,
                };
                fetch(&mut store, plan, tx, closed_reader, &fetch_state, &status, &shutdown)
            });
            Self { driver, state, closed, progress }
        }

        /// What the applier does when the next backfilled volume closes: a
        /// frame behind the head, then the closed-volume count.
        fn close_volume(&self) {
            let k = self.state.snapshot().frames.len() as u32;
            self.state.apply_event_from(sweep(LIVE_SCAN_MS - k * VOLUME_MS), Instant::now(), Origin::Backfill);
            self.closed.modify(|n| *n += 1);
        }

        /// Waits for `fetch` to return: why it stopped, and the status it
        /// left behind. Read after the join, since `fetch` publishes its
        /// progress after its last send.
        fn join(self) -> (BackfillStop, IngestStatus) {
            let (stop, _) = self.driver.join();
            (stop, self.state.snapshot().ingest)
        }
    }

    fn put(bucket: &FakeBucket, seqs: &[u64]) -> Vec<Vec<String>> {
        seqs.iter().map(|&n| bucket.put_volume(SITE, n, "SIE")).collect()
    }

    #[test]
    fn volumes_are_fetched_newest_first_and_each_volume_in_key_order() {
        let bucket = FakeBucket::default();
        let keys = put(&bucket, &[10, 11, 12]);
        let mut b = Backfill::start(&bucket, Setup::new(&[12, 11, 10]));
        for volume in keys.iter().rev() {
            assert_eq!(&b.driver.take(3), volume);
            b.close_volume();
        }
        let (stop, status) = b.join();
        assert_eq!(stop, BackfillStop::Complete);
        assert_eq!(status.backfill, BackfillStatus::Backfilling { done: 3, of: 3 });
    }

    #[test]
    fn the_next_volume_is_held_until_the_last_one_closes() {
        let bucket = FakeBucket::default();
        let keys = put(&bucket, &[11, 12]);
        let mut b = Backfill::start(&bucket, Setup::new(&[12, 11]));
        assert_eq!(b.driver.take(3), keys[1]);
        assert!(b.driver.nothing_within(Duration::from_millis(200)), "sent before volume 12 closed");
        b.close_volume();
        assert_eq!(b.driver.take(3), keys[0]);
        b.close_volume();
        assert_eq!(b.driver.join().0, BackfillStop::Complete);
    }

    #[test]
    fn the_next_volume_goes_after_the_settle_timeout_if_the_last_never_closes() {
        let bucket = FakeBucket::default();
        let keys = put(&bucket, &[11, 12]);
        let settle_timeout = Duration::from_millis(300);
        let mut b = Backfill::start(&bucket, Setup { settle_timeout, ..Setup::new(&[12, 11]) });
        assert_eq!(b.driver.take(3), keys[1]);
        assert_eq!(b.driver.take(3), keys[0]);
        assert!(b.driver.elapsed() >= settle_timeout, "{:?}", b.driver.elapsed());
        assert_eq!(b.driver.join().0, BackfillStop::Complete);
    }

    #[test]
    fn a_ring_with_no_room_behind_its_head_stops_backfill() {
        let bucket = FakeBucket::default();
        put(&bucket, &[10, 11, 12]);
        let policy = RetentionPolicy { frames: 2, ..RetentionPolicy::default() };
        let mut b = Backfill::start(&bucket, Setup { policy, ..Setup::new(&[12, 11, 10]) });
        b.driver.take(3);
        b.close_volume(); // live head + one backfilled frame = the whole ring
        let progress = Arc::clone(&b.progress);
        let mut driver = b.driver;
        assert!(driver.nothing_within(Duration::from_millis(100)), "volume 11 was sent into a full ring");
        assert_eq!(driver.join().0, BackfillStop::HistoryFull);
        assert_eq!(progress.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_volume_that_fails_every_attempt_stops_backfill_after_the_retry_delays() {
        let bucket = FakeBucket::default();
        put(&bucket, &[12]);
        bucket.fail_next(u32::MAX, || http_ingest::Error::Http { status: 503 });
        let retry_delay = Duration::from_millis(50);
        let b = Backfill::start(&bucket, Setup { retry_delay, ..Setup::new(&[12]) });
        let (stop, took) = b.driver.join();
        assert_eq!(stop, BackfillStop::Failed(IngestErrorKind::Http { status: 503 }));
        assert_eq!(bucket.requests().len(), FETCH_ATTEMPTS as usize, "one request per attempt");
        assert!(took >= retry_delay * (FETCH_ATTEMPTS - 1), "{took:?}");
    }

    #[test]
    fn fewer_listed_volumes_than_requested_is_listing_exhausted() {
        let bucket = FakeBucket::default();
        put(&bucket, &[12]);
        let mut b = Backfill::start(&bucket, Setup { requested: 3, ..Setup::new(&[12]) });
        b.driver.take(3);
        b.close_volume();
        assert_eq!(b.driver.join().0, BackfillStop::ListingExhausted);
    }

    #[test]
    fn shutdown_during_a_request_that_never_answers_is_prompt() {
        let bucket = FakeBucket::default();
        put(&bucket, &[12]);
        bucket.hang(true);
        let b = Backfill::start(&bucket, Setup::new(&[12]));
        b.driver.wait_until("a request in flight", || !bucket.requests().is_empty());
        let (stop, took) = b.driver.stop();
        assert_eq!(stop, BackfillStop::Shutdown);
        assert!(took < Duration::from_secs(1), "{took:?}");
    }

    #[test]
    fn a_restart_resumes_at_its_progress() {
        let bucket = FakeBucket::default();
        let keys = put(&bucket, &[10, 11, 12]);
        let mut b = Backfill::start(&bucket, Setup { progress: 1, ..Setup::new(&[12, 11, 10]) });
        assert_eq!(b.driver.take(3), keys[1]);
        b.close_volume();
        assert_eq!(b.driver.take(3), keys[0]);
        b.close_volume();
        let (stop, status) = b.join();
        assert_eq!(stop, BackfillStop::Complete);
        assert!(bucket.gets().iter().all(|k| !keys[2].contains(k)), "volume 12 was fetched again");
        assert_eq!(status.backfill, BackfillStatus::Backfilling { done: 3, of: 3 });
    }
    // --- per-chunk hand-off (design/first-render-latency-plan.md Phase 3) ---

    #[test]
    fn the_first_volume_streams_before_its_last_key_is_fetched() {
        let bucket = FakeBucket::default();
        let keys = bucket.put_volume(SITE, 12, "SIIE");
        bucket.hang_get(&keys[3]);
        let mut b = Backfill::start(&bucket, Setup::new(&[12]));
        assert_eq!(b.driver.take(3), keys[..3]);
        assert_eq!(b.driver.stop().0, BackfillStop::Shutdown);
    }

    #[test]
    fn a_chunk_that_fails_once_is_retried_alone() {
        let bucket = FakeBucket::default();
        let keys = bucket.put_volume(SITE, 12, "SIIE");
        bucket.fail_get(&keys[1]);
        let mut b = Backfill::start(&bucket, Setup::new(&[12]));
        assert_eq!(b.driver.take(4), keys);
        assert!(b.driver.nothing_within(Duration::from_millis(100)), "a chunk was sent twice");
        b.close_volume();
        assert_eq!(b.join().0, BackfillStop::Complete);
        let expected = [&keys[0], &keys[1], &keys[1], &keys[2], &keys[3]];
        assert_eq!(bucket.gets(), expected.map(String::clone));
    }

    #[test]
    fn a_chunk_that_fails_every_attempt_stops_backfill_with_its_earlier_chunks_sent() {
        let bucket = FakeBucket::default();
        let keys = bucket.put_volume(SITE, 12, "SIIE");
        for _ in 0..FETCH_ATTEMPTS {
            bucket.fail_get(&keys[1]);
        }
        let mut b = Backfill::start(&bucket, Setup::new(&[12]));
        assert_eq!(b.driver.take(1), keys[..1]);
        assert!(b.driver.nothing_within(Duration::from_millis(200)), "a chunk after the failed one was sent");
        let progress = Arc::clone(&b.progress);
        let (stop, _) = b.join();
        assert_eq!(stop, BackfillStop::Failed(IngestErrorKind::Network));
        assert_eq!(progress.load(Ordering::SeqCst), 0);
        let mut expected = vec![keys[0].clone()];
        expected.extend((0..FETCH_ATTEMPTS).map(|_| keys[1].clone()));
        assert_eq!(bucket.gets(), expected, "the failed key alone is retried, and nothing after it fetched");
    }

    #[test]
    fn chunks_fetched_while_the_last_volume_settles_are_held_then_sent_in_order() {
        let bucket = FakeBucket::default();
        let keys = put(&bucket, &[11, 12]);
        // Volume 11's second chunk fails once, so the fetcher is between two
        // of volume 11's chunks when volume 12 closes.
        bucket.fail_get(&keys[0][1]);
        let retry_delay = Duration::from_millis(300);
        let mut b = Backfill::start(&bucket, Setup { retry_delay, ..Setup::new(&[12, 11]) });
        assert_eq!(b.driver.take(3), keys[1]);
        b.driver.wait_until("volume 11's second chunk failed once", || bucket.gets().len() >= 5);
        assert!(b.driver.nothing_within(Duration::from_millis(50)), "sent before volume 12 closed");
        b.close_volume();
        assert_eq!(b.driver.take(3), keys[0]);
        b.close_volume();
        assert_eq!(b.join().0, BackfillStop::Complete);
    }

    #[test]
    fn a_full_ring_after_settling_drops_the_held_chunks() {
        let bucket = FakeBucket::default();
        let keys = put(&bucket, &[11, 12]);
        let policy = RetentionPolicy { frames: 2, ..RetentionPolicy::default() };
        let mut b = Backfill::start(&bucket, Setup { policy, ..Setup::new(&[12, 11]) });
        assert_eq!(b.driver.take(3), keys[1]);
        b.driver.wait_until("volume 11 fetched while volume 12 settles", || bucket.gets().len() == 6);
        b.close_volume(); // live head + one backfilled frame = the whole ring
        assert!(b.driver.nothing_within(Duration::from_millis(200)), "a held chunk was sent into a full ring");
        let progress = Arc::clone(&b.progress);
        assert_eq!(b.join().0, BackfillStop::HistoryFull);
        assert_eq!(progress.load(Ordering::SeqCst), 1);
    }
}
